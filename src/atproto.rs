use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::config::AtprotoConfig;
use crate::feed::{ParsedArticle, ParsedFeedResult, SkipReason, excerpt_text};
use crate::http;

pub const PUBLICATION: &str = "site.standard.publication";
const DOCUMENT: &str = "site.standard.document";
// Repos list newest first only when record keys are TIDs, as the lexicon
// requires; some publishers key documents by slug anyway, so the whole
// collection is read, up to a bound for very large repos.
const DOCUMENT_PAGES: usize = 10;
const PAGE_SIZE: &str = "100";

#[derive(Debug, thiserror::Error)]
pub enum AtprotoError {
    #[error("request to {url} failed: {message}")]
    Request { url: String, message: String },
    #[error("request to {url} failed: {}", crate::http::http_error_message(*status, body))]
    Http {
        url: String,
        status: u16,
        body: String,
    },
    #[error("{0}")]
    Invalid(String),
}

/// A `site.standard.publication` record, addressed by its owner's DID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicationUri {
    pub did: String,
    pub rkey: String,
}

impl PublicationUri {
    pub fn parse(uri: &str) -> Result<Self, &'static str> {
        let rest = uri.strip_prefix("at://").ok_or("it is not an at:// URI")?;
        let mut parts = rest.split('/');
        let (Some(did), Some(collection), Some(rkey), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err("it must name a record: at://<did>/site.standard.publication/<rkey>");
        };
        if !did.starts_with("did:") || !did.chars().all(is_did_char) {
            return Err("its authority must be a DID, not a handle");
        }
        if collection != PUBLICATION {
            return Err("it must name a site.standard.publication record");
        }
        if rkey.is_empty() || rkey == "." || rkey == ".." || !rkey.chars().all(is_rkey_char) {
            return Err("its record key is not valid");
        }
        Ok(PublicationUri {
            did: did.to_string(),
            rkey: rkey.to_string(),
        })
    }
}

impl std::fmt::Display for PublicationUri {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "at://{}/{PUBLICATION}/{}", self.did, self.rkey)
    }
}

fn is_did_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || "._:%-".contains(c)
}

fn is_rkey_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || "._:~-".contains(c)
}

#[derive(Debug, Deserialize)]
struct DidDocument {
    id: String,
    #[serde(default)]
    service: Vec<Service>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Service {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    service_endpoint: serde_json::Value,
}

fn did_document_url(config: &AtprotoConfig, did: &str) -> Result<String, AtprotoError> {
    if did.starts_with("did:plc:") {
        let directory = config.plc_directory.trim_end_matches('/');
        return Ok(format!("{directory}/{did}"));
    }
    // atproto only allows hostname-level did:web, whose port (if any) is
    // percent-encoded.
    if let Some(host) = did.strip_prefix("did:web:")
        && !host.contains(':')
    {
        let host = host.replace("%3A", ":").replace("%3a", ":");
        return Ok(format!("https://{host}/.well-known/did.json"));
    }
    Err(AtprotoError::Invalid(format!("unsupported DID {did}")))
}

fn pds_endpoint(did: &str, document: &DidDocument) -> Result<String, AtprotoError> {
    if document.id != did {
        return Err(AtprotoError::Invalid(format!(
            "DID document for {did} is for {}",
            document.id
        )));
    }
    document
        .service
        .iter()
        .find(|s| s.id.ends_with("#atproto_pds") && s.kind == "AtprotoPersonalDataServer")
        .and_then(|s| s.service_endpoint.as_str())
        .map(|endpoint| endpoint.trim_end_matches('/').to_string())
        .ok_or_else(|| AtprotoError::Invalid(format!("{did} has no PDS")))
}

async fn get_json<T: DeserializeOwned>(
    client: &reqwest::Client,
    url: &str,
) -> Result<T, AtprotoError> {
    let response = http::get(client, url, Default::default())
        .await
        .map_err(|e| AtprotoError::Request {
            url: url.to_string(),
            message: http::describe_error(&e),
        })?;
    if response.status != 200 {
        return Err(AtprotoError::Http {
            url: url.to_string(),
            status: response.status,
            body: response.error_body(),
        });
    }
    serde_json::from_slice(&response.body)
        .map_err(|e| AtprotoError::Invalid(format!("{url} returned unexpected JSON: {e}")))
}

/// The base URL of the server that hosts `did`'s records.
pub async fn resolve_pds(
    client: &reqwest::Client,
    config: &AtprotoConfig,
    did: &str,
) -> Result<String, AtprotoError> {
    let document = get_json(client, &did_document_url(config, did)?).await?;
    pds_endpoint(did, &document)
}

/// A record as listed by a PDS. Values are decoded one at a time, so that
/// one malformed document does not lose the rest.
#[derive(Debug, Deserialize)]
pub struct Record {
    pub uri: String,
    pub value: serde_json::Value,
}

#[derive(Debug, Deserialize)]
struct Publication {
    url: String,
    name: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Document {
    site: String,
    title: String,
    published_at: String,
    path: Option<String>,
    description: Option<String>,
    text_content: Option<String>,
}

/// Shapes a publication and documents from its owner's repo like a parsed
/// feed. Documents that belong to another publication are left out.
pub fn publication_feed(
    uri: &PublicationUri,
    publication: serde_json::Value,
    documents: Vec<Record>,
) -> Result<ParsedFeedResult, AtprotoError> {
    let publication: Publication = serde_json::from_value(publication)
        .map_err(|e| AtprotoError::Invalid(format!("{uri} is not a valid publication: {e}")))?;
    if !matches!(reqwest::Url::parse(&publication.url), Ok(url) if matches!(url.scheme(), "http" | "https"))
    {
        return Err(AtprotoError::Invalid(format!(
            "{uri} has a url that is not a web address: {}",
            publication.url
        )));
    }

    let site = uri.to_string();
    let mut articles = Vec::new();
    let mut skipped = Vec::new();
    for record in documents {
        let document: Document = match serde_json::from_value(record.value) {
            Ok(document) => document,
            Err(e) => {
                skipped.push(SkipReason::Malformed {
                    entry_id: record.uri,
                    reason: e.to_string(),
                });
                continue;
            }
        };
        if document.site != site {
            continue;
        }
        match document_article(&publication.url, record.uri, document) {
            Ok(article) => articles.push(article),
            Err(reason) => skipped.push(reason),
        }
    }

    Ok(ParsedFeedResult {
        title: Some(publication.name),
        link: publication.url,
        articles,
        skipped,
        hints: Default::default(),
    })
}

fn document_article(
    base: &str,
    uri: String,
    document: Document,
) -> Result<ParsedArticle, SkipReason> {
    let Some(path) = document.path else {
        return Err(SkipReason::NoLink { entry_id: uri });
    };
    let url = canonical_url(base, &path);
    let Ok(published_at) = chrono::DateTime::parse_from_rfc3339(&document.published_at) else {
        return Err(SkipReason::NoDate { url });
    };
    let summary = document
        .description
        .as_deref()
        .and_then(excerpt_text)
        .or_else(|| document.text_content.as_deref().and_then(excerpt_text));
    let content = document
        .text_content
        .map(|text| text_to_html(&text))
        .or_else(|| {
            document
                .description
                .map(|d| quick_xml::escape::escape(d.as_str()).into_owned())
        })
        .unwrap_or_default();
    Ok(ParsedArticle {
        url,
        guid: uri,
        title: Some(document.title),
        content,
        summary,
        published_at: published_at.to_utc(),
    })
}

fn canonical_url(base: &str, path: &str) -> String {
    let base = base.trim_end_matches('/');
    if path.starts_with('/') {
        format!("{base}{path}")
    } else {
        format!("{base}/{path}")
    }
}

// textContent is plain text: paragraphs are separated by blank lines.
fn text_to_html(text: &str) -> String {
    let normalized = text.replace("\r\n", "\n");
    normalized
        .split("\n\n")
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(|p| {
            format!(
                "<p>{}</p>",
                quick_xml::escape::escape(p).replace('\n', "<br>")
            )
        })
        .collect()
}

/// Fetches a publication and its documents, shaped like a parsed feed.
pub async fn fetch_publication(
    client: &reqwest::Client,
    config: &AtprotoConfig,
    uri: &PublicationUri,
) -> Result<ParsedFeedResult, AtprotoError> {
    let pds = resolve_pds(client, config, &uri.did).await?;

    let publication: Record = get_json(
        client,
        &xrpc_url(
            &pds,
            "com.atproto.repo.getRecord",
            &[
                ("repo", &uri.did),
                ("collection", PUBLICATION),
                ("rkey", &uri.rkey),
            ],
        )?,
    )
    .await?;

    let mut documents = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..DOCUMENT_PAGES {
        let mut params = vec![
            ("repo", uri.did.as_str()),
            ("collection", DOCUMENT),
            ("limit", PAGE_SIZE),
        ];
        if let Some(cursor) = &cursor {
            params.push(("cursor", cursor));
        }
        let page: RecordPage = get_json(
            client,
            &xrpc_url(&pds, "com.atproto.repo.listRecords", &params)?,
        )
        .await?;
        let done = page.records.is_empty() || page.cursor.is_none();
        documents.extend(page.records);
        cursor = page.cursor;
        if done {
            break;
        }
    }

    publication_feed(uri, publication.value, documents)
}

#[derive(Debug, Deserialize)]
struct RecordPage {
    records: Vec<Record>,
    cursor: Option<String>,
}

fn xrpc_url(pds: &str, method: &str, params: &[(&str, &str)]) -> Result<String, AtprotoError> {
    reqwest::Url::parse_with_params(&format!("{pds}/xrpc/{method}"), params)
        .map(String::from)
        .map_err(|e| AtprotoError::Invalid(format!("PDS address {pds} is not valid: {e}")))
}

#[cfg(test)]
pub(crate) mod test_server {
    use axum::{
        Json, Router,
        extract::{Query, State},
        http::StatusCode,
        response::IntoResponse,
        routing::get,
    };
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use super::*;

    pub const DID: &str = "did:plc:testpublisher";
    pub const URI: &str = "at://did:plc:testpublisher/site.standard.publication/blog";

    /// A PLC directory and PDS in one, serving a single repo.
    pub struct FakeRepo {
        pub config: AtprotoConfig,
        pub documents: Arc<Mutex<Vec<serde_json::Value>>>,
        pub failing: Arc<Mutex<bool>>,
        server: tokio::task::JoinHandle<()>,
    }

    impl Drop for FakeRepo {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    impl FakeRepo {
        pub fn add_document(&self, rkey: &str, path: &str, title: &str) {
            self.documents.lock().unwrap().push(serde_json::json!({
                "uri": format!("at://{DID}/site.standard.document/{rkey}"),
                "value": {
                    "site": URI,
                    "path": path,
                    "title": title,
                    "publishedAt": "2026-01-01T00:00:00Z"
                }
            }));
        }
    }

    #[derive(Clone)]
    struct Repo {
        base: String,
        documents: Arc<Mutex<Vec<serde_json::Value>>>,
        failing: Arc<Mutex<bool>>,
    }

    pub async fn spawn(publication_url: &str) -> FakeRepo {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let repo = Repo {
            base: base.clone(),
            documents: Default::default(),
            failing: Default::default(),
        };
        let publication = serde_json::json!({
            "uri": URI,
            "value": { "url": publication_url, "name": "Test Publication" }
        });
        let app = Router::new()
            .route(
                &format!("/{DID}"),
                get(|State(repo): State<Repo>| async move {
                    Json(serde_json::json!({
                        "id": DID,
                        "service": [{
                            "id": "#atproto_pds",
                            "type": "AtprotoPersonalDataServer",
                            "serviceEndpoint": repo.base
                        }]
                    }))
                }),
            )
            .route(
                "/xrpc/com.atproto.repo.getRecord",
                get(move |State(repo): State<Repo>| async move {
                    if *repo.failing.lock().unwrap() {
                        return (StatusCode::BAD_GATEWAY, "upstream down").into_response();
                    }
                    Json(publication).into_response()
                }),
            )
            .route("/xrpc/com.atproto.repo.listRecords", get(list_records))
            .with_state(repo.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        FakeRepo {
            config: AtprotoConfig {
                plc_directory: base,
            },
            documents: repo.documents,
            failing: repo.failing,
            server,
        }
    }

    // Pages of one record, last added first, with the index as the cursor.
    // Like real PDSes, it returns a cursor even on the last page.
    async fn list_records(
        State(repo): State<Repo>,
        Query(params): Query<HashMap<String, String>>,
    ) -> Json<serde_json::Value> {
        let documents = repo.documents.lock().unwrap();
        let start: usize = params.get("cursor").map_or(0, |c| c.parse().unwrap());
        let records: Vec<_> = documents
            .iter()
            .rev()
            .skip(start)
            .take(1)
            .cloned()
            .collect();
        let cursor = (start + 1).to_string();
        Json(serde_json::json!({ "records": records, "cursor": cursor }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const URI: &str =
        "at://did:plc:ewvi7nxzyoun6zhxrhs64oiz/site.standard.publication/3memeaezix223";

    #[test]
    fn publication_uri_round_trips() {
        let uri = PublicationUri::parse(URI).unwrap();
        assert_eq!(uri.did, "did:plc:ewvi7nxzyoun6zhxrhs64oiz");
        assert_eq!(uri.rkey, "3memeaezix223");
        assert_eq!(uri.to_string(), URI);
    }

    #[test]
    fn publication_uri_accepts_did_web_and_non_tid_keys() {
        let uri = PublicationUri::parse("at://did:web:example.com/site.standard.publication/self")
            .unwrap();
        assert_eq!(uri.did, "did:web:example.com");
        assert_eq!(uri.rkey, "self");
    }

    fn config(plc_directory: &str) -> AtprotoConfig {
        AtprotoConfig {
            plc_directory: plc_directory.to_string(),
        }
    }

    fn did_document(id: &str, services: serde_json::Value) -> DidDocument {
        serde_json::from_value(serde_json::json!({ "id": id, "service": services })).unwrap()
    }

    #[test]
    fn did_document_urls() {
        let config = config("https://plc.example/");
        assert_eq!(
            did_document_url(&config, "did:plc:abc").unwrap(),
            "https://plc.example/did:plc:abc"
        );
        assert_eq!(
            did_document_url(&config, "did:web:example.com").unwrap(),
            "https://example.com/.well-known/did.json"
        );
        assert_eq!(
            did_document_url(&config, "did:web:localhost%3A8080").unwrap(),
            "https://localhost:8080/.well-known/did.json"
        );
        assert!(did_document_url(&config, "did:web:example.com:user").is_err());
        assert!(did_document_url(&config, "did:key:z6Mk").is_err());
    }

    #[test]
    fn pds_endpoint_is_the_atproto_pds_service() {
        let document = did_document(
            "did:plc:abc",
            serde_json::json!([
                { "id": "#other", "type": "AtprotoPersonalDataServer", "serviceEndpoint": "https://wrong.example" },
                { "id": "did:plc:abc#atproto_pds", "type": "AtprotoPersonalDataServer", "serviceEndpoint": "https://pds.example/" }
            ]),
        );
        assert_eq!(
            pds_endpoint("did:plc:abc", &document).unwrap(),
            "https://pds.example"
        );
    }

    #[test]
    fn pds_endpoint_requires_a_matching_document_and_service() {
        let services = serde_json::json!([
            { "id": "#atproto_pds", "type": "AtprotoPersonalDataServer", "serviceEndpoint": "https://pds.example" }
        ]);
        assert!(pds_endpoint("did:plc:abc", &did_document("did:plc:xyz", services)).is_err());
        assert!(
            pds_endpoint(
                "did:plc:abc",
                &did_document("did:plc:abc", serde_json::json!([]))
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn resolve_pds_reads_the_plc_directory() {
        use axum::{Json, Router, routing::get};

        let app = Router::new().route(
            "/did:plc:abc",
            get(|| async {
                Json(serde_json::json!({
                    "id": "did:plc:abc",
                    "service": [{ "id": "#atproto_pds", "type": "AtprotoPersonalDataServer", "serviceEndpoint": "https://pds.example" }]
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = crate::http::client_builder().no_proxy().build().unwrap();

        let pds = resolve_pds(&client, &config(&base), "did:plc:abc")
            .await
            .unwrap();
        assert_eq!(pds, "https://pds.example");

        let missing = resolve_pds(&client, &config(&base), "did:plc:nope").await;
        assert!(matches!(
            missing,
            Err(AtprotoError::Http { status: 404, .. })
        ));

        server.abort();
    }

    fn publication_uri() -> PublicationUri {
        PublicationUri::parse(URI).unwrap()
    }

    fn publication() -> serde_json::Value {
        serde_json::json!({
            "$type": "site.standard.publication",
            "url": "https://atproto.com/blog",
            "name": "AT Protocol"
        })
    }

    fn document(rkey: &str, value: serde_json::Value) -> Record {
        Record {
            uri: format!("at://did:plc:ewvi7nxzyoun6zhxrhs64oiz/site.standard.document/{rkey}"),
            value,
        }
    }

    #[test]
    fn publication_becomes_a_feed_of_its_documents() {
        let documents = vec![document(
            "3n3uiyx6i3g26",
            serde_json::json!({
                "$type": "site.standard.document",
                "site": URI,
                "path": "/post-quantum-atproto",
                "title": "Post-Quantum Atproto",
                "description": "Where atproto stands & what's next",
                "textContent": "First paragraph.\nSame paragraph.\n\n<Second>",
                "publishedAt": "2026-12-04T05:00:00.000Z"
            }),
        )];

        let feed = publication_feed(&publication_uri(), publication(), documents).unwrap();
        assert_eq!(feed.title.as_deref(), Some("AT Protocol"));
        assert_eq!(feed.link, "https://atproto.com/blog");
        assert!(feed.skipped.is_empty());
        let [article] = feed.articles.as_slice() else {
            panic!("expected one article");
        };
        assert_eq!(
            article.guid,
            "at://did:plc:ewvi7nxzyoun6zhxrhs64oiz/site.standard.document/3n3uiyx6i3g26"
        );
        assert_eq!(article.url, "https://atproto.com/blog/post-quantum-atproto");
        assert_eq!(article.title.as_deref(), Some("Post-Quantum Atproto"));
        assert_eq!(
            article.summary.as_deref(),
            Some("Where atproto stands & what's next")
        );
        assert_eq!(
            article.content,
            "<p>First paragraph.<br>Same paragraph.</p><p>&lt;Second&gt;</p>"
        );
        assert_eq!(article.published_at.timestamp(), 1_796_360_400);
    }

    #[test]
    fn document_without_text_falls_back_to_its_description() {
        let documents = vec![document(
            "a",
            serde_json::json!({
                "site": URI, "path": "a", "title": "A",
                "description": "Summary", "publishedAt": "2026-01-01T00:00:00Z"
            }),
        )];
        let feed = publication_feed(&publication_uri(), publication(), documents).unwrap();
        assert_eq!(feed.articles[0].url, "https://atproto.com/blog/a");
        assert_eq!(feed.articles[0].content, "Summary");
    }

    #[test]
    fn document_without_description_is_summarised_from_its_text() {
        let documents = vec![document(
            "a",
            serde_json::json!({
                "site": URI, "path": "a", "title": "A",
                "textContent": "First.\n\n<Second>", "publishedAt": "2026-01-01T00:00:00Z"
            }),
        )];
        let feed = publication_feed(&publication_uri(), publication(), documents).unwrap();
        assert_eq!(feed.articles[0].summary.as_deref(), Some("First. <Second>"));
    }

    #[test]
    fn other_publications_documents_are_left_out() {
        let documents = vec![
            document(
                "other",
                serde_json::json!({
                    "site": "at://did:plc:ewvi7nxzyoun6zhxrhs64oiz/site.standard.publication/other",
                    "path": "/x", "title": "X", "publishedAt": "2026-01-01T00:00:00Z"
                }),
            ),
            document(
                "loose",
                serde_json::json!({
                    "site": "https://example.com",
                    "path": "/y", "title": "Y", "publishedAt": "2026-01-01T00:00:00Z"
                }),
            ),
        ];
        let feed = publication_feed(&publication_uri(), publication(), documents).unwrap();
        assert!(feed.articles.is_empty());
        assert!(feed.skipped.is_empty());
    }

    #[test]
    fn unusable_documents_are_skipped_with_a_reason() {
        let documents = vec![
            document(
                "nopath",
                serde_json::json!({ "site": URI, "title": "T", "publishedAt": "2026-01-01T00:00:00Z" }),
            ),
            document(
                "baddate",
                serde_json::json!({ "site": URI, "path": "/d", "title": "T", "publishedAt": "yesterday" }),
            ),
            document("notitle", serde_json::json!({ "site": URI, "path": "/t" })),
        ];
        let feed = publication_feed(&publication_uri(), publication(), documents).unwrap();
        assert!(feed.articles.is_empty());
        assert!(matches!(
            feed.skipped.as_slice(),
            [
                SkipReason::NoLink { .. },
                SkipReason::NoDate { .. },
                SkipReason::Malformed { .. }
            ]
        ));
    }

    #[test]
    fn publication_needs_a_web_url_and_a_name() {
        for value in [
            serde_json::json!({ "url": "https://example.com" }),
            serde_json::json!({ "url": "at://did:plc:abc", "name": "N" }),
        ] {
            assert!(publication_feed(&publication_uri(), value, vec![]).is_err());
        }
    }

    #[test]
    fn canonical_urls_join_base_and_path_with_one_slash() {
        assert_eq!(canonical_url("https://a.com", "/p"), "https://a.com/p");
        assert_eq!(canonical_url("https://a.com/", "/p"), "https://a.com/p");
        assert_eq!(
            canonical_url("https://a.com/blog/", "p/"),
            "https://a.com/blog/p/"
        );
    }

    #[tokio::test]
    async fn fetch_publication_reads_every_page_until_an_empty_one() {
        let repo = test_server::spawn("https://example.com/blog").await;
        // A slug key sorts anywhere; here the first record added is listed last.
        repo.add_document("newest-post", "/newest", "Newest");
        for i in 0..4 {
            repo.add_document(
                &format!("d{i}"),
                &format!("/post-{i}"),
                &format!("Post {i}"),
            );
        }
        let client = crate::http::client_builder().no_proxy().build().unwrap();
        let uri = PublicationUri::parse(test_server::URI).unwrap();

        let feed = fetch_publication(&client, &repo.config, &uri)
            .await
            .unwrap();
        assert_eq!(feed.title.as_deref(), Some("Test Publication"));
        assert_eq!(feed.link, "https://example.com/blog");
        let urls: Vec<&str> = feed.articles.iter().map(|a| a.url.as_str()).collect();
        assert_eq!(
            urls,
            [
                "https://example.com/blog/post-3",
                "https://example.com/blog/post-2",
                "https://example.com/blog/post-1",
                "https://example.com/blog/post-0",
                "https://example.com/blog/newest"
            ]
        );
    }

    #[tokio::test]
    async fn fetch_publication_reads_at_most_ten_pages() {
        let repo = test_server::spawn("https://example.com").await;
        for i in 0..12 {
            repo.add_document(
                &format!("d{i}"),
                &format!("/post-{i}"),
                &format!("Post {i}"),
            );
        }
        let client = crate::http::client_builder().no_proxy().build().unwrap();
        let uri = PublicationUri::parse(test_server::URI).unwrap();

        let feed = fetch_publication(&client, &repo.config, &uri)
            .await
            .unwrap();
        // One record per page in the fake, so the two added first are not read.
        assert_eq!(feed.articles.len(), 10);
        assert_eq!(feed.articles[9].url, "https://example.com/post-2");
    }

    #[tokio::test]
    async fn fetch_publication_reports_server_errors() {
        let repo = test_server::spawn("https://example.com").await;
        *repo.failing.lock().unwrap() = true;
        let client = crate::http::client_builder().no_proxy().build().unwrap();
        let uri = PublicationUri::parse(test_server::URI).unwrap();

        let result = fetch_publication(&client, &repo.config, &uri).await;
        assert!(matches!(
            result,
            Err(AtprotoError::Http { status: 502, .. })
        ));
    }

    #[test]
    fn publication_uri_rejects_other_shapes() {
        for uri in [
            "https://example.com",
            "at://did:plc:abc",
            "at://did:plc:abc/site.standard.publication",
            "at://did:plc:abc/site.standard.document/3abc",
            "at://example.com/site.standard.publication/3abc",
            "at://did:plc:abc/site.standard.publication/3abc/extra",
            "at://did:plc:abc/site.standard.publication/..",
            "at://did:plc:abc/site.standard.publication/a b",
        ] {
            assert!(PublicationUri::parse(uri).is_err(), "{uri:?}");
        }
    }
}
