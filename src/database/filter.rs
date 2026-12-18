use super::DbError;
use super::{Article, Db, DbResult, record_filter_matches};
use crate::filter::{CompiledFilter, FilterField, MatchType, Rule, RulePatch};
use schemars::JsonSchema;
use serde::Serialize;
use sqlx::{QueryBuilder, Sqlite};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, sqlx::FromRow, Serialize, JsonSchema)]
pub struct Filter {
    pub pk: i64,
    pub name: String,
    pub field: FilterField,
    pub match_type: MatchType,
    pub pattern: String,
    pub enabled: bool,
    pub created_at: i64,
}

impl Filter {
    pub fn rule(&self) -> Result<Rule, regex::Error> {
        Rule::new(self.field, self.match_type, self.pattern.clone())
    }

    pub fn compile(&self, feeds: Option<HashSet<i64>>) -> Result<CompiledFilter, regex::Error> {
        Ok(CompiledFilter {
            pk: self.pk,
            rule: self.rule()?,
            feeds,
        })
    }
}

pub async fn create_filter(db: &Db, name: &str, rule: Rule, feed_pks: &[i64]) -> DbResult<Filter> {
    let field = rule.field();
    let match_type = rule.match_type();
    let pattern = rule.pattern();
    let row = sqlx::query_as!(
        Filter,
        r#"INSERT INTO filter (name, field, match_type, pattern)
           VALUES (?, ?, ?, ?)
           RETURNING pk, name, field as "field: FilterField", match_type as "match_type: MatchType", pattern, enabled as "enabled: bool", created_at"#,
        name,
        field as _,
        match_type as _,
        pattern,
    )
    .fetch_one(&db.write)
    .await?;

    replace_filter_feeds(db, row.pk, feed_pks).await?;

    let feeds = (!feed_pks.is_empty()).then(|| feed_pks.iter().copied().collect());
    let compiled = CompiledFilter {
        pk: row.pk,
        rule,
        feeds,
    };
    let articles = super::list_all_articles(db).await?;
    record_filter_matches(db, &articles, std::slice::from_ref(&compiled)).await?;

    Ok(row)
}

pub async fn list_filters(db: &Db) -> DbResult<Vec<Filter>> {
    let rows = sqlx::query_as!(
        Filter,
        r#"SELECT pk, name, field as "field: FilterField", match_type as "match_type: MatchType", pattern, enabled as "enabled: bool", created_at FROM filter ORDER BY pk"#
    )
    .fetch_all(&db.read)
    .await?;

    Ok(rows)
}

pub async fn get_filter(db: &Db, pk: i64) -> DbResult<Option<Filter>> {
    let row = sqlx::query_as!(
        Filter,
        r#"SELECT pk, name, field as "field: FilterField", match_type as "match_type: MatchType", pattern, enabled as "enabled: bool", created_at FROM filter WHERE pk = ?"#,
        pk,
    )
    .fetch_optional(&db.read)
    .await?;

    Ok(row)
}

#[derive(Debug, Default)]
pub struct UpdateFilterFields {
    pub name: Option<String>,
    pub rule: RulePatch,
    pub enabled: Option<bool>,
    pub feed_pks: Option<Vec<i64>>,
}

pub async fn update_filter(db: &Db, pk: i64, fields: UpdateFilterFields) -> DbResult<Filter> {
    // The stored rule is read, patched and written back in one transaction,
    // so a concurrent change to another part of the rule isn't lost.
    let mut tx = db.write.begin().await?;
    let rule = if fields.rule.is_empty() {
        None
    } else {
        let current = sqlx::query!(
            r#"SELECT field as "field: FilterField", match_type as "match_type: MatchType", pattern
               FROM filter WHERE pk = ?"#,
            pk,
        )
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| DbError::NotFound(format!("filter {pk} not found")))?;
        Some(
            fields
                .rule
                .apply(current.field, current.match_type, current.pattern)?,
        )
    };
    let field = rule.as_ref().map(Rule::field);
    let match_type = rule.as_ref().map(Rule::match_type);
    let pattern = rule.as_ref().map(Rule::pattern);
    let row = sqlx::query_as!(
        Filter,
        r#"UPDATE filter
           SET name       = COALESCE(?, name),
               field      = COALESCE(?, field),
               match_type = COALESCE(?, match_type),
               pattern    = COALESCE(?, pattern),
               enabled    = COALESCE(?, enabled)
           WHERE pk = ?
           RETURNING pk, name, field as "field: FilterField", match_type as "match_type: MatchType", pattern, enabled as "enabled: bool", created_at"#,
        fields.name.as_deref(),
        field as _,
        match_type as _,
        pattern,
        fields.enabled,
        pk,
    )
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;

    if let Some(feed_pks) = &fields.feed_pks {
        replace_filter_feeds(db, pk, feed_pks).await?;
    }

    if rule.is_some() || fields.feed_pks.is_some() {
        // Rule content or feed scope changed - resweep against every
        // article using the filter's current (possibly just-updated) feed
        // set.
        let feeds = match &fields.feed_pks {
            Some(feed_pks) => (!feed_pks.is_empty()).then(|| feed_pks.iter().copied().collect()),
            None => {
                let current = list_filter_feed_pks(db, pk).await?;
                (!current.is_empty()).then(|| current.into_iter().collect())
            }
        };
        let rule = match rule {
            Some(rule) => rule,
            None => row.rule()?,
        };
        let compiled = CompiledFilter { pk, rule, feeds };
        clear_matches_for_filter(db, pk).await?;
        let articles = super::list_all_articles(db).await?;
        record_filter_matches(db, &articles, std::slice::from_ref(&compiled)).await?;
    }

    Ok(row)
}

pub async fn load_compiled_filters(db: &Db) -> DbResult<Vec<CompiledFilter>> {
    let rows = list_filters(db).await?;
    let pairs = list_all_filter_feed_pairs(db).await?;

    let mut feeds_by_filter: HashMap<i64, HashSet<i64>> = HashMap::new();
    for (filter_pk, feed_pk) in pairs {
        feeds_by_filter
            .entry(filter_pk)
            .or_default()
            .insert(feed_pk);
    }

    let filters = rows
        .into_iter()
        .filter_map(|row| {
            let feeds = feeds_by_filter.remove(&row.pk);
            match row.compile(feeds) {
                Ok(filter) => Some(filter),
                Err(err) => {
                    tracing::warn!(filter = row.pk, error = %err, "skipping filter with invalid pattern");
                    None
                }
            }
        })
        .collect();

    Ok(filters)
}

pub async fn drop_filter(db: &Db, pk: i64) -> DbResult<()> {
    sqlx::query!("DELETE FROM filter WHERE pk = ?", pk)
        .execute(&db.write)
        .await?;

    Ok(())
}

pub async fn list_filter_feed_pks(db: &Db, filter_pk: i64) -> DbResult<Vec<i64>> {
    let rows = sqlx::query_scalar!(
        "SELECT feed FROM filter_feed WHERE filter = ? ORDER BY feed",
        filter_pk
    )
    .fetch_all(&db.read)
    .await?;

    Ok(rows)
}

pub async fn list_all_filter_feed_pairs(db: &Db) -> DbResult<Vec<(i64, i64)>> {
    let rows = sqlx::query!("SELECT filter, feed FROM filter_feed")
        .fetch_all(&db.read)
        .await?;

    Ok(rows.into_iter().map(|r| (r.filter, r.feed)).collect())
}

pub async fn replace_filter_feeds(db: &Db, filter_pk: i64, feed_pks: &[i64]) -> DbResult<()> {
    sqlx::query!("DELETE FROM filter_feed WHERE filter = ?", filter_pk)
        .execute(&db.write)
        .await?;

    if feed_pks.is_empty() {
        return Ok(());
    }

    let mut qb: QueryBuilder<Sqlite> = QueryBuilder::new("INSERT INTO filter_feed (filter, feed) ");

    qb.push_values(feed_pks, |mut b, feed_pk| {
        b.push_bind(filter_pk).push_bind(feed_pk);
    });

    qb.build().execute(&db.write).await?;

    Ok(())
}

pub async fn clear_matches_for_filter(db: &Db, filter_pk: i64) -> DbResult<()> {
    sqlx::query!(
        "DELETE FROM article_filter_match WHERE filter = ?",
        filter_pk
    )
    .execute(&db.write)
    .await?;

    Ok(())
}

pub async fn list_articles_matched_by_filter(db: &Db, filter_pk: i64) -> DbResult<Vec<Article>> {
    let articles = sqlx::query_as!(
        Article,
        r#"SELECT article.pk, article.feed, article.url, article.guid, article.title,
                  article.content, article.summary, article.published_at, article.retrieved_at
           FROM article
           JOIN article_filter_match afm ON afm.article = article.pk
           WHERE afm.filter = ?
           ORDER BY article.published_at DESC"#,
        filter_pk,
    )
    .fetch_all(&db.read)
    .await?;

    Ok(articles)
}
