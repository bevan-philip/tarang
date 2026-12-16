use regex::Regex;
use reqwest::Url;
use scraper::{Html, Selector};

use crate::atproto::PublicationUri;
use crate::config::DiscoveryConfig;
use crate::feed;

#[derive(Debug, thiserror::Error)]
pub enum DiscoveryError {
    #[error("failed to fetch {url}: {source}")]
    Fetch { url: String, source: reqwest::Error },
    #[error("failed to fetch {url}: {}", crate::poll::http_error_message(*status, body))]
    Http {
        url: String,
        status: u16,
        body: String,
    },
    #[error("could not discover a feed for {url}")]
    NotFound { url: String },
    #[error("could not resolve a YouTube channel from {url}")]
    YouTubeChannelNotFound { url: String },
}

fn is_youtube_host(url: &Url) -> bool {
    matches!(
        url.host_str(),
        Some("youtube.com" | "www.youtube.com" | "m.youtube.com" | "youtu.be")
    )
}

fn extract_channel_id_from_html(html: &str) -> Option<String> {
    let document = Html::parse_document(html);
    let selector = Selector::parse(r#"link[rel~="canonical"]"#).ok()?;
    let href = document.select(&selector).next()?.value().attr("href")?;
    let re = Regex::new(r"/channel/(UC[\w-]+)").ok()?;
    re.captures(href).map(|c| c[1].to_string())
}

fn youtube_uploads_playlist_url(channel_id: &str, exclude_shorts: bool) -> String {
    if exclude_shorts && let Some(rest) = channel_id.strip_prefix("UC") {
        return format!("https://www.youtube.com/feeds/videos.xml?playlist_id=UULF{rest}");
    }
    format!("https://www.youtube.com/feeds/videos.xml?channel_id={channel_id}")
}

fn find_alternate_feed_link(html: &str, base: &Url) -> Option<String> {
    let document = Html::parse_document(html);
    let selector = Selector::parse(r#"link[rel~="alternate"]"#).ok()?;
    for link in document.select(&selector) {
        let value = link.value();
        let is_feed_type = matches!(
            value.attr("type"),
            Some("application/rss+xml" | "application/atom+xml" | "application/feed+json")
        );
        if !is_feed_type {
            continue;
        }
        let Some(href) = value.attr("href") else {
            continue;
        };
        if let Ok(resolved) = base.join(href) {
            return Some(resolved.to_string());
        }
    }
    None
}

fn find_publication_link(html: &str) -> Option<String> {
    let document = Html::parse_document(html);
    let selector = Selector::parse(r#"link[rel~="site.standard.publication"]"#).ok()?;
    document
        .select(&selector)
        .filter_map(|link| link.value().attr("href"))
        .find(|href| PublicationUri::parse(href).is_ok())
        .map(str::to_string)
}

// A publication at https://example.com/blog verifies at
// https://example.com/.well-known/site.standard.publication/blog.
fn publication_well_known_url(page: &Url) -> Url {
    let mut url = page.clone();
    let well_known = match page.path().trim_matches('/') {
        "" => "/.well-known/site.standard.publication".to_string(),
        path => format!("/.well-known/site.standard.publication/{path}"),
    };
    url.set_path(&well_known);
    url.set_query(None);
    url.set_fragment(None);
    url
}

fn resolve_from_fetched_page(
    original_url: &str,
    final_url: &Url,
    body: &str,
    config: &DiscoveryConfig,
) -> Result<String, DiscoveryError> {
    if feed::parse_feed(body.as_bytes(), final_url.as_str()).is_ok() {
        return Ok(original_url.to_string());
    }

    if is_youtube_host(final_url) {
        let channel_id = extract_channel_id_from_html(body).ok_or_else(|| {
            DiscoveryError::YouTubeChannelNotFound {
                url: original_url.to_string(),
            }
        })?;
        return Ok(youtube_uploads_playlist_url(
            &channel_id,
            config.youtube_exclude_shorts,
        ));
    }

    // A page's RSS or Atom feed is preferred to its standard.site publication.
    find_alternate_feed_link(body, final_url)
        .or_else(|| find_publication_link(body))
        .ok_or_else(|| DiscoveryError::NotFound {
            url: original_url.to_string(),
        })
}

// A publication's site serves its at:// URI at a well-known path, so a page
// with no <link> to a feed can still be one.
async fn fetch_publication_well_known(http: &reqwest::Client, page: &Url) -> Option<String> {
    let url = publication_well_known_url(page);
    let response = crate::http::get(http, url.as_str(), Default::default())
        .await
        .ok()?;
    let body = String::from_utf8_lossy(&response.body);
    let uri = body.trim();
    (response.status == 200 && PublicationUri::parse(uri).is_ok()).then(|| uri.to_string())
}

pub struct Discovered {
    pub url: String,
    /// The fetched response, when `url` is the page that was fetched.
    pub response: Option<crate::http::Response>,
}

pub async fn resolve_feed_url(
    http: &reqwest::Client,
    config: &DiscoveryConfig,
    url: &str,
) -> Result<Discovered, DiscoveryError> {
    if url.starts_with("at://") {
        return Ok(Discovered {
            url: url.to_string(),
            response: None,
        });
    }
    let response = crate::http::get(http, url, Default::default())
        .await
        .map_err(|source| DiscoveryError::Fetch {
            url: url.to_string(),
            source,
        })?;
    if response.status != 200 {
        return Err(DiscoveryError::Http {
            url: url.to_string(),
            status: response.status,
            body: crate::poll::error_body(&response.body),
        });
    }
    let body = String::from_utf8_lossy(&response.body);
    let feed_url = match resolve_from_fetched_page(url, &response.url, &body, config) {
        Err(not_found @ DiscoveryError::NotFound { .. }) => {
            fetch_publication_well_known(http, &response.url)
                .await
                .ok_or(not_found)?
        }
        result => result?,
    };

    let response = (feed_url == url).then_some(response);
    Ok(Discovered {
        url: feed_url,
        response,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn youtube_host_matching() {
        assert!(is_youtube_host(&url(
            "https://www.youtube.com/channel/UC123"
        )));
        assert!(is_youtube_host(&url("https://youtu.be/abc123")));
        assert!(!is_youtube_host(&url("https://example.com/channel/UC123")));
    }

    #[test]
    fn playlist_url_excludes_shorts_for_uc_prefixed_id() {
        assert_eq!(
            youtube_uploads_playlist_url("UCabc123", true),
            "https://www.youtube.com/feeds/videos.xml?playlist_id=UULFabc123"
        );
    }

    #[test]
    fn playlist_url_includes_shorts_by_default() {
        assert_eq!(
            youtube_uploads_playlist_url("UCabc123", false),
            "https://www.youtube.com/feeds/videos.xml?channel_id=UCabc123"
        );
    }

    #[test]
    fn playlist_url_falls_back_for_non_uc_prefixed_id() {
        assert_eq!(
            youtube_uploads_playlist_url("XYZabc123", true),
            "https://www.youtube.com/feeds/videos.xml?channel_id=XYZabc123"
        );
    }

    #[test]
    fn channel_id_scraped_from_canonical_link() {
        let html = r#"<html><head>
            <link rel="canonical" href="https://www.youtube.com/channel/UCabc123XYZ">
        </head></html>"#;
        assert_eq!(
            extract_channel_id_from_html(html),
            Some("UCabc123XYZ".to_string())
        );
    }

    #[test]
    fn channel_id_missing_when_canonical_points_at_a_video() {
        let html = r#"<html><head>
            <link rel="canonical" href="https://www.youtube.com/watch?v=abc123">
        </head></html>"#;
        assert_eq!(extract_channel_id_from_html(html), None);
    }

    #[test]
    fn alternate_link_resolves_relative_href() {
        let html = r#"<html><head>
            <link rel="alternate" type="application/rss+xml" href="/feed.xml">
        </head></html>"#;
        let base = url("https://example.com/page");
        assert_eq!(
            find_alternate_feed_link(html, &base),
            Some("https://example.com/feed.xml".to_string())
        );
    }

    #[test]
    fn alternate_link_matches_json_feed_type() {
        let html = r#"<html><head>
            <link rel="alternate" type="application/feed+json" href="/feed.json">
        </head></html>"#;
        let base = url("https://example.com/page");
        assert_eq!(
            find_alternate_feed_link(html, &base),
            Some("https://example.com/feed.json".to_string())
        );
    }

    #[test]
    fn alternate_link_ignores_generic_json_type() {
        let html = r#"<html><head>
            <link rel="alternate" type="application/json" href="/data.json">
        </head></html>"#;
        let base = url("https://example.com/page");
        assert_eq!(find_alternate_feed_link(html, &base), None);
    }

    #[test]
    fn alternate_link_ignores_non_feed_rel_types() {
        let html = r#"<html><head>
            <link rel="alternate" hreflang="en" href="/en">
        </head></html>"#;
        let base = url("https://example.com/page");
        assert_eq!(find_alternate_feed_link(html, &base), None);
    }

    #[test]
    fn alternate_link_returns_none_when_absent() {
        let html = "<html><head></head></html>";
        let base = url("https://example.com/page");
        assert_eq!(find_alternate_feed_link(html, &base), None);
    }

    #[test]
    fn alternate_link_first_match_wins() {
        let html = r#"<html><head>
            <link rel="alternate" type="application/rss+xml" href="/first.xml">
            <link rel="alternate" type="application/atom+xml" href="/second.xml">
        </head></html>"#;
        let base = url("https://example.com/page");
        assert_eq!(
            find_alternate_feed_link(html, &base),
            Some("https://example.com/first.xml".to_string())
        );
    }

    const RSS_XML: &str = r#"<rss version="2.0"><channel><title>Feed</title><link>https://example.com</link></channel></rss>"#;

    #[test]
    fn resolve_from_fetched_page_passes_through_when_already_a_feed() {
        let final_url = url("https://example.com/feed.xml");
        let result = resolve_from_fetched_page(
            "https://example.com/feed.xml",
            &final_url,
            RSS_XML,
            &DiscoveryConfig::default(),
        );
        assert_eq!(result.unwrap(), "https://example.com/feed.xml");
    }

    #[test]
    fn resolve_from_fetched_page_resolves_youtube_channel() {
        let html = r#"<html><head>
            <link rel="canonical" href="https://www.youtube.com/channel/UCabc123">
        </head></html>"#;
        let final_url = url("https://www.youtube.com/@somechannel");
        let result = resolve_from_fetched_page(
            "https://www.youtube.com/@somechannel",
            &final_url,
            html,
            &DiscoveryConfig::default(),
        );
        assert_eq!(
            result.unwrap(),
            "https://www.youtube.com/feeds/videos.xml?channel_id=UCabc123"
        );
    }

    #[test]
    fn resolve_from_fetched_page_youtube_without_channel_id_errors() {
        let html = r#"<html><head>
            <link rel="canonical" href="https://www.youtube.com/watch?v=abc123">
        </head></html>"#;
        let final_url = url("https://www.youtube.com/watch?v=abc123");
        let result = resolve_from_fetched_page(
            "https://www.youtube.com/watch?v=abc123",
            &final_url,
            html,
            &DiscoveryConfig::default(),
        );
        assert!(matches!(
            result,
            Err(DiscoveryError::YouTubeChannelNotFound { .. })
        ));
    }

    #[test]
    fn resolve_from_fetched_page_falls_back_to_generic_alternate_link() {
        let html = r#"<html><head>
            <link rel="alternate" type="application/rss+xml" href="/feed.xml">
        </head></html>"#;
        let final_url = url("https://example.com/page");
        let result = resolve_from_fetched_page(
            "https://example.com/page",
            &final_url,
            html,
            &DiscoveryConfig::default(),
        );
        assert_eq!(result.unwrap(), "https://example.com/feed.xml");
    }

    #[test]
    fn resolve_from_fetched_page_not_found_when_nothing_resolves() {
        let final_url = url("https://example.com/page");
        let result = resolve_from_fetched_page(
            "https://example.com/page",
            &final_url,
            "<html><head></head></html>",
            &DiscoveryConfig::default(),
        );
        assert!(matches!(result, Err(DiscoveryError::NotFound { .. })));
    }

    const PUBLICATION: &str = "at://did:plc:abc123/site.standard.publication/3lwafzkjqm25s";

    #[test]
    fn resolve_from_fetched_page_finds_a_publication_link() {
        let html = format!(
            r#"<html><head>
            <link rel="site.standard.document" href="at://did:plc:abc123/site.standard.document/3x">
            <link rel="site.standard.publication" href="{PUBLICATION}">
        </head></html>"#
        );
        let final_url = url("https://example.com/post");
        let result = resolve_from_fetched_page(
            "https://example.com/post",
            &final_url,
            &html,
            &DiscoveryConfig::default(),
        );
        assert_eq!(result.unwrap(), PUBLICATION);
    }

    #[test]
    fn resolve_from_fetched_page_prefers_a_feed_to_a_publication() {
        let html = format!(
            r#"<html><head>
            <link rel="site.standard.publication" href="{PUBLICATION}">
            <link rel="alternate" type="application/rss+xml" href="/feed.xml">
        </head></html>"#
        );
        let final_url = url("https://example.com/");
        let result = resolve_from_fetched_page(
            "https://example.com/",
            &final_url,
            &html,
            &DiscoveryConfig::default(),
        );
        assert_eq!(result.unwrap(), "https://example.com/feed.xml");
    }

    #[test]
    fn publication_link_must_be_a_publication_uri() {
        let html = r#"<link rel="site.standard.publication" href="https://example.com">"#;
        assert_eq!(find_publication_link(html), None);
    }

    #[test]
    fn well_known_url_follows_the_page_path() {
        assert_eq!(
            publication_well_known_url(&url("https://example.com")).as_str(),
            "https://example.com/.well-known/site.standard.publication"
        );
        assert_eq!(
            publication_well_known_url(&url("https://example.com/blog/?page=2#top")).as_str(),
            "https://example.com/.well-known/site.standard.publication/blog"
        );
    }

    #[tokio::test]
    async fn publication_found_at_the_well_known_path() {
        use axum::{Router, routing::get};

        let app = Router::new()
            .route(
                "/blog",
                get(|| async { axum::response::Html("<html></html>") }),
            )
            .route(
                "/.well-known/site.standard.publication/blog",
                get(|| async { format!("{PUBLICATION}\n") }),
            )
            .route(
                "/other",
                get(|| async { axum::response::Html("<html></html>") }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let found = resolve_feed_url(
            &client,
            &DiscoveryConfig::default(),
            &format!("{base}/blog"),
        )
        .await
        .unwrap();
        assert_eq!(found.url, PUBLICATION);
        assert!(found.response.is_none());

        let missing = resolve_feed_url(
            &client,
            &DiscoveryConfig::default(),
            &format!("{base}/other"),
        )
        .await;
        assert!(matches!(missing, Err(DiscoveryError::NotFound { .. })));

        server.abort();
    }

    async fn spawn_test_server() -> (String, tokio::task::JoinHandle<()>) {
        use axum::{Router, routing::get};

        let app = Router::new()
            .route("/feed.xml", get(|| async { RSS_XML }))
            .route(
                "/missing",
                get(|| async { (axum::http::StatusCode::NOT_FOUND, "no such page") }),
            )
            .route(
                "/page",
                get(|| async {
                    axum::response::Html(
                        r#"<html><head>
                        <link rel="alternate" type="application/rss+xml" href="/feed.xml">
                    </head></html>"#,
                    )
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (base, server)
    }

    #[tokio::test]
    async fn passthrough_when_url_already_a_feed() {
        let (base, server) = spawn_test_server().await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let feed_url = format!("{base}/feed.xml");

        let result = resolve_feed_url(&client, &DiscoveryConfig::default(), &feed_url)
            .await
            .unwrap();
        assert_eq!(result.url, feed_url);
        assert!(result.response.is_some());

        server.abort();
    }

    #[tokio::test]
    async fn at_uri_is_passed_through_without_fetching() {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let uri = "at://did:plc:abc123/site.standard.publication/3lwafzkjqm25s";

        let result = resolve_feed_url(&client, &DiscoveryConfig::default(), uri)
            .await
            .unwrap();
        assert_eq!(result.url, uri);
        assert!(result.response.is_none());
    }

    #[tokio::test]
    async fn resolves_generic_alternate_link_from_a_page() {
        let (base, server) = spawn_test_server().await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let page_url = format!("{base}/page");

        let result = resolve_feed_url(&client, &DiscoveryConfig::default(), &page_url)
            .await
            .unwrap();
        assert_eq!(result.url, format!("{base}/feed.xml"));
        assert!(result.response.is_none());

        server.abort();
    }

    #[tokio::test]
    async fn unreachable_url_is_a_fetch_error() {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let result = resolve_feed_url(
            &client,
            &DiscoveryConfig::default(),
            "http://127.0.0.1:1/unreachable",
        )
        .await;
        assert!(matches!(result, Err(DiscoveryError::Fetch { .. })));
    }

    #[tokio::test]
    async fn error_status_is_reported_with_its_body() {
        let (base, server) = spawn_test_server().await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let result = resolve_feed_url(
            &client,
            &DiscoveryConfig::default(),
            &format!("{base}/missing"),
        )
        .await;
        let Err(err @ DiscoveryError::Http { status: 404, .. }) = result else {
            panic!("expected an HTTP error");
        };
        assert!(err.to_string().contains("no such page"));

        server.abort();
    }
}
