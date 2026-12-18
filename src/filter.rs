use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize, JsonSchema, sqlx::Type,
)]
#[serde(rename_all = "lowercase")]
#[sqlx(rename_all = "lowercase")]
pub enum FilterField {
    Title,
    Content,
    #[default]
    Both,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema, sqlx::Type)]
#[serde(rename_all = "lowercase")]
#[sqlx(rename_all = "lowercase")]
pub enum MatchType {
    Contains,
    Regex,
}

#[derive(Debug, Clone)]
enum Matcher {
    Contains(String),
    Regex(regex::Regex),
}

impl Matcher {
    fn matches(&self, text: &str) -> bool {
        match self {
            Matcher::Contains(needle) => text.to_lowercase().contains(needle.as_str()),
            Matcher::Regex(re) => re.is_match(text),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Rule {
    field: FilterField,
    match_type: MatchType,
    pattern: String,
    matcher: Matcher,
}

impl Rule {
    pub fn new(
        field: FilterField,
        match_type: MatchType,
        pattern: String,
    ) -> Result<Self, regex::Error> {
        let matcher = match match_type {
            MatchType::Contains => Matcher::Contains(pattern.to_lowercase()),
            MatchType::Regex => Matcher::Regex(regex::Regex::new(&pattern)?),
        };
        Ok(Rule {
            field,
            match_type,
            pattern,
            matcher,
        })
    }

    pub fn field(&self) -> FilterField {
        self.field
    }

    pub fn match_type(&self) -> MatchType {
        self.match_type
    }

    pub fn pattern(&self) -> &str {
        &self.pattern
    }

    pub fn matches(&self, title: &str, content: &str) -> bool {
        match self.field {
            FilterField::Title => self.matcher.matches(title),
            FilterField::Content => self.matcher.matches(content),
            FilterField::Both => self.matcher.matches(title) || self.matcher.matches(content),
        }
    }
}

#[derive(Debug, Default)]
pub struct RulePatch {
    pub field: Option<FilterField>,
    pub match_type: Option<MatchType>,
    pub pattern: Option<String>,
}

impl RulePatch {
    pub fn is_empty(&self) -> bool {
        self.field.is_none() && self.match_type.is_none() && self.pattern.is_none()
    }

    pub fn apply(
        self,
        field: FilterField,
        match_type: MatchType,
        pattern: String,
    ) -> Result<Rule, regex::Error> {
        Rule::new(
            self.field.unwrap_or(field),
            self.match_type.unwrap_or(match_type),
            self.pattern.unwrap_or(pattern),
        )
    }
}

#[derive(Debug)]
pub struct CompiledFilter {
    pub pk: i64,
    pub rule: Rule,
    pub feeds: Option<HashSet<i64>>,
}

impl CompiledFilter {
    pub fn applies_to(&self, feed_pk: i64) -> bool {
        self.feeds.as_ref().is_none_or(|f| f.contains(&feed_pk))
    }

    pub fn hides(&self, feed_pk: i64, title: &str, content: &str) -> bool {
        self.applies_to(feed_pk) && self.rule.matches(title, content)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(field: FilterField, match_type: MatchType, pattern: &str) -> Rule {
        Rule::new(field, match_type, pattern.to_string()).unwrap()
    }

    fn global(rule: Rule) -> CompiledFilter {
        CompiledFilter {
            pk: 1,
            rule,
            feeds: None,
        }
    }

    #[test]
    fn contains_is_case_insensitive() {
        let r = rule(FilterField::Both, MatchType::Contains, "CRYPTO");
        assert!(r.matches("Crypto news today", ""));
        assert!(r.matches("", "the crypto market"));
        assert!(!r.matches("unrelated title", "unrelated body"));
    }

    #[test]
    fn title_field_ignores_content() {
        let r = rule(FilterField::Title, MatchType::Contains, "spam");
        assert!(r.matches("spam alert", "harmless body"));
        assert!(!r.matches("harmless title", "spam in the body"));
    }

    #[test]
    fn content_field_ignores_title() {
        let r = rule(FilterField::Content, MatchType::Contains, "spam");
        assert!(!r.matches("spam alert", "harmless body"));
        assert!(r.matches("harmless title", "spam in the body"));
    }

    #[test]
    fn both_fields_checked_independently_not_concatenated() {
        // If title+content were concatenated into one string, "pre" + "fix"
        // would match "^prefix$" even though neither field alone does.
        let r = rule(FilterField::Both, MatchType::Regex, "^prefix$");
        assert!(!r.matches("pre", "fix"));

        let r2 = rule(FilterField::Both, MatchType::Regex, "^full match$");
        assert!(r2.matches("full match", "unrelated"));
        assert!(r2.matches("unrelated", "full match"));
    }

    #[test]
    fn regex_matches_title_or_content_by_field() {
        let title = rule(FilterField::Title, MatchType::Regex, r"^\d+$");
        assert!(title.matches("12345", "irrelevant"));
        assert!(!title.matches("not digits", "12345"));

        let content = rule(FilterField::Content, MatchType::Regex, r"^\d+$");
        assert!(!content.matches("12345", "irrelevant"));
        assert!(content.matches("irrelevant", "12345"));
    }

    #[test]
    fn rule_accepts_valid_regex() {
        assert!(Rule::new(FilterField::Both, MatchType::Regex, r"^foo\d+$".to_string()).is_ok());
    }

    #[test]
    fn rule_rejects_invalid_regex() {
        assert!(Rule::new(FilterField::Both, MatchType::Regex, "(unclosed".to_string()).is_err());
    }

    #[test]
    fn rule_accepts_any_contains_pattern() {
        assert!(
            Rule::new(
                FilterField::Both,
                MatchType::Contains,
                "(unclosed".to_string()
            )
            .is_ok()
        );
    }

    #[test]
    fn global_filter_applies_to_any_feed() {
        let f = global(rule(FilterField::Both, MatchType::Contains, "spam"));
        assert!(f.applies_to(1));
        assert!(f.applies_to(42));
    }

    #[test]
    fn scoped_filter_applies_only_to_listed_feeds() {
        let mut f = global(rule(FilterField::Both, MatchType::Contains, "spam"));
        f.feeds = Some(HashSet::from([1, 2]));
        assert!(f.applies_to(1));
        assert!(f.applies_to(2));
        assert!(!f.applies_to(3));
    }

    #[test]
    fn scoped_filter_hides_matches_only_on_listed_feeds() {
        let mut f = global(rule(FilterField::Both, MatchType::Contains, "spam"));
        f.feeds = Some(HashSet::from([1]));
        assert!(f.hides(1, "spam", ""));
        assert!(!f.hides(2, "spam", ""));
        assert!(!f.hides(1, "ham", ""));
    }

    #[test]
    fn patch_keeps_what_it_leaves_out() {
        let patch = RulePatch {
            pattern: Some("(unclosed".to_string()),
            ..Default::default()
        };
        let r = patch
            .apply(FilterField::Title, MatchType::Contains, "old".to_string())
            .unwrap();
        assert_eq!(r.field(), FilterField::Title);
        assert_eq!(r.match_type(), MatchType::Contains);
        assert_eq!(r.pattern(), "(unclosed");
    }

    #[test]
    fn patch_checks_the_merged_rule() {
        // The stored pattern isn't a valid regex, so switching to regex fails.
        let patch = RulePatch {
            match_type: Some(MatchType::Regex),
            ..Default::default()
        };
        let result = patch.apply(
            FilterField::Both,
            MatchType::Contains,
            "(unclosed".to_string(),
        );
        assert!(result.is_err());
    }
}
