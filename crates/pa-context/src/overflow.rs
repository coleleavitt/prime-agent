//! A provider's "the prompt is too long" refusal, with the limit and the
//! refused input size when its text gives them.
//!
//! Whether an error is an overflow is pa-ai's decision
//! (`utils::overflow::error_message_has_overflow`, the providers' phrasings
//! less rate-limit lookalikes). The numbers follow magic-context
//! `features/magic-context/overflow-detection.ts`: its limit and input
//! patterns and plausibility bounds. Anthropic's `prompt is too long:
//! 423441 tokens > 200000 maximum` gives both; the limit is the accepted
//! input ceiling.

use std::sync::OnceLock;

use regex::Regex;

/// A recognized overflow refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Overflow {
    /// The context limit the provider reported, when it gave one.
    pub(crate) limit: Option<usize>,
    /// The size of the refused input, when it gave one.
    pub(crate) input: Option<usize>,
}

/// Patterns whose first group is the limit, most specific first.
const LIMIT: &[&str] = &[
    r"maximum prompt length is (\d+)",
    r"maximum context length is (\d+) tokens?",
    r"maximum model length is (\d+)",
    r"context length is only (\d+) tokens?",
    r"exceeds the limit of (\d+)",
    r"too large for model with (\d+) maximum context length",
    r"context size[^0-9]{0,40}(\d{4,})\s*tokens?",
    r"exceeds? the context length of (\d+)",
    r"model's context length \((\d+) tokens?\)",
    r">\s*(\d+)\s*(?:tokens?\s*)?(?:maximum|max|limit)\b",
    r"maximum number of tokens allowed\s*\(?\s*(\d+)",
];

/// Patterns whose first group is the refused input size.
const INPUT: &[&str] = &[
    r"prompt is too long:\s*(\d+)",
    r"input token count\s*\(?\s*(\d+)",
    r"input length\s*(\d+)",
    r"prompt was\s*(\d+)",
    r"messages resulted in\s*(\d+)\s*tokens?",
    r"the input \((\d+) tokens?\) is longer than",
    r"\(\s*(\d+)\s+in the messages,\s*\d+\s+in the completion\s*\)",
];

/// A number smaller than this is an error code, not a limit; larger, a
/// token count mistaken for one (magic-context's plausibility bounds).
const PLAUSIBLE: std::ops::RangeInclusive<usize> = 1_024..=10_000_000;

fn compiled(
    patterns: &'static [&'static str],
    cell: &'static OnceLock<Vec<Regex>>,
) -> &'static [Regex] {
    cell.get_or_init(|| {
        patterns
            .iter()
            .map(|pattern| {
                Regex::new(&format!("(?i){pattern}")).expect("the overflow patterns are valid")
            })
            .collect()
    })
}

fn first_number(patterns: &[Regex], text: &str, plausible: bool) -> Option<usize> {
    patterns.iter().find_map(|pattern| {
        let value: usize = pattern.captures(text)?.get(1)?.as_str().parse().ok()?;
        (value > 0 && (!plausible || PLAUSIBLE.contains(&value))).then_some(value)
    })
}

/// `error` as an overflow refusal, or `None` for any other error.
pub(crate) fn detect(error: &str) -> Option<Overflow> {
    static LIMITS: OnceLock<Vec<Regex>> = OnceLock::new();
    static INPUTS: OnceLock<Vec<Regex>> = OnceLock::new();
    pa_ai::utils::overflow::error_message_has_overflow(error).then(|| Overflow {
        limit: first_number(compiled(LIMIT, &LIMITS), error, true),
        input: first_number(compiled(INPUT, &INPUTS), error, false),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anthropic_gives_the_limit_and_the_refused_input() {
        let error = "Provider rejected the request (invalid_request_error, 400): prompt is too long: 423441 tokens > 200000 maximum [request_id: req_011ChFMnJFmvLpLmBd25GBcR]";
        assert_eq!(
            detect(error),
            Some(Overflow {
                limit: Some(200_000),
                input: Some(423_441),
            })
        );
    }

    #[test]
    fn other_providers_are_recognized_with_what_they_report() {
        assert_eq!(
            detect(
                "This model's maximum context length is 128000 tokens. However, your messages resulted in 130512 tokens."
            ),
            Some(Overflow {
                limit: Some(128_000),
                input: Some(130_512),
            })
        );
        assert_eq!(
            detect(
                "input token count (1100000) exceeds the maximum number of tokens allowed (1048576)"
            ),
            Some(Overflow {
                limit: Some(1_048_576),
                input: Some(1_100_000),
            })
        );
    }

    #[test]
    fn other_errors_and_implausible_numbers_are_not_limits() {
        assert_eq!(detect("Model refused to respond (refusal)"), None);
        assert_eq!(detect("rate limit: too many tokens per minute"), None);
        assert_eq!(
            detect("prompt is too long: 900 tokens > 12 maximum"),
            Some(Overflow {
                limit: None,
                input: Some(900),
            })
        );
    }
}
