use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::config::AtprotoConfig;
use crate::feed::ParsedFeedResult;
use crate::http;

pub const PUBLICATION: &str = "site.standard.publication";

#[derive(Debug, thiserror::Error)]
pub enum AtprotoError {
    #[error("request to {url} failed: {message}")]
    Request { url: String, message: String },
    #[error("request to {url} failed: {}", crate::poll::http_error_message(*status, body))]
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
            body: crate::poll::error_body(&response.body),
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

/// Fetches a publication and its documents, shaped like a parsed feed.
pub async fn fetch_publication(
    _client: &reqwest::Client,
    _config: &AtprotoConfig,
    uri: &PublicationUri,
) -> Result<ParsedFeedResult, AtprotoError> {
    Err(AtprotoError::Invalid(format!(
        "fetching {uri} is not supported yet"
    )))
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
