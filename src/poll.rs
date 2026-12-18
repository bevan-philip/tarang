use chrono::{Datelike, Timelike};
use reqwest::header::{CACHE_CONTROL, HeaderMap, RETRY_AFTER};

use crate::atproto::{AtprotoError, PublicationUri};
use crate::database::{Feed, PollUpdate};
use crate::feed::{FeedHints, ParsedFeedResult, parse_feed};
use crate::http::{Redirect, Response, Validators, http_error_message};

const MAX_FAILURES: i64 = 10;
const MAX_BACKOFF_SECS: i64 = 7 * 24 * 60 * 60;
const DAY_SECS: i64 = 24 * 60 * 60;
const MAX_JITTER_SECS: i64 = 600;

pub enum Fetch {
    Updated {
        validators: Validators,
        max_age: Option<i64>,
        feed: ParsedFeedResult,
    },
    NotModified {
        max_age: Option<i64>,
    },
    NotAFeed(String),
    HttpError {
        status: u16,
        retry_after: Option<i64>,
        body: String,
    },
    RequestError(String),
}

pub struct Outcome {
    pub fetch: Fetch,
    pub moved_to: Option<String>,
    pub redirected_to: Option<String>,
}

impl From<Fetch> for Outcome {
    fn from(fetch: Fetch) -> Self {
        Outcome {
            fetch,
            moved_to: None,
            redirected_to: None,
        }
    }
}

pub fn interpret(response: &Result<Response, String>, now: i64) -> Outcome {
    let response = match response {
        Ok(response) => response,
        Err(message) => return Fetch::RequestError(message.clone()).into(),
    };
    Outcome {
        fetch: fetch(response, now),
        moved_to: permanent_target(&response.redirects),
        redirected_to: temporary_target(&response.redirects),
    }
}

// AT Protocol servers send no validators or caching hints, and a
// publication's address never redirects.
pub fn interpret_publication(result: Result<ParsedFeedResult, AtprotoError>) -> Outcome {
    match result {
        Ok(feed) => Fetch::Updated {
            validators: Validators::default(),
            max_age: None,
            feed,
        },
        Err(AtprotoError::Http { status, body, .. }) => Fetch::HttpError {
            status,
            retry_after: None,
            body,
        },
        Err(e @ AtprotoError::Request { .. }) => Fetch::RequestError(e.to_string()),
        Err(e @ AtprotoError::Invalid(_)) => Fetch::NotAFeed(e.to_string()),
    }
    .into()
}

// The leading run of 301/308 hops is a permanent move; anything after a
// temporary hop is not.
fn permanent_target(redirects: &[Redirect]) -> Option<String> {
    redirects
        .iter()
        .take_while(|r| is_permanent(r))
        .last()
        .map(|r| r.location.clone())
}

fn temporary_target(redirects: &[Redirect]) -> Option<String> {
    redirects
        .iter()
        .any(|r| !is_permanent(r))
        .then(|| redirects.last().map(|r| r.location.clone()))
        .flatten()
}

fn fetch(response: &Response, now: i64) -> Fetch {
    match response.status {
        200 => match parse_feed(&response.body, response.url.as_str()) {
            Ok(feed) => Fetch::Updated {
                validators: Validators::from_headers(&response.headers),
                max_age: max_age(&response.headers),
                feed,
            },
            Err(e) => Fetch::NotAFeed(e.to_string()),
        },
        304 => Fetch::NotModified {
            max_age: max_age(&response.headers),
        },
        status => Fetch::HttpError {
            status,
            retry_after: response
                .headers
                .get(RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| parse_retry_after(v, now)),
            body: response.error_body(),
        },
    }
}

pub fn max_age(headers: &HeaderMap) -> Option<i64> {
    headers
        .get_all(CACHE_CONTROL)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .find_map(|directive| directive.trim().strip_prefix("max-age=")?.parse().ok())
}

pub fn parse_retry_after(value: &str, now: i64) -> Option<i64> {
    let value = value.trim();
    if let Ok(secs) = value.parse::<i64>() {
        return Some(secs.max(0));
    }
    let date = chrono::DateTime::parse_from_rfc2822(value).ok()?;
    Some((date.timestamp() - now).max(0))
}

fn backoff(refresh_interval: i64, failure_count: i64) -> i64 {
    let factor = 1i64 << failure_count.clamp(0, 20);
    refresh_interval
        .saturating_mul(factor)
        .min(MAX_BACKOFF_SECS)
        .max(refresh_interval)
}

// Storing a fetched feed's articles failed. The fault is Tarang's rather than
// the server's, so the feed backs off but is never disabled for it. The old
// validators are kept: saving the new ones would make the next poll a 304
// and lose these articles.
pub fn storing_failed(feed: &Feed, message: String, now: i64) -> PollUpdate {
    failed(feed, &PollUpdate::default(), message, None, false, now)
}

fn failed(
    feed: &Feed,
    base: &PollUpdate,
    message: String,
    retry_after: Option<i64>,
    may_disable: bool,
    now: i64,
) -> PollUpdate {
    let failure_count = feed.failure_count + 1;
    let retry_after = retry_after.unwrap_or(0).min(MAX_BACKOFF_SECS);
    let delay = backoff(feed.refresh_interval, failure_count).max(retry_after);
    PollUpdate {
        next_poll_at: schedule(feed, &feed.hints(), delay, now),
        failure_count,
        disabled: may_disable && failure_count >= MAX_FAILURES,
        last_error: Some(message),
        ..base.clone()
    }
}

fn is_permanent(redirect: &Redirect) -> bool {
    matches!(redirect.status, 301 | 308)
}

pub fn after_add(feed: &Feed, validators: Validators, hints: FeedHints, now: i64) -> PollUpdate {
    PollUpdate {
        last_refresh: Some(now),
        next_poll_at: schedule(feed, &hints, success_interval(feed, &hints, None), now),
        validators: Some(validators),
        hints: Some(hints),
        ..Default::default()
    }
}

// Server and feed hints are capped at a day so that a bad hint cannot stop
// polls.
fn success_interval(feed: &Feed, hints: &FeedHints, max_age: Option<i64>) -> i64 {
    let hinted = hints
        .ttl_secs
        .unwrap_or(0)
        .max(max_age.unwrap_or(0))
        .min(DAY_SECS);
    feed.refresh_interval.max(hinted)
}

// A stable per-feed offset spreads feeds that share an interval.
pub(crate) fn jitter(pk: i64, interval: i64) -> i64 {
    let spread = (interval / 10).clamp(0, MAX_JITTER_SECS);
    if spread == 0 {
        0
    } else {
        pk.wrapping_mul(2_654_435_761).rem_euclid(spread)
    }
}

fn skips(hints: &FeedHints, ts: i64) -> bool {
    let Some(time) = chrono::DateTime::from_timestamp(ts, 0) else {
        return false;
    };
    hints.skip_hours.contains(&time.hour()) || hints.skip_days.contains(&time.weekday())
}

fn schedule(feed: &Feed, hints: &FeedHints, delay: i64, now: i64) -> i64 {
    let mut at = now + delay + jitter(feed.pk, delay);
    for _ in 0..(7 * 24) {
        if !skips(hints, at) {
            break;
        }
        at = at - at.rem_euclid(3600) + 3600;
    }
    at
}

// `moved_to_taken` is whether another feed already has the URL this feed
// moved to; the feed is then disabled rather than duplicated. A move is only
// followed once the new URL has served the feed.
pub fn next_state(feed: &Feed, outcome: &Outcome, moved_to_taken: bool, now: i64) -> PollUpdate {
    let moved_to = outcome.moved_to.clone().filter(|url| *url != feed.url);
    let base = PollUpdate {
        redirected_to: outcome.redirected_to.clone(),
        ..Default::default()
    };

    let success = |validators: Option<Validators>, hints: Option<FeedHints>, max_age| {
        let known_hints = hints.clone().unwrap_or_else(|| feed.hints());
        let delay = success_interval(feed, &known_hints, max_age);
        let update = PollUpdate {
            last_refresh: Some(now),
            next_poll_at: schedule(feed, &known_hints, delay, now),
            validators,
            hints,
            ..base.clone()
        };
        match moved_to.clone() {
            Some(moved_to) if moved_to_taken => PollUpdate {
                disabled: true,
                last_error: Some(format!(
                    "moved permanently to {moved_to}, which another feed already uses"
                )),
                ..update
            },
            moved_to => PollUpdate { moved_to, ..update },
        }
    };

    let failure = |message: String, retry_after: Option<i64>, may_disable: bool| {
        failed(feed, &base, message, retry_after, may_disable, now)
    };

    match &outcome.fetch {
        Fetch::Updated {
            validators,
            max_age,
            feed: parsed,
        } => success(
            Some(validators.clone()),
            Some(parsed.hints.clone()),
            *max_age,
        ),
        Fetch::NotModified { max_age } => success(None, None, *max_age),
        Fetch::NotAFeed(message) => failure(format!("not a feed: {message}"), None, true),
        Fetch::HttpError {
            status: 410, body, ..
        } => PollUpdate {
            disabled: true,
            ..failure(http_error_message(410, body), None, true)
        },
        Fetch::HttpError {
            status: 429,
            retry_after,
            body,
        } => failure(http_error_message(429, body), *retry_after, false),
        Fetch::HttpError {
            status,
            retry_after,
            body,
        } => failure(http_error_message(*status, body), *retry_after, true),
        Fetch::RequestError(message) => failure(message.clone(), None, true),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeedSource {
    Web { url: String, host: String },
    Publication(PublicationUri),
}

impl FeedSource {
    pub fn parse(url: &str) -> Result<Self, &'static str> {
        if url.starts_with("at://") {
            return PublicationUri::parse(url).map(FeedSource::Publication);
        }
        // The url crate always escapes these, so they only appear in pasted text.
        if url
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || "\"<>".contains(c))
        {
            return Err("it contains a space, quote or other character not expected in a URL");
        }
        let parsed = reqwest::Url::parse(url).map_err(|_| "it is not a valid URL")?;
        match parsed.host_str() {
            Some(host) if matches!(parsed.scheme(), "http" | "https") => Ok(FeedSource::Web {
                url: url.to_string(),
                host: host.to_string(),
            }),
            _ => Err("only http and https URLs with a host are supported"),
        }
    }

    // A stored URL was checked when it was added, or came from a redirect,
    // so it is only sorted by kind; one that won't fetch fails its poll.
    pub fn of_stored(url: &str) -> Self {
        match PublicationUri::parse(url) {
            Ok(uri) => FeedSource::Publication(uri),
            Err(_) => FeedSource::Web {
                url: url.to_string(),
                host: reqwest::Url::parse(url)
                    .ok()
                    .and_then(|url| url.host_str().map(str::to_string))
                    .unwrap_or_default(),
            },
        }
    }

    // A publication's host isn't known until its owner's DID is resolved,
    // so publications are grouped by owner.
    fn host(&self) -> &str {
        match self {
            FeedSource::Web { host, .. } => host,
            FeedSource::Publication(uri) => &uri.did,
        }
    }
}

impl std::fmt::Display for FeedSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FeedSource::Web { url, .. } => f.write_str(url),
            FeedSource::Publication(uri) => uri.fmt(f),
        }
    }
}

// Items are grouped by the host of their source, keeping their order.
pub fn group_by_host<T>(items: Vec<T>, source: impl Fn(&T) -> &FeedSource) -> Vec<Vec<T>> {
    let mut groups: Vec<(String, Vec<T>)> = Vec::new();
    for item in items {
        let host = source(&item).host().to_string();
        match groups.iter_mut().find(|(h, _)| *h == host) {
            Some((_, group)) => group.push(item),
            None => groups.push((host, vec![item])),
        }
    }
    groups.into_iter().map(|(_, group)| group).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_000_000;

    fn feed(failure_count: i64) -> Feed {
        Feed {
            pk: 1,
            name: "Feed".to_string(),
            url: "https://example.com/feed".to_string(),
            display_url: String::new(),
            category: None,
            metadata: "{}".to_string(),
            refresh_interval: 3600,
            last_refresh: None,
            next_poll_at: None,
            greader_hidden: false,
            etag: None,
            last_modified: None,
            failure_count,
            disabled: false,
            last_error: None,
            moved_from: None,
            redirected_to: None,
            ttl_secs: None,
            skip_hours: String::new(),
            skip_days: String::new(),
        }
    }

    fn response(status: u16, headers: &[(&str, &str)], body: &str) -> Result<Response, String> {
        let mut map = HeaderMap::new();
        for (name, value) in headers {
            map.insert(
                reqwest::header::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                value.parse().unwrap(),
            );
        }
        Ok(Response {
            status,
            url: reqwest::Url::parse("https://example.com/feed").unwrap(),
            headers: map,
            body: body.as_bytes().to_vec(),
            redirects: vec![],
        })
    }

    const RSS: &str = r#"<rss version="2.0"><channel><title>T</title><link>https://example.com</link></channel></rss>"#;

    fn http_error(status: u16, retry_after: Option<i64>) -> Outcome {
        Fetch::HttpError {
            status,
            retry_after,
            body: String::new(),
        }
        .into()
    }

    fn redirected(hops: &[(u16, &str)]) -> Outcome {
        let mut response = response(304, &[], "");
        response.as_mut().unwrap().redirects = hops
            .iter()
            .map(|(status, location)| Redirect {
                status: *status,
                location: location.to_string(),
            })
            .collect();
        interpret(&response, NOW)
    }

    #[test]
    fn interpret_200_feed_keeps_both_validators_from_that_response() {
        let outcome = interpret(
            &response(200, &[("etag", "\"v2\""), ("last-modified", "lm2")], RSS),
            NOW,
        );
        let Fetch::Updated { validators, .. } = outcome.fetch else {
            panic!("expected Updated");
        };
        assert_eq!(validators.etag.as_deref(), Some("\"v2\""));
        assert_eq!(validators.last_modified.as_deref(), Some("lm2"));
    }

    #[test]
    fn interpret_200_with_one_validator_clears_the_other() {
        let outcome = interpret(&response(200, &[("etag", "\"v2\"")], RSS), NOW);
        let Fetch::Updated { validators, .. } = outcome.fetch else {
            panic!("expected Updated");
        };
        assert_eq!(
            validators,
            Validators {
                etag: Some("\"v2\"".to_string()),
                last_modified: None
            }
        );
    }

    #[test]
    fn interpret_200_non_feed_is_not_a_feed() {
        let outcome = interpret(&response(200, &[], "<html></html>"), NOW);
        assert!(matches!(outcome.fetch, Fetch::NotAFeed(_)));
    }

    #[test]
    fn interpret_304_is_not_modified() {
        assert!(matches!(
            interpret(&response(304, &[], ""), NOW).fetch,
            Fetch::NotModified { max_age: None }
        ));
    }

    #[test]
    fn interpret_error_keeps_retry_after_and_body() {
        let outcome = interpret(
            &response(429, &[("retry-after", "120")], "  slow down  "),
            NOW,
        );
        let Fetch::HttpError {
            status,
            retry_after,
            body,
        } = outcome.fetch
        else {
            panic!("expected HttpError");
        };
        assert_eq!(status, 429);
        assert_eq!(retry_after, Some(120));
        assert_eq!(body, "slow down");
    }

    #[test]
    fn retry_after_accepts_seconds_and_http_dates() {
        assert_eq!(parse_retry_after("3600", NOW), Some(3600));
        let date = chrono::DateTime::from_timestamp(NOW + 90, 0)
            .unwrap()
            .format("%a, %d %b %Y %H:%M:%S GMT")
            .to_string();
        assert_eq!(parse_retry_after(&date, NOW), Some(90));
        assert_eq!(parse_retry_after("soon", NOW), None);
    }

    #[test]
    fn success_resets_failures_and_stores_validators() {
        let validators = Validators {
            etag: Some("\"v\"".to_string()),
            last_modified: None,
        };
        let outcome = Fetch::Updated {
            validators: validators.clone(),
            max_age: None,
            feed: parse_feed(RSS.as_bytes(), "https://example.com/feed").unwrap(),
        }
        .into();
        let update = next_state(&feed(3), &outcome, false, NOW);
        assert_eq!(
            update,
            PollUpdate {
                last_refresh: Some(NOW),
                next_poll_at: NOW + 3600 + jitter(1, 3600),
                validators: Some(validators),
                hints: Some(FeedHints::default()),
                ..Default::default()
            }
        );
    }

    #[test]
    fn not_modified_keeps_existing_validators() {
        let update = next_state(
            &feed(0),
            &Fetch::NotModified { max_age: None }.into(),
            false,
            NOW,
        );
        assert_eq!(update.validators, None);
        assert_eq!(update.last_refresh, Some(NOW));
        assert_eq!(update.next_poll_at, NOW + 3600 + jitter(1, 3600));
    }

    #[test]
    fn failures_back_off_exponentially_and_never_speed_up() {
        let error = Fetch::RequestError("connection refused".to_string()).into();
        let first = next_state(&feed(0), &error, false, NOW);
        assert_eq!(first.next_poll_at, NOW + 7200 + jitter(1, 7200));
        assert_eq!(first.failure_count, 1);
        assert_eq!(first.last_error.as_deref(), Some("connection refused"));
        assert_eq!(first.last_refresh, None);
        assert_eq!(first.validators, None);

        let third = next_state(&feed(2), &error, false, NOW);
        assert_eq!(third.next_poll_at, NOW + 3600 * 8 + jitter(1, 3600 * 8));

        let capped = next_state(&feed(8), &error, false, NOW);
        assert_eq!(
            capped.next_poll_at,
            NOW + MAX_BACKOFF_SECS + jitter(1, MAX_BACKOFF_SECS)
        );
    }

    #[test]
    fn repeated_failures_disable_the_feed() {
        let error = http_error(404, None);
        assert!(!next_state(&feed(MAX_FAILURES - 2), &error, false, NOW).disabled);
        assert!(next_state(&feed(MAX_FAILURES - 1), &error, false, NOW).disabled);

        let not_a_feed = Fetch::NotAFeed("bad xml".to_string()).into();
        assert!(next_state(&feed(MAX_FAILURES - 1), &not_a_feed, false, NOW).disabled);
    }

    #[test]
    fn storing_failures_back_off_keep_validators_and_never_disable() {
        let first = storing_failed(&feed(0), "disk full".to_string(), NOW);
        assert_eq!(first.next_poll_at, NOW + 7200 + jitter(1, 7200));
        assert_eq!(first.failure_count, 1);
        assert_eq!(first.last_error.as_deref(), Some("disk full"));
        assert_eq!(first.last_refresh, None);
        assert_eq!(first.validators, None);

        let many = storing_failed(&feed(MAX_FAILURES * 2), "disk full".to_string(), NOW);
        assert!(!many.disabled);
    }

    #[test]
    fn gone_disables_immediately() {
        let update = next_state(&feed(0), &http_error(410, None), false, NOW);
        assert!(update.disabled);
        assert_eq!(update.last_error.as_deref(), Some("HTTP 410"));
    }

    #[test]
    fn too_many_requests_honours_retry_after_and_never_disables() {
        let update = next_state(&feed(0), &http_error(429, Some(86400)), false, NOW);
        assert_eq!(update.next_poll_at, NOW + 86400 + jitter(1, 86400));
        assert_eq!(update.validators, None);

        let no_hint = next_state(&feed(0), &http_error(429, None), false, NOW);
        assert_eq!(no_hint.next_poll_at, NOW + 7200 + jitter(1, 7200));

        assert!(!next_state(&feed(50), &http_error(429, None), false, NOW).disabled);
    }

    #[test]
    fn short_retry_after_does_not_speed_up_polling() {
        let update = next_state(&feed(0), &http_error(503, Some(5)), false, NOW);
        assert_eq!(update.next_poll_at, NOW + 7200 + jitter(1, 7200));
    }

    #[test]
    fn permanent_redirect_moves_the_feed() {
        for status in [301, 308] {
            let outcome = redirected(&[(status, "https://a.example/feed")]);
            assert_eq!(outcome.moved_to.as_deref(), Some("https://a.example/feed"));
            assert_eq!(outcome.redirected_to, None);

            let update = next_state(&feed(0), &outcome, false, NOW);
            assert_eq!(update.moved_to.as_deref(), Some("https://a.example/feed"));
            assert_eq!(update.redirected_to, None);
            assert!(!update.disabled);
        }
    }

    #[test]
    fn temporary_redirect_does_not_move_the_feed() {
        for status in [302, 303, 307] {
            let outcome = redirected(&[(status, "https://a.example/feed")]);
            assert_eq!(outcome.moved_to, None);

            let update = next_state(&feed(0), &outcome, false, NOW);
            assert_eq!(update.moved_to, None);
            assert_eq!(
                update.redirected_to.as_deref(),
                Some("https://a.example/feed")
            );
        }
    }

    #[test]
    fn leading_permanent_redirects_move_the_feed() {
        let outcome = redirected(&[
            (301, "https://a.example/feed"),
            (308, "https://b.example/feed"),
            (302, "https://c.example/feed"),
        ]);
        assert_eq!(outcome.moved_to.as_deref(), Some("https://b.example/feed"));
        assert_eq!(
            outcome.redirected_to.as_deref(),
            Some("https://c.example/feed")
        );
    }

    #[test]
    fn temporary_redirect_first_does_not_move_the_feed() {
        let outcome = redirected(&[
            (302, "https://a.example/feed"),
            (301, "https://b.example/feed"),
        ]);
        assert_eq!(outcome.moved_to, None);
        assert_eq!(
            outcome.redirected_to.as_deref(),
            Some("https://b.example/feed")
        );
    }

    #[test]
    fn no_redirect_clears_redirected_to() {
        let update = next_state(
            &feed(0),
            &Fetch::NotModified { max_age: None }.into(),
            false,
            NOW,
        );
        assert_eq!(update.moved_to, None);
        assert_eq!(update.redirected_to, None);
    }

    #[test]
    fn max_age_is_read_from_cache_control() {
        let mut headers = HeaderMap::new();
        headers.insert(CACHE_CONTROL, "public, max-age=7200".parse().unwrap());
        assert_eq!(max_age(&headers), Some(7200));
        assert_eq!(max_age(&HeaderMap::new()), None);
    }

    #[test]
    fn hints_lengthen_the_interval() {
        let f = feed(0);
        let none = FeedHints::default();
        assert_eq!(success_interval(&f, &none, None), 3600);
        assert_eq!(success_interval(&f, &none, Some(7200)), 7200);
        assert_eq!(success_interval(&f, &none, Some(60)), 3600);

        let ttl = FeedHints {
            ttl_secs: Some(3 * 3600),
            ..Default::default()
        };
        assert_eq!(success_interval(&f, &ttl, Some(7200)), 3 * 3600);

        // Huge hints are capped at a day.
        assert_eq!(success_interval(&f, &none, Some(365 * DAY_SECS)), DAY_SECS);
    }

    #[test]
    fn jitter_is_stable_and_bounded() {
        assert_eq!(jitter(7, 3600), jitter(7, 3600));
        for pk in 0..100 {
            assert!((0..360).contains(&jitter(pk, 3600)));
            assert!((0..MAX_JITTER_SECS).contains(&jitter(pk, 30 * DAY_SECS)));
        }
        assert_eq!(jitter(5, 5), 0);
    }

    #[test]
    fn skipped_hours_and_days_push_the_poll_later() {
        // 2026-01-05 is a Monday.
        let monday_9am = chrono::NaiveDate::from_ymd_opt(2026, 1, 5)
            .unwrap()
            .and_hms_opt(9, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp();
        let mut f = feed(0);
        f.pk = 0;
        let hints = FeedHints {
            ttl_secs: None,
            skip_hours: vec![10, 11],
            skip_days: vec![],
        };
        assert_eq!(
            schedule(&f, &hints, 3600, monday_9am),
            monday_9am + 3 * 3600
        );

        let hints = FeedHints {
            ttl_secs: None,
            skip_hours: vec![],
            skip_days: vec![chrono::Weekday::Mon],
        };
        let tuesday_midnight = monday_9am + 15 * 3600;
        assert_eq!(schedule(&f, &hints, 3600, monday_9am), tuesday_midnight);
    }

    #[test]
    fn every_hour_skipped_still_schedules_a_poll() {
        let hints = FeedHints {
            ttl_secs: None,
            skip_hours: (0..24).collect(),
            skip_days: vec![],
        };
        let at = schedule(&feed(0), &hints, 3600, NOW);
        assert!(at > NOW);
    }

    #[test]
    fn feeds_are_grouped_by_host() {
        let with_url = |pk, url: &str| (pk, FeedSource::of_stored(url));
        let feeds = vec![
            with_url(1, "https://a.example/feed"),
            with_url(2, "https://b.example/feed"),
            with_url(3, "https://a.example/other"),
            with_url(4, "https://c.example/feed"),
            with_url(5, "at://did:plc:one/site.standard.publication/a"),
            with_url(6, "at://did:plc:two/site.standard.publication/a"),
            with_url(7, "at://did:plc:one/site.standard.publication/b"),
        ];
        let groups: Vec<Vec<i64>> = group_by_host(feeds, |(_, source)| source)
            .into_iter()
            .map(|g| g.into_iter().map(|(pk, _)| pk).collect())
            .collect();
        assert_eq!(
            groups,
            vec![vec![1, 3], vec![2], vec![4], vec![5, 7], vec![6]]
        );
    }

    #[test]
    fn plain_http_urls_are_web_sources() {
        for url in [
            "https://example.org/feed?atom",
            "http://example.org:8080/a/b.xml",
            "https://example.org/feed?tags=a|b&q='x'^2",
        ] {
            let source = FeedSource::parse(url).unwrap();
            assert!(matches!(source, FeedSource::Web { .. }), "{url:?}");
            assert_eq!(source.to_string(), url);
        }
    }

    #[test]
    fn pasted_junk_is_not_a_source() {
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
            assert!(FeedSource::parse(url).is_err(), "{url:?}");
        }
    }

    #[test]
    fn only_publication_at_uris_are_sources() {
        let uri = "at://did:plc:abc123/site.standard.publication/3lwafzkjqm25s";
        let source = FeedSource::parse(uri).unwrap();
        assert!(matches!(source, FeedSource::Publication(_)));
        assert_eq!(source.to_string(), uri);
        for url in [
            "at://alice.example.com/site.standard.publication/3lwafzkjqm25s",
            "at://did:plc:abc123/site.standard.document/3lwafzkjqm25s",
            "at://did:plc:abc123",
        ] {
            assert!(FeedSource::parse(url).is_err(), "{url:?}");
        }
    }

    #[test]
    fn redirect_to_its_own_url_is_not_a_move() {
        let outcome = redirected(&[(301, "https://example.com/feed")]);
        let update = next_state(&feed(0), &outcome, true, NOW);
        assert_eq!(update.moved_to, None);
        assert!(!update.disabled);
    }

    #[test]
    fn failed_fetch_after_a_permanent_redirect_does_not_move() {
        let mut failed = http_error(404, None);
        failed.moved_to = Some("https://a.example/feed".to_string());
        let update = next_state(&feed(0), &failed, false, NOW);
        assert_eq!(update.moved_to, None);
        assert_eq!(update.last_error.as_deref(), Some("HTTP 404"));

        let update = next_state(&feed(0), &failed, true, NOW);
        assert_eq!(update.moved_to, None);
        assert!(!update.disabled);
    }

    #[test]
    fn huge_retry_after_is_capped() {
        let update = next_state(&feed(0), &http_error(429, Some(i64::MAX)), false, NOW);
        assert_eq!(
            update.next_poll_at,
            NOW + MAX_BACKOFF_SECS + jitter(1, MAX_BACKOFF_SECS)
        );
    }

    #[test]
    fn moving_onto_another_feeds_url_disables_this_feed() {
        let outcome = redirected(&[(301, "https://a.example/feed")]);
        let update = next_state(&feed(0), &outcome, true, NOW);
        assert!(update.disabled);
        assert_eq!(update.moved_to, None);
        assert_eq!(
            update.last_error.as_deref(),
            Some("moved permanently to https://a.example/feed, which another feed already uses")
        );
    }
}
