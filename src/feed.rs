use chrono::{Utc, Weekday};
use quick_xml::events::Event;

use feed_rs::{model::Entry, model::Feed as ParsedFeed, parser};

#[derive(Debug, thiserror::Error)]
pub enum ParseError {
    #[error("failed to parse feed: {0}")]
    Feed(#[from] feed_rs::parser::ParseFeedError),
    #[error("feed has no link to its website")]
    MissingLink,
}

pub struct ParsedArticle {
    pub url: String,
    pub guid: String,
    pub title: Option<String>,
    pub content: String,
    pub summary: Option<String>,
    pub published_at: chrono::DateTime<Utc>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FeedHints {
    pub ttl_secs: Option<i64>,
    pub skip_hours: Vec<u32>,
    pub skip_days: Vec<Weekday>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum SkipReason {
    NoLink { entry_id: String },
    NoDate { url: String },
    Malformed { entry_id: String, reason: String },
}

pub struct ParsedFeedResult {
    pub title: Option<String>,
    pub link: String,
    pub articles: Vec<ParsedArticle>,
    pub skipped: Vec<SkipReason>,
    pub hints: FeedHints,
}

// feed-rs defaults an Atom <link>'s rel to "alternate" only when the XML
// omits the attribute (parser/atom/mod.rs), and RSS2 links always get
// rel: None - so this reliably picks the human-facing site link over a
// "self" link pointing back at the feed's own XML.
fn select_display_link(links: &[feed_rs::model::Link]) -> Option<String> {
    links
        .iter()
        .find(|l| matches!(l.rel.as_deref(), None | Some("alternate")))
        .or_else(|| links.first())
        .map(|l| l.href.clone())
}

// RSS 1.0/2.0 require a channel-level <link>, and Atom strongly recommends
// an alternate <link>; a feed with neither is treated as malformed rather
// than silently degraded.
pub fn parse_feed(bytes: &[u8], base_uri: &str) -> Result<ParsedFeedResult, ParseError> {
    let feed = parser::Builder::new()
        .base_uri(Some(base_uri))
        .id_generator(|links, _title, _uri| {
            links.first().map(|l| l.href.clone()).unwrap_or_default()
        })
        .build()
        .parse(bytes)?;
    let title = feed.title.as_ref().map(|t| t.content.clone());
    let link = select_display_link(&feed.links).ok_or(ParseError::MissingLink)?;
    let hints = parse_hints(bytes, feed.ttl);
    let (articles, skipped) = process_feed(feed);
    Ok(ParsedFeedResult {
        title,
        link,
        articles,
        skipped,
        hints,
    })
}

// feed-rs exposes RSS <ttl> but not <skipHours>/<skipDays>, so those are
// read with an XML parser. Per RSS 2.0, only rss/channel/skipHours/hour
// (0-23, GMT) and rss/channel/skipDays/day (Monday-Sunday) count.
fn parse_hints(bytes: &[u8], ttl_minutes: Option<u32>) -> FeedHints {
    let mut hints = FeedHints {
        ttl_secs: ttl_minutes.map(|m| i64::from(m) * 60),
        ..Default::default()
    };
    let mut reader = quick_xml::Reader::from_reader(bytes);
    reader.config_mut().trim_text(true);
    let mut path: Vec<Vec<u8>> = Vec::new();

    loop {
        let text = match reader.read_event() {
            Ok(Event::Start(e)) => {
                path.push(e.name().as_ref().to_vec());
                continue;
            }
            Ok(Event::End(_)) => {
                path.pop();
                continue;
            }
            Ok(Event::Text(t)) => t.decode().ok().map(|t| t.into_owned()),
            Ok(Event::CData(t)) => t.decode().ok().map(|t| t.into_owned()),
            Ok(Event::Eof) | Err(_) => break,
            Ok(_) => continue,
        };
        let Some(text) = text else { continue };
        match path
            .iter()
            .map(Vec::as_slice)
            .collect::<Vec<_>>()
            .as_slice()
        {
            [b"rss", b"channel", b"skipHours", b"hour"] => {
                if let Some(hour) = text.trim().parse().ok().filter(|h| *h <= 23) {
                    hints.skip_hours.push(hour);
                }
            }
            [b"rss", b"channel", b"skipDays", b"day"] => {
                if let Some(day) = rss_weekday(text.trim()) {
                    hints.skip_days.push(day);
                }
            }
            _ => {}
        }
    }
    hints
}

fn rss_weekday(name: &str) -> Option<Weekday> {
    Some(match name {
        "Monday" => Weekday::Mon,
        "Tuesday" => Weekday::Tue,
        "Wednesday" => Weekday::Wed,
        "Thursday" => Weekday::Thu,
        "Friday" => Weekday::Fri,
        "Saturday" => Weekday::Sat,
        "Sunday" => Weekday::Sun,
        _ => return None,
    })
}

pub fn log_skipped(skipped: &[SkipReason]) {
    for reason in skipped {
        match reason {
            SkipReason::NoLink { entry_id } => {
                tracing::warn!(entry_id = %entry_id, "skipping entry: no link")
            }
            SkipReason::NoDate { url } => {
                tracing::warn!(url = %url, "skipping entry: no published or updated date")
            }
            SkipReason::Malformed { entry_id, reason } => {
                tracing::warn!(entry_id = %entry_id, reason = %reason, "skipping entry: malformed")
            }
        }
    }
}

fn process_feed(feed: ParsedFeed) -> (Vec<ParsedArticle>, Vec<SkipReason>) {
    let mut articles = Vec::new();
    let mut skipped = Vec::new();

    for entry in feed.entries {
        match create_parsed_article(entry) {
            Ok(article) => articles.push(article),
            Err(reason) => skipped.push(reason),
        }
    }

    (articles, skipped)
}

fn create_parsed_article(entry: Entry) -> Result<ParsedArticle, SkipReason> {
    let Some(link) = entry.links.first() else {
        return Err(SkipReason::NoLink { entry_id: entry.id });
    };

    let Some(published_at) = entry.published.or(entry.updated) else {
        return Err(SkipReason::NoDate {
            url: link.href.clone(),
        });
    };

    let summary = entry.summary.as_ref().map(|s| s.content.clone());

    let content = entry
        .content
        .and_then(|c| c.body)
        .or_else(|| summary.clone())
        .unwrap_or_default();

    let title = entry.title.map(|t| t.content);

    Ok(ParsedArticle {
        url: link.href.clone(),
        guid: entry.id,
        title,
        content,
        summary,
        published_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE_URI: &str = "https://example.com/feed.xml";

    const RSS_HAPPY_PATH: &str = r#"<rss version="2.0"><channel>
        <title>RSS Feed</title>
        <link>https://example.com</link>
        <item>
            <title>Item One</title>
            <link>https://example.com/one</link>
            <pubDate>Mon, 01 Jan 2026 00:00:00 GMT</pubDate>
            <description>Item one body</description>
        </item>
    </channel></rss>"#;

    const ATOM_HAPPY_PATH: &str = r#"<feed xmlns="http://www.w3.org/2005/Atom">
        <title>Atom Feed</title>
        <link href="https://example.com"/>
        <entry>
            <id>urn:test:one</id>
            <title>Entry One</title>
            <link href="https://example.com/one"/>
            <updated>2026-01-01T00:00:00Z</updated>
            <content>Entry one body</content>
        </entry>
    </feed>"#;

    #[test]
    fn rss_happy_path_extracts_title_and_articles() {
        let result = parse_feed(RSS_HAPPY_PATH.as_bytes(), BASE_URI).unwrap();
        assert_eq!(result.title.as_deref(), Some("RSS Feed"));
        assert_eq!(result.articles.len(), 1);
        assert!(result.skipped.is_empty());
        let article = &result.articles[0];
        assert_eq!(article.guid, "https://example.com/one");
        assert_eq!(article.url, "https://example.com/one");
        assert_eq!(article.title.as_deref(), Some("Item One"));
    }

    #[test]
    fn atom_happy_path_extracts_title_and_articles() {
        let result = parse_feed(ATOM_HAPPY_PATH.as_bytes(), BASE_URI).unwrap();
        assert_eq!(result.title.as_deref(), Some("Atom Feed"));
        assert_eq!(result.articles.len(), 1);
        assert!(result.skipped.is_empty());
        let article = &result.articles[0];
        // Atom entries carry an explicit <id>, so feed-rs uses it directly
        // rather than falling back to the custom id_generator.
        assert_eq!(article.guid, "urn:test:one");
        assert_eq!(article.url, "https://example.com/one");
        assert_eq!(article.title.as_deref(), Some("Entry One"));
    }

    #[test]
    fn entry_with_no_link_is_skipped() {
        let xml = r#"<feed xmlns="http://www.w3.org/2005/Atom">
            <title>Feed</title>
            <link href="https://example.com"/>
            <entry>
                <id>urn:test:no-link</id>
                <updated>2026-01-01T00:00:00Z</updated>
            </entry>
        </feed>"#;
        let result = parse_feed(xml.as_bytes(), BASE_URI).unwrap();
        assert!(result.articles.is_empty());
        assert_eq!(
            result.skipped,
            vec![SkipReason::NoLink {
                entry_id: "urn:test:no-link".to_string()
            }]
        );
    }

    #[test]
    fn entry_with_no_date_is_skipped() {
        let xml = r#"<feed xmlns="http://www.w3.org/2005/Atom">
            <title>Feed</title>
            <link href="https://example.com"/>
            <entry>
                <id>urn:test:no-date</id>
                <link href="https://example.com/no-date"/>
            </entry>
        </feed>"#;
        let result = parse_feed(xml.as_bytes(), BASE_URI).unwrap();
        assert!(result.articles.is_empty());
        assert_eq!(
            result.skipped,
            vec![SkipReason::NoDate {
                url: "https://example.com/no-date".to_string()
            }]
        );
    }

    #[test]
    fn multiple_links_use_the_first() {
        // No <id> element, so the custom id_generator (first link's href)
        // kicks in - this is what proves it survived the extraction.
        let xml = r#"<feed xmlns="http://www.w3.org/2005/Atom">
            <title>Feed</title>
            <link href="https://example.com"/>
            <entry>
                <link href="https://example.com/first"/>
                <link href="https://example.com/second"/>
                <updated>2026-01-01T00:00:00Z</updated>
            </entry>
        </feed>"#;
        let result = parse_feed(xml.as_bytes(), BASE_URI).unwrap();
        assert_eq!(result.articles.len(), 1);
        assert_eq!(result.articles[0].guid, "https://example.com/first");
        assert_eq!(result.articles[0].url, "https://example.com/first");
    }

    #[test]
    fn atom_feed_prefers_alternate_link_over_self() {
        let xml = r#"<feed xmlns="http://www.w3.org/2005/Atom">
            <title>Feed</title>
            <link rel="self" href="https://example.com/feed.xml"/>
            <link rel="alternate" href="https://example.com/site"/>
        </feed>"#;
        let result = parse_feed(xml.as_bytes(), BASE_URI).unwrap();
        assert_eq!(result.link, "https://example.com/site");
    }

    #[test]
    fn feed_with_no_links_is_a_parse_error() {
        let xml = r#"<feed xmlns="http://www.w3.org/2005/Atom">
            <title>Feed</title>
        </feed>"#;
        let result = parse_feed(xml.as_bytes(), BASE_URI);
        assert!(matches!(result, Err(ParseError::MissingLink)));
    }

    #[test]
    fn relative_link_is_resolved_against_base_uri() {
        let xml = r#"<feed xmlns="http://www.w3.org/2005/Atom">
            <title>Feed</title>
            <link rel="alternate" href="../"/>
        </feed>"#;
        let result = parse_feed(xml.as_bytes(), "https://example.com/feed/atom.xml").unwrap();
        assert_eq!(result.link, "https://example.com/");
    }

    #[test]
    fn content_falls_back_to_summary_then_empty() {
        let with_summary = r#"<feed xmlns="http://www.w3.org/2005/Atom">
            <title>Feed</title>
            <link href="https://example.com"/>
            <entry>
                <id>urn:test:summary-only</id>
                <link href="https://example.com/summary-only"/>
                <updated>2026-01-01T00:00:00Z</updated>
                <summary>Just a summary</summary>
            </entry>
        </feed>"#;
        let result = parse_feed(with_summary.as_bytes(), BASE_URI).unwrap();
        assert_eq!(result.articles[0].content, "Just a summary");
        assert_eq!(
            result.articles[0].summary.as_deref(),
            Some("Just a summary")
        );

        let with_neither = r#"<feed xmlns="http://www.w3.org/2005/Atom">
            <title>Feed</title>
            <link href="https://example.com"/>
            <entry>
                <id>urn:test:neither</id>
                <link href="https://example.com/neither"/>
                <updated>2026-01-01T00:00:00Z</updated>
            </entry>
        </feed>"#;
        let result = parse_feed(with_neither.as_bytes(), BASE_URI).unwrap();
        assert_eq!(result.articles[0].content, "");
        assert_eq!(result.articles[0].summary, None);
    }

    #[test]
    fn invalid_bytes_return_parse_error() {
        let result = parse_feed(b"not a feed at all", BASE_URI);
        assert!(matches!(result, Err(ParseError::Feed(_))));
    }

    #[test]
    fn rss_poll_hints_are_parsed() {
        let xml = r#"<rss version="2.0"><channel>
            <title>Feed</title>
            <link>https://example.com</link>
            <ttl>90</ttl>
            <skipHours><hour>0</hour><hour> 7 </hour><hour><![CDATA[23]]></hour></skipHours>
            <skipDays><day>Saturday</day><day>Sunday</day></skipDays>
        </channel></rss>"#;
        let hints = parse_feed(xml.as_bytes(), BASE_URI).unwrap().hints;
        assert_eq!(hints.ttl_secs, Some(90 * 60));
        assert_eq!(hints.skip_hours, vec![0, 7, 23]);
        assert_eq!(hints.skip_days, vec![Weekday::Sat, Weekday::Sun]);

        let none = parse_feed(RSS_HAPPY_PATH.as_bytes(), BASE_URI)
            .unwrap()
            .hints;
        assert_eq!(none, FeedHints::default());
    }

    #[test]
    fn skip_values_outside_the_rss_spec_are_ignored() {
        let xml = r#"<rss version="2.0"><channel>
            <title>Feed</title>
            <link>https://example.com</link>
            <skipHours><hour>24</hour><hour>-1</hour><hour>x</hour><hour>5</hour></skipHours>
            <skipDays><day>Mon</day><day>monday</day><day>Funday</day><day>Friday</day></skipDays>
        </channel></rss>"#;
        let hints = parse_hints(xml.as_bytes(), None);
        assert_eq!(hints.skip_hours, vec![5]);
        assert_eq!(hints.skip_days, vec![Weekday::Fri]);
    }

    #[test]
    fn skip_elements_outside_the_channel_are_ignored() {
        let xml = r#"<rss version="2.0"><channel>
            <title>Feed</title>
            <link>https://example.com</link>
            <!-- <skipHours><hour>1</hour></skipHours> -->
            <item>
                <title>About RSS</title>
                <link>https://example.com/rss</link>
                <description><![CDATA[Use <skipHours><hour>2</hour></skipHours> like this.]]></description>
                <skipDays><day>Monday</day></skipDays>
            </item>
            <x:skipHours xmlns:x="urn:x"><x:hour>3</x:hour></x:skipHours>
        </channel></rss>"#;
        assert_eq!(parse_hints(xml.as_bytes(), None), FeedHints::default());
    }
}
