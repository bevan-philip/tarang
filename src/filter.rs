use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum FilterField {
    Title,
    Content,
    #[default]
    Both,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum MatchType {
    Contains,
    Regex,
}

impl FilterField {
    fn from_str(s: &str) -> Self {
        match s {
            "title" => FilterField::Title,
            "content" => FilterField::Content,
            _ => FilterField::Both,
        }
    }
}

impl MatchType {
    /// Mirrors `compile_filter`'s leniency: an unrecognized match_type
    /// string falls back to `Contains` (so it's always safe to validate),
    /// and is rejected by the `filter` table's CHECK constraint at insert
    /// time.
    pub fn parse(s: &str) -> Self {
        match s {
            "regex" => MatchType::Regex,
            _ => MatchType::Contains,
        }
    }
}

#[derive(Debug)]
pub enum CompiledMatcher {
    Contains(String),
    Regex(regex::Regex),
}

#[derive(Debug)]
pub struct CompiledFilter {
    pub pk: i64,
    pub field: FilterField,
    pub matcher: CompiledMatcher,
    pub feeds: Option<HashSet<i64>>,
}

impl CompiledFilter {
    pub fn applies_to(&self, feed_pk: i64) -> bool {
        self.feeds.as_ref().is_none_or(|f| f.contains(&feed_pk))
    }
}

pub fn validate_pattern(match_type: MatchType, pattern: &str) -> Result<(), regex::Error> {
    if match_type == MatchType::Regex {
        regex::Regex::new(pattern)?;
    }
    Ok(())
}

pub struct EffectiveRule {
    pub match_type: MatchType,
    pub pattern: String,
}

/// Merges optional PATCH fields for match_type/pattern onto an existing
/// filter row and validates the resulting effective rule. Returns `Ok(None)`
/// when neither field is being changed. Fixes a real gap: previously,
/// patching match_type alone (without pattern) skipped validation entirely,
/// even though update_filter would recompile the *existing* pattern under
/// the *new* match_type - meaning a PATCH that only flips match_type to
/// "regex" against an existing non-regex pattern could panic in production
/// via compile_filter's `.expect()`. This function guarantees that case is
/// validated before any write, surfacing an ordinary 400 instead.
pub fn validate_effective_rule(
    existing: Option<EffectiveRule>,
    match_type: Option<&str>,
    pattern: Option<&str>,
) -> Result<Option<EffectiveRule>, regex::Error> {
    if match_type.is_none() && pattern.is_none() {
        return Ok(None);
    }

    let effective_match_type = match match_type {
        Some(mt) => MatchType::parse(mt),
        None => {
            existing
                .as_ref()
                .expect("existing filter required when only pattern changes")
                .match_type
        }
    };
    let effective_pattern = match pattern {
        Some(p) => p.to_string(),
        None => {
            existing
                .expect("existing filter required when only match_type changes")
                .pattern
        }
    };

    validate_pattern(effective_match_type, &effective_pattern)?;

    Ok(Some(EffectiveRule {
        match_type: effective_match_type,
        pattern: effective_pattern,
    }))
}

pub fn compile_filter(
    pk: i64,
    field: &str,
    match_type: &str,
    pattern: &str,
    feeds: Option<HashSet<i64>>,
) -> Result<CompiledFilter, regex::Error> {
    let field = FilterField::from_str(field);
    let match_type = MatchType::parse(match_type);

    let matcher = match match_type {
        MatchType::Contains => CompiledMatcher::Contains(pattern.to_lowercase()),
        MatchType::Regex => CompiledMatcher::Regex(regex::Regex::new(pattern)?),
    };

    Ok(CompiledFilter {
        pk,
        field,
        matcher,
        feeds,
    })
}

fn matches_text(matcher: &CompiledMatcher, text: &str) -> bool {
    match matcher {
        CompiledMatcher::Contains(needle) => text.to_lowercase().contains(needle.as_str()),
        CompiledMatcher::Regex(re) => re.is_match(text),
    }
}

pub fn matches(filter: &CompiledFilter, title: &str, content: &str) -> bool {
    match filter.field {
        FilterField::Title => matches_text(&filter.matcher, title),
        FilterField::Content => matches_text(&filter.matcher, content),
        FilterField::Both => {
            matches_text(&filter.matcher, title) || matches_text(&filter.matcher, content)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contains_filter(field: FilterField, pattern: &str) -> CompiledFilter {
        CompiledFilter {
            pk: 1,
            field,
            matcher: CompiledMatcher::Contains(pattern.to_lowercase()),
            feeds: None,
        }
    }

    fn regex_filter(field: FilterField, pattern: &str) -> CompiledFilter {
        CompiledFilter {
            pk: 1,
            field,
            matcher: CompiledMatcher::Regex(regex::Regex::new(pattern).unwrap()),
            feeds: None,
        }
    }

    #[test]
    fn contains_is_case_insensitive() {
        let f = contains_filter(FilterField::Both, "CRYPTO");
        assert!(matches(&f, "Crypto news today", ""));
        assert!(matches(&f, "", "the crypto market"));
        assert!(!matches(&f, "unrelated title", "unrelated body"));
    }

    #[test]
    fn title_field_ignores_content() {
        let f = contains_filter(FilterField::Title, "spam");
        assert!(matches(&f, "spam alert", "harmless body"));
        assert!(!matches(&f, "harmless title", "spam in the body"));
    }

    #[test]
    fn content_field_ignores_title() {
        let f = contains_filter(FilterField::Content, "spam");
        assert!(!matches(&f, "spam alert", "harmless body"));
        assert!(matches(&f, "harmless title", "spam in the body"));
    }

    #[test]
    fn both_fields_checked_independently_not_concatenated() {
        // If title+content were concatenated into one string, "pre" + "fix"
        // would match "^prefix$" even though neither field alone does.
        let f = regex_filter(FilterField::Both, "^prefix$");
        assert!(!matches(&f, "pre", "fix"));

        let f2 = regex_filter(FilterField::Both, "^full match$");
        assert!(matches(&f2, "full match", "unrelated"));
        assert!(matches(&f2, "unrelated", "full match"));
    }

    #[test]
    fn validate_pattern_accepts_valid_regex() {
        assert!(validate_pattern(MatchType::Regex, r"^foo\d+$").is_ok());
    }

    #[test]
    fn validate_pattern_rejects_invalid_regex() {
        assert!(validate_pattern(MatchType::Regex, "(unclosed").is_err());
    }

    #[test]
    fn validate_pattern_always_accepts_contains() {
        assert!(validate_pattern(MatchType::Contains, "(unclosed").is_ok());
    }

    #[test]
    fn compile_filter_accepts_valid_regex() {
        assert!(compile_filter(1, "both", "regex", r"^foo\d+$", None).is_ok());
    }

    #[test]
    fn compile_filter_rejects_invalid_regex() {
        assert!(compile_filter(1, "both", "regex", "(unclosed", None).is_err());
    }

    #[test]
    fn global_filter_applies_to_any_feed() {
        let f = contains_filter(FilterField::Both, "spam");
        assert!(f.applies_to(1));
        assert!(f.applies_to(42));
    }

    #[test]
    fn scoped_filter_applies_only_to_listed_feeds() {
        let mut f = contains_filter(FilterField::Both, "spam");
        f.feeds = Some(HashSet::from([1, 2]));
        assert!(f.applies_to(1));
        assert!(f.applies_to(2));
        assert!(!f.applies_to(3));
    }

    #[test]
    fn match_type_parse_recognizes_known_values_and_falls_back_to_contains() {
        assert_eq!(MatchType::parse("regex"), MatchType::Regex);
        assert_eq!(MatchType::parse("contains"), MatchType::Contains);
        assert_eq!(MatchType::parse("nonsense"), MatchType::Contains);
    }

    fn rule(match_type: &str, pattern: &str) -> EffectiveRule {
        EffectiveRule {
            match_type: MatchType::parse(match_type),
            pattern: pattern.to_string(),
        }
    }

    #[test]
    fn validate_effective_rule_for_create_valid() {
        let result = validate_effective_rule(None, Some("regex"), Some(r"^foo\d+$")).unwrap();
        let rule = result.unwrap();
        assert_eq!(rule.match_type, MatchType::Regex);
        assert_eq!(rule.pattern, r"^foo\d+$");
    }

    #[test]
    fn validate_effective_rule_for_create_invalid() {
        let result = validate_effective_rule(None, Some("regex"), Some("(unclosed"));
        assert!(result.is_err());
    }

    #[test]
    fn validate_effective_rule_patch_neither_is_noop() {
        let result = validate_effective_rule(None, None, None).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn validate_effective_rule_patch_pattern_only_uses_existing_match_type() {
        let existing = rule("contains", "old-pattern");
        let result = validate_effective_rule(Some(existing), None, Some("(unclosed")).unwrap();
        // Existing match_type is "contains", so an unbalanced paren is fine.
        let rule = result.unwrap();
        assert_eq!(rule.match_type, MatchType::Contains);
        assert_eq!(rule.pattern, "(unclosed");
    }

    #[test]
    fn validate_effective_rule_patch_match_type_only_revalidates_existing_pattern() {
        // Regression case: an existing "contains" filter has a pattern that
        // is not valid regex. Patching match_type alone to "regex" must
        // revalidate that existing pattern and fail cleanly.
        let existing = rule("contains", "(unclosed");
        let result = validate_effective_rule(Some(existing), Some("regex"), None);
        assert!(result.is_err());
    }

    #[test]
    fn validate_effective_rule_patch_both() {
        let existing = rule("contains", "old-pattern");
        let result =
            validate_effective_rule(Some(existing), Some("regex"), Some(r"^new\d+$")).unwrap();
        let rule = result.unwrap();
        assert_eq!(rule.match_type, MatchType::Regex);
        assert_eq!(rule.pattern, r"^new\d+$");
    }

    #[test]
    fn compile_filter_field_title_row() {
        let compiled = compile_filter(1, "title", "contains", "spam", None).unwrap();
        assert_eq!(compiled.field, FilterField::Title);
        assert!(matches(&compiled, "spam alert", "harmless"));
        assert!(!matches(&compiled, "harmless", "spam in body"));
    }

    #[test]
    fn compile_filter_field_content_row() {
        let compiled = compile_filter(1, "content", "contains", "spam", None).unwrap();
        assert_eq!(compiled.field, FilterField::Content);
        assert!(!matches(&compiled, "spam alert", "harmless"));
        assert!(matches(&compiled, "harmless", "spam in body"));
    }

    #[test]
    fn compile_filter_unrecognized_field_defaults_to_both() {
        let compiled = compile_filter(1, "bogus", "contains", "spam", None).unwrap();
        assert_eq!(compiled.field, FilterField::Both);
        assert!(matches(&compiled, "spam alert", "harmless"));
        assert!(matches(&compiled, "harmless", "spam in body"));
    }

    #[test]
    fn compile_filter_contains_match_type_is_case_insensitive() {
        let compiled = compile_filter(1, "both", "contains", "SPAM", None).unwrap();
        assert!(matches!(compiled.matcher, CompiledMatcher::Contains(_)));
        assert!(matches(&compiled, "a spam alert", ""));
    }

    #[test]
    fn matches_text_regex_arm_for_title_field() {
        let compiled = compile_filter(1, "title", "regex", r"^\d+$", None).unwrap();
        assert!(matches(&compiled, "12345", "irrelevant"));
        assert!(!matches(&compiled, "not digits", "12345"));
    }

    #[test]
    fn matches_text_regex_arm_for_content_field() {
        let compiled = compile_filter(1, "content", "regex", r"^\d+$", None).unwrap();
        assert!(!matches(&compiled, "12345", "irrelevant"));
        assert!(matches(&compiled, "irrelevant", "12345"));
    }
}
