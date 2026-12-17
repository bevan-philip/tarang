use super::{Db, DbResult, FeedScope};
use crate::filter::{self, CompiledFilter};
use chrono::Utc;
use schemars::JsonSchema;
use serde::Serialize;
use sqlx::{QueryBuilder, Sqlite};

#[derive(Debug, Clone, sqlx::FromRow, Serialize, JsonSchema)]
pub struct Article {
    pub pk: i64,
    pub feed: i64,
    pub url: String,
    pub guid: String,
    pub title: Option<String>,
    pub content: String,
    pub summary: Option<String>,
    pub published_at: Option<i64>,
    pub retrieved_at: i64,
}

pub struct ParsedArticle {
    pub url: String,
    pub guid: String,
    pub title: Option<String>,
    pub content: String,
    pub summary: Option<String>,
    pub published_at: chrono::DateTime<Utc>,
}

pub async fn create_articles(
    db: &Db,
    feed_pk: i64,
    articles: &[ParsedArticle],
    filters: &[CompiledFilter],
) -> DbResult<Vec<Article>> {
    if articles.is_empty() {
        return Ok(Vec::new());
    }

    let mut qb: QueryBuilder<Sqlite> = QueryBuilder::new(
        "INSERT INTO article (feed, url, guid, title, content, summary, published_at) ",
    );

    qb.push_values(articles, |mut b, article| {
        b.push_bind(feed_pk)
            .push_bind(&article.url)
            .push_bind(&article.guid)
            .push_bind(&article.title)
            .push_bind(&article.content)
            .push_bind(&article.summary)
            .push_bind(article.published_at.timestamp());
    });

    qb.push(
        r#" ON CONFLICT(feed, guid) DO UPDATE SET
                url          = excluded.url,
                title        = excluded.title,
                content      = excluded.content,
                summary      = excluded.summary,
                published_at = excluded.published_at,
                retrieved_at = unixepoch()
            RETURNING pk, feed, url, guid, title, content, summary, published_at, retrieved_at"#,
    );

    let inserted = qb.build_query_as::<Article>().fetch_all(&db.write).await?;

    // Recompute (not append): ON CONFLICT means a "new" row may be a
    // re-fetch whose content changed, so a previously-matched article that
    // no longer matches must not stay hidden.
    let pks: Vec<i64> = inserted.iter().map(|a| a.pk).collect();
    clear_matches_for_articles(db, &pks).await?;
    record_filter_matches(db, &inserted, filters).await?;

    Ok(inserted)
}

async fn clear_matches_for_articles(db: &Db, article_pks: &[i64]) -> DbResult<()> {
    if article_pks.is_empty() {
        return Ok(());
    }

    let mut qb: QueryBuilder<Sqlite> =
        QueryBuilder::new("DELETE FROM article_filter_match WHERE article IN (");

    let mut separated = qb.separated(", ");
    for pk in article_pks {
        separated.push_bind(pk);
    }
    qb.push(")");

    qb.build().execute(&db.write).await?;

    Ok(())
}

pub async fn record_filter_matches(
    db: &Db,
    articles: &[Article],
    filters: &[CompiledFilter],
) -> DbResult<()> {
    if articles.is_empty() || filters.is_empty() {
        return Ok(());
    }

    let pairs = compute_filter_matches(articles, filters);

    if pairs.is_empty() {
        return Ok(());
    }

    let mut qb: QueryBuilder<Sqlite> =
        QueryBuilder::new("INSERT OR IGNORE INTO article_filter_match (article, filter) ");

    qb.push_values(pairs, |mut b, (article_pk, filter_pk)| {
        b.push_bind(article_pk).push_bind(filter_pk);
    });

    qb.build().execute(&db.write).await?;

    Ok(())
}

fn compute_filter_matches(articles: &[Article], filters: &[CompiledFilter]) -> Vec<(i64, i64)> {
    articles
        .iter()
        .flat_map(|article| {
            let title = article.title.as_deref().unwrap_or("");
            let content = article.content.as_str();
            filters
                .iter()
                .filter(move |f| f.applies_to(article.feed) && filter::matches(f, title, content))
                .map(|f| (article.pk, f.pk))
        })
        .collect()
}

pub async fn list_all_articles(db: &Db) -> DbResult<Vec<Article>> {
    let articles = sqlx::query_as!(
        Article,
        r#"SELECT pk, feed, url, guid, title, content, summary, published_at, retrieved_at
           FROM article"#,
    )
    .fetch_all(&db.read)
    .await?;

    Ok(articles)
}

#[derive(Debug, Clone, sqlx::FromRow, Serialize, JsonSchema)]
pub struct ArticlePreview {
    pub pk: i64,
    pub feed: i64,
    pub url: String,
    pub title: Option<String>,
    pub summary: Option<String>,
    pub published_at: Option<i64>,
    pub retrieved_at: i64,
    pub is_read: bool,
    pub is_starred: bool,
}

pub async fn list_article_previews_for_feed(
    db: &Db,
    feed_pk: i64,
) -> DbResult<Vec<ArticlePreview>> {
    let articles = sqlx::query_as!(
        ArticlePreview,
        r#"SELECT article.pk, article.feed, article.url, article.title, article.summary,
                  article.published_at, article.retrieved_at,
                  COALESCE(article_state.is_read, 0) as "is_read!: bool",
                  COALESCE(article_state.is_starred, 0) as "is_starred!: bool"
           FROM article
           LEFT JOIN article_state ON article_state.article = article.pk
           WHERE article.feed = ?
             AND NOT EXISTS (
                 SELECT 1 FROM article_filter_match afm
                 JOIN filter f ON f.pk = afm.filter AND f.enabled = 1
                 WHERE afm.article = article.pk
             )
           ORDER BY article.published_at DESC"#,
        feed_pk,
    )
    .fetch_all(&db.read)
    .await?;

    Ok(articles)
}

pub async fn list_article_previews_for_feeds(
    db: &Db,
    limit_per_feed: i64,
) -> DbResult<Vec<ArticlePreview>> {
    let articles = sqlx::query_as!(
        ArticlePreview,
        r#"SELECT pk, feed, url, title, summary, published_at, retrieved_at,
                  is_read as "is_read!: bool", is_starred as "is_starred!: bool"
           FROM (
               SELECT
                   article.pk AS pk,
                   article.feed AS feed,
                   article.url AS url,
                   article.title AS title,
                   article.summary AS summary,
                   article.published_at AS published_at,
                   article.retrieved_at AS retrieved_at,
                   COALESCE(article_state.is_read, 0) AS is_read,
                   COALESCE(article_state.is_starred, 0) AS is_starred,
                   ROW_NUMBER() OVER (
                       PARTITION BY article.feed ORDER BY article.published_at DESC
                   ) AS rn
               FROM article
               LEFT JOIN article_state ON article_state.article = article.pk
               WHERE NOT EXISTS (
                   SELECT 1 FROM article_filter_match afm
                   JOIN filter f ON f.pk = afm.filter AND f.enabled = 1
                   WHERE afm.article = article.pk
               )
           )
           WHERE rn <= ?
           ORDER BY feed, published_at DESC"#,
        limit_per_feed,
    )
    .fetch_all(&db.read)
    .await?;

    Ok(articles)
}

#[derive(Debug, Clone, sqlx::FromRow, Serialize, JsonSchema)]
pub struct ArticleWithState {
    pub pk: i64,
    pub feed: i64,
    pub url: String,
    pub guid: String,
    pub title: Option<String>,
    pub content: String,
    pub summary: Option<String>,
    pub published_at: Option<i64>,
    pub retrieved_at: i64,
    pub is_read: bool,
    pub is_starred: bool,
}

#[derive(Debug, Default)]
pub struct ArticleQuery {
    pub feed: Option<i64>,
    pub category: Option<i64>,
    pub unread_only: bool,
    pub starred_only: bool,
    pub published_after: Option<i64>,
    pub published_before: Option<i64>,
    pub cursor: Option<i64>,
    pub ascending: bool,
    pub limit: i64,
}

const ARTICLE_WITH_STATE_COLUMNS: &str = r#"
    article.pk, article.feed, article.url, article.guid, article.title,
    article.content, article.summary, article.published_at, article.retrieved_at,
    COALESCE(article_state.is_read, 0) as is_read,
    COALESCE(article_state.is_starred, 0) as is_starred
"#;

/// Strict exclusion: hides any article with an enabled matching filter,
/// with no starred bypass. Used everywhere except star-specific views.
const FILTER_EXCLUSION: &str = r#" AND NOT EXISTS (
        SELECT 1 FROM article_filter_match afm
        JOIN filter f ON f.pk = afm.filter AND f.enabled = 1
        WHERE afm.article = article.pk
    )"#;

pub async fn list_articles_by_query(
    db: &Db,
    q: &ArticleQuery,
    scope: FeedScope,
) -> DbResult<Vec<ArticleWithState>> {
    let mut qb: QueryBuilder<Sqlite> = QueryBuilder::new("SELECT ");
    qb.push(ARTICLE_WITH_STATE_COLUMNS);
    qb.push(" FROM article LEFT JOIN article_state ON article_state.article = article.pk");

    if q.category.is_some() {
        qb.push(" JOIN feed ON feed.pk = article.feed");
    }

    qb.push(" WHERE 1 = 1");
    if scope.visible_only() {
        qb.push(" AND EXISTS (SELECT 1 FROM feed WHERE feed.pk = article.feed AND feed.greader_hidden = 0)");
    }

    if let Some(feed) = q.feed {
        qb.push(" AND article.feed = ").push_bind(feed);
    }
    if let Some(category) = q.category {
        qb.push(" AND feed.category = ").push_bind(category);
    }
    if q.unread_only {
        qb.push(" AND (article_state.article IS NULL OR article_state.is_read = 0)");
    }
    if q.starred_only {
        qb.push(" AND article_state.is_starred = 1");
    } else {
        // Starred-only result sets are already all-starred, which is
        // exactly the "starring bypasses the filter" case for this path -
        // so the exclusion only applies when we're not in that mode.
        qb.push(FILTER_EXCLUSION);
    }
    if let Some(after) = q.published_after {
        qb.push(" AND article.published_at > ").push_bind(after);
    }
    if let Some(before) = q.published_before {
        qb.push(" AND article.published_at < ").push_bind(before);
    }
    if let Some(cursor) = q.cursor {
        if q.ascending {
            qb.push(" AND article.pk > ").push_bind(cursor);
        } else {
            qb.push(" AND article.pk < ").push_bind(cursor);
        }
    }

    if q.ascending {
        qb.push(" ORDER BY article.pk ASC");
    } else {
        qb.push(" ORDER BY article.pk DESC");
    }

    qb.push(" LIMIT ").push_bind(q.limit);

    let articles = qb
        .build_query_as::<ArticleWithState>()
        .fetch_all(&db.read)
        .await?;

    Ok(articles)
}

/// Starred-bypass exclusion: hides a filtered article unless it's starred.
/// Used by list_articles_by_pks, which has no caller-supplied "mode" - the
/// bypass has to be decided per-row from the article's own starred state.
const FILTER_EXCLUSION_UNLESS_STARRED: &str = r#" AND (
        COALESCE(article_state.is_starred, 0) = 1
        OR NOT EXISTS (
            SELECT 1 FROM article_filter_match afm
            JOIN filter f ON f.pk = afm.filter AND f.enabled = 1
            WHERE afm.article = article.pk
        )
    )"#;

pub async fn list_articles_by_pks(
    db: &Db,
    pks: &[i64],
    scope: FeedScope,
) -> DbResult<Vec<ArticleWithState>> {
    if pks.is_empty() {
        return Ok(Vec::new());
    }

    let mut qb: QueryBuilder<Sqlite> = QueryBuilder::new("SELECT ");
    qb.push(ARTICLE_WITH_STATE_COLUMNS);
    qb.push(
        " FROM article LEFT JOIN article_state ON article_state.article = article.pk WHERE article.pk IN (",
    );

    let mut separated = qb.separated(", ");
    for pk in pks {
        separated.push_bind(pk);
    }
    qb.push(")");

    if scope.visible_only() {
        qb.push(" AND EXISTS (SELECT 1 FROM feed WHERE feed.pk = article.feed AND feed.greader_hidden = 0)");
    }

    qb.push(FILTER_EXCLUSION_UNLESS_STARRED);

    let articles = qb
        .build_query_as::<ArticleWithState>()
        .fetch_all(&db.read)
        .await?;

    Ok(articles)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::create_feed;

    async fn test_db() -> Db {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!().run(&pool).await.unwrap();
        Db {
            read: pool.clone(),
            write: pool,
        }
    }

    async fn seed_feed(db: &Db, url: &str) -> i64 {
        create_feed(db, "Feed", url, "", None, None, None, false)
            .await
            .unwrap()
            .pk
    }

    fn parsed(url: &str, guid: &str, title: &str) -> ParsedArticle {
        ParsedArticle {
            url: url.into(),
            guid: guid.into(),
            title: Some(title.into()),
            content: String::new(),
            summary: None,
            published_at: Utc::now(),
        }
    }

    async fn titles_for_feed(db: &Db, feed: i64) -> Vec<String> {
        sqlx::query_scalar("SELECT title FROM article WHERE feed = ? ORDER BY pk")
            .bind(feed)
            .fetch_all(&db.read)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn refetching_a_guid_updates_the_article() {
        let db = test_db().await;
        let feed = seed_feed(&db, "https://example.com/feed").await;

        create_articles(
            &db,
            feed,
            &[parsed("https://example.com/a", "g", "Old")],
            &[],
        )
        .await
        .unwrap();
        create_articles(
            &db,
            feed,
            &[parsed("https://example.com/a", "g", "New")],
            &[],
        )
        .await
        .unwrap();

        assert_eq!(titles_for_feed(&db, feed).await, vec!["New"]);
    }

    #[tokio::test]
    async fn a_new_guid_at_a_known_url_is_a_new_article() {
        let db = test_db().await;
        let feed = seed_feed(&db, "https://example.com/feed").await;

        create_articles(
            &db,
            feed,
            &[parsed("https://example.com/a", "g1", "First")],
            &[],
        )
        .await
        .unwrap();
        create_articles(
            &db,
            feed,
            &[parsed("https://example.com/a", "g2", "Reissued")],
            &[],
        )
        .await
        .unwrap();

        assert_eq!(titles_for_feed(&db, feed).await, vec!["First", "Reissued"]);
    }

    #[tokio::test]
    async fn two_feeds_can_carry_the_same_article() {
        let db = test_db().await;
        let first = seed_feed(&db, "https://example.com/first").await;
        let second = seed_feed(&db, "https://example.com/second").await;
        let article = parsed("https://example.com/a", "g", "Shared");

        create_articles(&db, first, std::slice::from_ref(&article), &[])
            .await
            .unwrap();
        create_articles(&db, second, &[article], &[]).await.unwrap();

        assert_eq!(titles_for_feed(&db, first).await, vec!["Shared"]);
        assert_eq!(titles_for_feed(&db, second).await, vec!["Shared"]);
    }

    fn fake_article(pk: i64, feed: i64, title: &str, content: &str) -> Article {
        Article {
            pk,
            feed,
            url: format!("https://example.com/{pk}"),
            guid: format!("guid-{pk}"),
            title: Some(title.to_string()),
            content: content.to_string(),
            summary: None,
            published_at: Some(1000),
            retrieved_at: 2000,
        }
    }

    #[test]
    fn compute_filter_matches_global_filter_across_feeds() {
        let articles = vec![
            fake_article(1, 10, "crypto news", ""),
            fake_article(2, 20, "crypto update", ""),
        ];
        let filters = vec![contains_filter("crypto")];
        let mut pairs = compute_filter_matches(&articles, &filters);
        pairs.sort();
        assert_eq!(pairs, vec![(1, 1), (2, 1)]);
    }

    #[test]
    fn compute_filter_matches_scoped_filter() {
        let articles = vec![
            fake_article(1, 10, "crypto news", ""),
            fake_article(2, 20, "crypto update", ""),
        ];
        let mut filter = contains_filter("crypto");
        filter.feeds = Some(std::collections::HashSet::from([10]));
        let pairs = compute_filter_matches(&articles, std::slice::from_ref(&filter));
        assert_eq!(pairs, vec![(1, 1)]);
    }

    #[test]
    fn compute_filter_matches_no_match() {
        let articles = vec![fake_article(1, 10, "unrelated", "")];
        let filters = vec![contains_filter("crypto")];
        assert!(compute_filter_matches(&articles, &filters).is_empty());
    }

    #[test]
    fn compute_filter_matches_empty_inputs() {
        assert!(compute_filter_matches(&[], &[]).is_empty());
        let filters = vec![contains_filter("crypto")];
        assert!(compute_filter_matches(&[], &filters).is_empty());
        let articles = vec![fake_article(1, 10, "crypto news", "")];
        assert!(compute_filter_matches(&articles, &[]).is_empty());
    }

    fn contains_filter(pattern: &str) -> CompiledFilter {
        filter::compile_filter(1, "both", "contains", pattern, None).unwrap()
    }
}
