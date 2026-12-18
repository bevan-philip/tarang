use std::collections::HashMap;

use crate::atproto::{self, AtprotoError, PublicationUri};
use crate::config::AtprotoConfig;
use crate::database::{self, Db, DbError};
use crate::feed::FeedHints;
use crate::feed::{ParseError, ParsedArticle, ParsedFeedResult, log_skipped, parse_feed};
use crate::http;
use crate::http::Validators;
use crate::poll;
use futures::stream::{self, StreamExt};

#[derive(Debug, thiserror::Error)]
pub enum FeedError {
    #[error("failed to fetch feed: {0}")]
    Fetch(#[from] reqwest::Error),
    #[error(transparent)]
    Parse(#[from] ParseError),
    #[error("invalid feed URL {url:?}: {reason}")]
    InvalidUrl { url: String, reason: &'static str },
    #[error("feed request failed: {}", http::http_error_message(*status, body))]
    Http { status: u16, body: String },
    #[error(transparent)]
    Atproto(#[from] AtprotoError),
    #[error(transparent)]
    Db(#[from] DbError),
}

impl FeedError {
    // Every error but a database one comes from the URL or what it served.
    pub fn is_client_error(&self) -> bool {
        !matches!(self, FeedError::Db(_))
    }
}

pub type FeedResult<T> = Result<T, FeedError>;

pub fn check_url(url: &str) -> FeedResult<()> {
    let invalid = |reason| {
        Err(FeedError::InvalidUrl {
            url: url.to_string(),
            reason,
        })
    };
    // The url crate always escapes these, so they only appear in pasted text.
    if url.starts_with("at://") {
        return match PublicationUri::parse(url) {
            Ok(_) => Ok(()),
            Err(reason) => invalid(reason),
        };
    }
    if url
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || "\"<>".contains(c))
    {
        return invalid("it contains a space, quote or other character not expected in a URL");
    }
    match reqwest::Url::parse(url) {
        Ok(parsed) if matches!(parsed.scheme(), "http" | "https") && parsed.host().is_some() => {
            Ok(())
        }
        Ok(_) => invalid("only http and https URLs with a host are supported"),
        Err(_) => invalid("it is not a valid URL"),
    }
}

#[derive(Default)]
pub struct FeedOptions {
    pub name: Option<String>,
    pub category: Option<i64>,
    pub metadata: Option<String>,
    pub refresh_interval: Option<i64>,
    pub greader_hidden: bool,
    /// A response for `url` that was already fetched (e.g. by discovery).
    pub response: Option<http::Response>,
}

pub async fn create_feed_with_articles(
    db: &Db,
    client: &reqwest::Client,
    atproto: &AtprotoConfig,
    url: &str,
    options: FeedOptions,
) -> FeedResult<database::Feed> {
    check_url(url)?;
    let fetched = fetch_feed(client, atproto, url, options.response).await?;
    let name = options
        .name
        .or(fetched.title)
        .unwrap_or_else(|| url.to_string());

    let feed = database::create_feed(
        db,
        &name,
        url,
        &fetched.link,
        options.category,
        options.metadata,
        options.refresh_interval,
        options.greader_hidden,
    )
    .await?;
    let filters = database::load_compiled_filters(db).await?;
    database::create_articles(db, feed.pk, &fetched.articles, &filters).await?;
    database::record_poll(
        db,
        feed.pk,
        &poll::after_add(
            &feed,
            fetched.validators,
            fetched.hints,
            crate::sync::unix_now(),
        ),
    )
    .await?;

    Ok(feed)
}

pub async fn bulk_feeds(
    client: &reqwest::Client,
    atproto: &AtprotoConfig,
    feeds: Vec<crate::opml::ImportedFeed>,
) -> FeedResult<HashMap<crate::opml::ImportedFeed, FetchedFeed>> {
    // Feeds on one host are fetched one after the other; hosts in parallel.
    let results: Vec<FeedResult<_>> = stream::iter(poll::group_by_host(feeds, |feed| &feed.url))
        .map(|group| async move {
            let mut results = Vec::with_capacity(group.len());
            for feed in group {
                let fetched = fetch_feed(client, atproto, &feed.url, None).await;
                results.push(fetched.map(|fetched| (feed, fetched)));
            }
            results
        })
        .buffer_unordered(8)
        .flat_map(stream::iter)
        .collect()
        .await;
    results.into_iter().collect()
}

pub async fn import_opml_feeds(
    db: &Db,
    http: &reqwest::Client,
    atproto: &AtprotoConfig,
    feeds: Vec<crate::opml::ImportedFeed>,
) -> FeedResult<()> {
    let bulk_fetch = bulk_feeds(http, atproto, feeds).await?;

    let mut category_map: std::collections::HashMap<String, i64> =
        database::list_categories(db, database::FeedScope::All)
            .await?
            .into_iter()
            .map(|c| (c.name, c.pk))
            .collect();

    for (imported, fetched) in bulk_fetch {
        let category_pk = match imported.category.as_deref() {
            None => None,
            Some(name) => match category_map.get(name) {
                Some(pk) => Some(*pk),
                None => {
                    let created = database::create_category(db, name).await?;
                    let pk = created.pk;
                    category_map.insert(created.name, pk);
                    Some(pk)
                }
            },
        };

        let display_url = imported.display_url.unwrap_or(fetched.link);

        let db_feed = database::create_feed(
            db,
            &imported.name,
            &imported.url,
            &display_url,
            category_pk,
            None,
            None,
            false,
        )
        .await?;
        let filters = database::load_compiled_filters(db).await?;
        database::create_articles(db, db_feed.pk, &fetched.articles, &filters).await?;
        database::record_poll(
            db,
            db_feed.pk,
            &poll::after_add(
                &db_feed,
                fetched.validators,
                fetched.hints,
                crate::sync::unix_now(),
            ),
        )
        .await?;
    }

    Ok(())
}

pub struct FetchedFeed {
    pub title: Option<String>,
    pub link: String,
    pub articles: Vec<ParsedArticle>,
    pub validators: Validators,
    pub hints: FeedHints,
}

pub async fn fetch_feed(
    client: &reqwest::Client,
    atproto: &AtprotoConfig,
    url: &str,
    response: Option<http::Response>,
) -> FeedResult<FetchedFeed> {
    if let Ok(uri) = PublicationUri::parse(url) {
        let parsed = atproto::fetch_publication(client, atproto, &uri).await?;
        log_skipped(&parsed.skipped);
        return Ok(FetchedFeed {
            title: parsed.title,
            link: parsed.link,
            articles: parsed.articles,
            validators: Validators::default(),
            hints: parsed.hints,
        });
    }
    let response = match response {
        Some(response) => response,
        None => http::get(client, url, Default::default()).await?,
    };
    if response.status != 200 {
        return Err(FeedError::Http {
            status: response.status,
            body: response.error_body(),
        });
    }
    let ParsedFeedResult {
        title,
        link,
        articles,
        skipped,
        hints,
    } = parse_feed(&response.body, response.url.as_str())?;
    log_skipped(&skipped);
    Ok(FetchedFeed {
        title,
        link,
        articles,
        validators: Validators::from_headers(&response.headers),
        hints,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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

    fn rss_with_link(link: &str) -> String {
        format!(
            r#"<rss version="2.0"><channel>
                <title>Feed</title>
                <link>https://example.com</link>
                <item>
                    <title>Item</title>
                    <link>{link}</link>
                    <pubDate>Mon, 01 Jan 2026 00:00:00 GMT</pubDate>
                </item>
            </channel></rss>"#
        )
    }

    async fn spawn_test_server() -> (String, tokio::task::JoinHandle<()>) {
        use axum::{Router, routing::get};

        let app = Router::new()
            .route(
                "/one",
                get(|| async { rss_with_link("https://example.com/one-article") }),
            )
            .route(
                "/two",
                get(|| async { rss_with_link("https://example.com/two-article") }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (base, server)
    }

    #[tokio::test]
    async fn import_opml_feeds_imports_all_when_all_succeed() {
        let db = test_db().await;
        let (base, server) = spawn_test_server().await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let feeds = vec![
            crate::opml::ImportedFeed {
                name: "One".to_string(),
                url: format!("{base}/one"),
                display_url: None,
                category: Some("News".to_string()),
            },
            crate::opml::ImportedFeed {
                name: "Two".to_string(),
                url: format!("{base}/two"),
                display_url: None,
                category: Some("Tech".to_string()),
            },
        ];

        import_opml_feeds(&db, &client, &Default::default(), feeds)
            .await
            .unwrap();

        let categories = database::list_categories(&db, database::FeedScope::All)
            .await
            .unwrap();
        assert_eq!(categories.len(), 2);
        assert!(categories.iter().any(|c| c.name == "News"));
        assert!(categories.iter().any(|c| c.name == "Tech"));

        let db_feeds = database::list_feeds(&db, database::FeedScope::All)
            .await
            .unwrap();
        assert_eq!(db_feeds.len(), 2);

        server.abort();
    }

    #[tokio::test]
    async fn import_opml_feeds_dedupes_category_creation_within_batch() {
        let db = test_db().await;
        let (base, server) = spawn_test_server().await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let feeds = vec![
            crate::opml::ImportedFeed {
                name: "One".to_string(),
                url: format!("{base}/one"),
                display_url: None,
                category: Some("Same".to_string()),
            },
            crate::opml::ImportedFeed {
                name: "Two".to_string(),
                url: format!("{base}/two"),
                display_url: None,
                category: Some("Same".to_string()),
            },
        ];

        import_opml_feeds(&db, &client, &Default::default(), feeds)
            .await
            .unwrap();

        let categories = database::list_categories(&db, database::FeedScope::All)
            .await
            .unwrap();
        assert_eq!(categories.len(), 1);
        assert_eq!(categories[0].name, "Same");

        server.abort();
    }

    #[tokio::test]
    async fn import_opml_feeds_imports_nothing_if_any_feed_fails() {
        let db = test_db().await;
        let (base, server) = spawn_test_server().await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let feeds = vec![
            crate::opml::ImportedFeed {
                name: "Good".to_string(),
                url: format!("{base}/one"),
                display_url: None,
                category: None,
            },
            crate::opml::ImportedFeed {
                name: "Bad".to_string(),
                url: "http://127.0.0.1:1/unreachable".to_string(),
                display_url: None,
                category: None,
            },
        ];

        let result = import_opml_feeds(&db, &client, &Default::default(), feeds).await;
        assert!(result.is_err());

        // Feeds are fetched concurrently up front via bulk_feeds, which
        // fails fast: one bad feed means the DB write loop never runs, so
        // even the good feed is left unpersisted.
        let db_feeds = database::list_feeds(&db, database::FeedScope::All)
            .await
            .unwrap();
        assert_eq!(db_feeds.len(), 0);

        server.abort();
    }

    #[test]
    fn check_url_accepts_plain_http_urls() {
        assert!(check_url("https://example.org/feed?atom").is_ok());
        assert!(check_url("http://example.org:8080/a/b.xml").is_ok());
        assert!(check_url("https://example.org/feed?tags=a|b&q='x'^2").is_ok());
    }

    #[test]
    fn check_url_rejects_pasted_junk() {
        for url in [
            " https://example.org/feed",
            "https://example.org/feed\n",
            "\"https://example.org/feed\"",
            "https://example.org/my feed",
            "<https://example.org/feed>",
            "ftp://example.org/feed",
            "example.org/feed",
            "",
        ] {
            assert!(
                matches!(check_url(url), Err(FeedError::InvalidUrl { .. })),
                "{url:?}"
            );
        }
    }

    #[test]
    fn check_url_accepts_publication_at_uris_only() {
        assert!(check_url("at://did:plc:abc123/site.standard.publication/3lwafzkjqm25s").is_ok());
        for url in [
            "at://alice.example.com/site.standard.publication/3lwafzkjqm25s",
            "at://did:plc:abc123/site.standard.document/3lwafzkjqm25s",
            "at://did:plc:abc123",
        ] {
            assert!(
                matches!(check_url(url), Err(FeedError::InvalidUrl { .. })),
                "{url:?}"
            );
        }
    }

    #[tokio::test]
    async fn create_rejects_error_status_with_body_and_adds_nothing() {
        use axum::{Router, http::StatusCode, routing::get};

        let db = test_db().await;
        let app = Router::new().route(
            "/feed",
            get(|| async { (StatusCode::FORBIDDEN, "blocked: see /policy") }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let result = create_feed_with_articles(
            &db,
            &client,
            &Default::default(),
            &format!("{base}/feed"),
            Default::default(),
        )
        .await;
        let Err(err @ FeedError::Http { status: 403, .. }) = result else {
            panic!("expected an HTTP error");
        };
        assert!(err.to_string().contains("blocked: see /policy"));
        let feeds = database::list_feeds(&db, database::FeedScope::All)
            .await
            .unwrap();
        assert!(feeds.is_empty());

        server.abort();
    }

    #[tokio::test]
    async fn create_schedules_next_poll_and_keeps_validators() {
        use axum::{Router, http::header, routing::get};

        let db = test_db().await;
        let app = Router::new().route(
            "/feed",
            get(|| async {
                (
                    [(header::ETAG, "\"v1\"")],
                    rss_with_link("https://example.com/a"),
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let before = crate::sync::unix_now();
        let feed = create_feed_with_articles(
            &db,
            &client,
            &Default::default(),
            &format!("{base}/feed"),
            Default::default(),
        )
        .await
        .unwrap();
        let stored = database::list_feed(&db, feed.pk).await.unwrap().unwrap();
        assert_eq!(stored.etag.as_deref(), Some("\"v1\""));
        assert!(stored.next_poll_at.unwrap() >= before + stored.refresh_interval);
        assert!(stored.last_refresh.is_some());

        server.abort();
    }

    #[tokio::test]
    async fn create_adds_a_publication_with_its_documents() {
        let db = test_db().await;
        let repo = crate::atproto::test_server::spawn("https://example.com/blog").await;
        repo.add_document("d1", "/hello", "Hello");
        let client = crate::http::client_builder().no_proxy().build().unwrap();

        let feed = create_feed_with_articles(
            &db,
            &client,
            &repo.config,
            crate::atproto::test_server::URI,
            Default::default(),
        )
        .await
        .unwrap();
        assert_eq!(feed.name, "Test Publication");
        assert_eq!(feed.url, crate::atproto::test_server::URI);
        assert_eq!(feed.display_url, "https://example.com/blog");
        let articles = database::list_all_articles(&db).await.unwrap();
        assert_eq!(articles.len(), 1);
        assert_eq!(articles[0].url, "https://example.com/blog/hello");
        assert_eq!(articles[0].title.as_deref(), Some("Hello"));
    }
}
