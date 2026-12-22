use chrono::{Utc, Weekday};
use quick_xml::events::Event;

use feed_rs::{
    model::{Content, Entry, Feed as ParsedFeed, FeedType},
    parser,
};
use html2text::render::TrivialDecorator;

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
    let feed_type = feed.feed_type;
    let mut articles = Vec::new();
    let mut skipped = Vec::new();

    for entry in feed.entries {
        match create_parsed_article(entry, &feed_type) {
            Ok(article) => articles.push(article),
            Err(reason) => skipped.push(reason),
        }
    }

    (articles, skipped)
}

const EXCERPT_MAX_CHARS: usize = 300;

/// Collapses whitespace and cuts plain text to a short excerpt, on a word
/// boundary where there is one. `None` if there is no text.
pub fn excerpt_text(text: &str) -> Option<String> {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty() {
        return None;
    }
    if text.chars().count() <= EXCERPT_MAX_CHARS {
        return Some(text);
    }
    // Cutting at the last space, or before the last char when there is none,
    // leaves room for the ellipsis.
    let head: String = text.chars().take(EXCERPT_MAX_CHARS).collect();
    let cut = head
        .rfind(' ')
        .or_else(|| head.char_indices().last().map(|(i, _)| i))
        .unwrap_or(0);
    Some(format!("{}…", &head[..cut]))
}

// Publishers often put the whole article in an RSS <description>, so a
// feed's summary can't be assumed to be short, or to be plain text.
fn excerpt_html(html: &str) -> Option<String> {
    // Lines are joined again by excerpt_text, so the width only has to be
    // longer than any word that could fit in an excerpt.
    const WIDTH: usize = 10_000;
    let text = html2text::config::with_decorator(TrivialDecorator::new())
        .raw_mode(true)
        .allow_width_overflow()
        .string_from_read(html.as_bytes(), WIDTH)
        .ok()?;
    excerpt_text(&text)
}

// Atom and JSON Feed say whether text is plain, where a "<" is literal. RSS
// doesn't, and feed-rs labels RSS 1.0 descriptions as plain text even though
// they often hold HTML.
fn excerpt(text: &str, content_type: &str, feed_type: &FeedType) -> Option<String> {
    let typed = matches!(feed_type, FeedType::Atom | FeedType::JSON);
    if typed && content_type == "text/plain" {
        excerpt_text(text)
    } else {
        excerpt_html(text)
    }
}

fn excerpt_content(content: &Content, feed_type: &FeedType) -> Option<String> {
    // Atom content of any other type is base64.
    if content.content_type.ty() != "text" {
        return None;
    }
    let body = content.body.as_deref()?;
    excerpt(body, content.content_type.as_str(), feed_type)
}

fn create_parsed_article(entry: Entry, feed_type: &FeedType) -> Result<ParsedArticle, SkipReason> {
    let Some(link) = entry.links.first() else {
        return Err(SkipReason::NoLink { entry_id: entry.id });
    };

    let Some(published_at) = entry.published.or(entry.updated) else {
        return Err(SkipReason::NoDate {
            url: link.href.clone(),
        });
    };

    let summary = entry
        .summary
        .as_ref()
        .and_then(|s| excerpt(&s.content, s.content_type.as_str(), feed_type))
        .or_else(|| {
            let content = entry.content.as_ref()?;
            excerpt_content(content, feed_type)
        });

    let content = entry
        .content
        .and_then(|c| c.body)
        .or(entry.summary.map(|s| s.content))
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
    fn full_article_in_description_is_kept_as_content_but_excerpted_as_summary() {
        let body = format!("<p>{}</p>", "word ".repeat(200));
        let xml = format!(
            r#"<rss version="2.0"><channel>
            <title>Feed</title><link>https://example.com</link>
            <item>
                <link>https://example.com/a</link>
                <pubDate>Thu, 01 Jan 2026 00:00:00 GMT</pubDate>
                <description><![CDATA[{body}]]></description>
            </item>
            </channel></rss>"#
        );
        let result = parse_feed(xml.as_bytes(), BASE_URI).unwrap();
        assert_eq!(result.articles[0].content, body);
        let summary = result.articles[0].summary.as_deref().unwrap();
        assert!(summary.starts_with("word word"));
        assert!(summary.ends_with("word…"));
        assert!(summary.chars().count() <= EXCERPT_MAX_CHARS);
    }

    #[test]
    fn excerpt_html_keeps_only_readable_text() {
        assert_eq!(
            excerpt_html(
                "<style>p {}</style><h1>Title</h1><p>Fish &amp; <b>ch</b>ips<br>twice</p>\n<script>x()</script>"
            )
            .as_deref(),
            Some("Title Fish & chips twice")
        );
        assert_eq!(excerpt_html(r#"<p><img src="a.png"></p>"#), None);
        assert_eq!(
            excerpt_html(
                "<p>See <a href=\"/x\">this</a>.</p><table><tr><td>a</td><td>b</td></tr></table>"
            )
            .as_deref(),
            Some("See this. a b")
        );
    }

    #[test]
    fn atom_summary_is_read_as_its_declared_type() {
        let summary_of = |attrs: &str| {
            let xml = format!(
                r#"<feed xmlns="http://www.w3.org/2005/Atom">
                <title>Feed</title>
                <link href="https://example.com"/>
                <entry>
                    <id>urn:test:a</id>
                    <link href="https://example.com/a"/>
                    <updated>2026-01-01T00:00:00Z</updated>
                    <summary{attrs}>Use &lt;b&gt;this&lt;/b&gt;</summary>
                </entry>
            </feed>"#
            );
            let mut result = parse_feed(xml.as_bytes(), BASE_URI).unwrap();
            result.articles.remove(0).summary
        };
        assert_eq!(summary_of("").as_deref(), Some("Use <b>this</b>"));
        assert_eq!(
            summary_of(r#" type="text""#).as_deref(),
            Some("Use <b>this</b>")
        );
        assert_eq!(summary_of(r#" type="html""#).as_deref(), Some("Use this"));
    }

    #[test]
    fn summary_falls_back_to_an_excerpt_of_content() {
        let summary_of = |description: &str| {
            let xml = format!(
                r#"<rss version="2.0" xmlns:content="http://purl.org/rss/1.0/modules/content/"><channel>
                <title>Feed</title><link>https://example.com</link>
                <item>
                    <link>https://example.com/a</link>
                    <pubDate>Thu, 01 Jan 2026 00:00:00 GMT</pubDate>
                    {description}
                    <content:encoded><![CDATA[<p>The <b>article</b></p>]]></content:encoded>
                </item>
                </channel></rss>"#
            );
            let mut result = parse_feed(xml.as_bytes(), BASE_URI).unwrap();
            result.articles.remove(0).summary
        };
        assert_eq!(summary_of("").as_deref(), Some("The article"));
        assert_eq!(
            summary_of(r#"<description><![CDATA[<img src="a.png">]]></description>"#).as_deref(),
            Some("The article")
        );
        assert_eq!(
            summary_of("<description>Teaser</description>").as_deref(),
            Some("Teaser")
        );
    }

    #[test]
    fn atom_content_is_excerpted_as_its_declared_type() {
        let summary_of = |content: &str| {
            let xml = format!(
                r#"<feed xmlns="http://www.w3.org/2005/Atom">
                <title>Feed</title>
                <link href="https://example.com"/>
                <entry>
                    <id>urn:test:a</id>
                    <link href="https://example.com/a"/>
                    <updated>2026-01-01T00:00:00Z</updated>
                    {content}
                </entry>
            </feed>"#
            );
            let mut result = parse_feed(xml.as_bytes(), BASE_URI).unwrap();
            result.articles.remove(0).summary
        };
        assert_eq!(
            summary_of(r#"<content type="text">Use &lt;b&gt;</content>"#).as_deref(),
            Some("Use <b>")
        );
        assert_eq!(
            summary_of(r#"<content type="html">Use &lt;b&gt;this&lt;/b&gt;</content>"#).as_deref(),
            Some("Use this")
        );
        assert_eq!(
            summary_of(r#"<content type="image/png">iVBORw0KGgo=</content>"#),
            None
        );
    }

    #[test]
    fn rss1_description_is_read_as_html() {
        let xml = r#"<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"
            xmlns="http://purl.org/rss/1.0/" xmlns:dc="http://purl.org/dc/elements/1.1/">
            <channel><title>Feed</title><link>https://example.com</link></channel>
            <item>
                <title>A</title>
                <link>https://example.com/a</link>
                <dc:date>2026-01-01T00:00:00Z</dc:date>
                <description>&lt;p&gt;Some &lt;b&gt;text&lt;/b&gt;&lt;/p&gt;</description>
            </item>
        </rdf:RDF>"#;
        let result = parse_feed(xml.as_bytes(), BASE_URI).unwrap();
        assert_eq!(result.articles[0].summary.as_deref(), Some("Some text"));
    }

    #[test]
    fn excerpt_text_cuts_by_chars_not_bytes() {
        let exact = "é".repeat(EXCERPT_MAX_CHARS);
        assert_eq!(excerpt_text(&exact).as_deref(), Some(exact.as_str()));

        let cut = excerpt_text(&"é".repeat(EXCERPT_MAX_CHARS + 1)).unwrap();
        assert_eq!(cut, format!("{}…", "é".repeat(EXCERPT_MAX_CHARS - 1)));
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
