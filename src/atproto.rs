use crate::config::AtprotoConfig;
use crate::feed::ParsedFeedResult;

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
