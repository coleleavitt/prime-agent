//! The agents-view session search: a picker over the display NAME (primary), the durable session
//! ID, and the CWD — the name target is the SESSION column's own title. Below those rank the git
//! branch, the whole first message, and the saved transcript corpus (Claude Code's resume search
//! covers the branch; its transcript search is built but off): a token found only in the
//! conversation still finds the session, after every name, id and path match. The transcript is
//! matched as a contiguous substring (no fuzzy pass over 64 KiB) and stays out of `re:` mode,
//! whose backtracking would run over every corpus on every keystroke.

use crate::fuzzy::fuzzy_match;

/// The strict fuzzy ceiling above which a token counts as unmatched.
const STRICT_FUZZY_MAX_TOKEN_SCORE: f64 = 25.0;

/// One record's match targets, in rank order (lower tier ranks first).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionSearchText<'a> {
    /// The SESSION column's title: the `session_title` ladder over the merged summary, clipped to
    /// the column's width cap.
    pub name: String,
    /// The durable session id (daemon `sessionId`, saved `id`).
    pub id: String,
    pub cwd: String,
    /// The remote row's tailnet host and display model (TS #2516): the
    /// picker matches remote agents by `MagicDNS` hostname and remote
    /// model id.
    pub host: String,
    /// The git branch the session last worked on.
    pub branch: String,
    /// The linked pull request (`pr #<n> <repo>`, Claude Code's search target), or empty.
    pub pr: String,
    /// The session's first user message, whole (the name target clips it to the column).
    pub first_message: String,
    /// The saved transcript corpus, already normalized ([`normalize_search_text`]).
    pub transcript: &'a str,
}

impl SessionSearchText<'_> {
    /// The regex-mode corpus: every field but the transcript, joined.
    fn corpus(&self) -> String {
        [
            self.name.as_str(),
            self.id.as_str(),
            self.cwd.as_str(),
            self.host.as_str(),
            self.branch.as_str(),
            self.pr.as_str(),
            self.first_message.as_str(),
        ]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
    }
}

/// One parsed search query: `re:` enters regex mode; otherwise whitespace tokens with
/// `"quoted phrase"` support.
pub struct ParsedSearchQuery {
    regex: Option<fancy_regex::Regex>,
    tokens: Vec<SearchToken>,
    /// A query that cannot match anything (an invalid `re:` pattern).
    matches_never: bool,
}

enum SearchToken {
    Fuzzy(String),
    Phrase(String),
}

/// The `re:` backtrack budget: `fancy-regex` backtracks (no worst-case bound), and the search
/// runs synchronously on the TUI thread for every record on every keystroke — one `find` is
/// bounded to this many backtracking attempts.
const REGEX_BACKTRACK_LIMIT: usize = 10_000;

/// Parse a query; invalid `re:` patterns parse to no matches.
#[must_use]
pub fn parse_search_query(query: &str) -> ParsedSearchQuery {
    let trimmed = query.trim();
    if let Some(pattern) = trimmed.strip_prefix("re:") {
        let pattern = pattern.trim();
        if pattern.is_empty() {
            return ParsedSearchQuery {
                regex: None,
                tokens: Vec::new(),
                matches_never: true,
            };
        }
        let built = fancy_regex::RegexBuilder::new(&format!("(?i){pattern}"))
            .backtrack_limit(REGEX_BACKTRACK_LIMIT)
            .build();
        let matches_never = match built {
            Ok(regex) => {
                return ParsedSearchQuery {
                    regex: Some(regex),
                    tokens: Vec::new(),
                    matches_never: false,
                };
            }
            Err(_) => true,
        };
        return ParsedSearchQuery {
            regex: None,
            tokens: Vec::new(),
            matches_never,
        };
    }
    ParsedSearchQuery {
        regex: None,
        tokens: tokenize(trimmed),
        matches_never: false,
    }
}

fn tokenize(trimmed: &str) -> Vec<SearchToken> {
    let mut tokens = Vec::new();
    let mut buffer = String::new();
    let mut in_quote = false;
    for ch in trimmed.chars() {
        if ch == '"' {
            if in_quote {
                push_token(&mut tokens, &mut buffer, SearchToken::Phrase);
            } else {
                push_token(&mut tokens, &mut buffer, SearchToken::Fuzzy);
            }
            in_quote = !in_quote;
            continue;
        }
        if !in_quote && ch.is_whitespace() {
            push_token(&mut tokens, &mut buffer, SearchToken::Fuzzy);
            continue;
        }
        buffer.push(ch);
    }
    if in_quote {
        // Unbalanced quotes fall back to plain whitespace tokenization.
        return trimmed
            .split_whitespace()
            .map(|token| SearchToken::Fuzzy(token.to_string()))
            .collect();
    }
    // Whatever is left in the buffer belongs to the last quote state.
    let kind = if in_quote {
        SearchToken::Phrase
    } else {
        SearchToken::Fuzzy
    };
    push_token(&mut tokens, &mut buffer, kind);
    tokens
}

fn push_token(tokens: &mut Vec<SearchToken>, buffer: &mut String, kind: fn(String) -> SearchToken) {
    let value = buffer.trim().to_string();
    buffer.clear();
    if !value.is_empty() {
        tokens.push(kind(value));
    }
}

/// One token's match: the tier it reached (lower ranks first) and its within-tier quality (lower
/// ranks better); quality aggregates stay inside one tier stride.
struct TokenMatch {
    tier: f64,
    quality: f64,
}

/// Score one record's targets against the query: `Some(score)` when the query matches (lower is
/// better). Every token must match at least one target; the record's rank follows its WORST token.
#[must_use]
pub fn score_search(targets: &SessionSearchText<'_>, query: &ParsedSearchQuery) -> Option<f64> {
    if query.matches_never {
        return None;
    }
    if let Some(regex) = &query.regex {
        let corpus = targets.corpus();
        if corpus.is_empty() {
            return None;
        }
        // A find that blows its backtrack budget fails here: the record just does not match.
        return regex
            .find(&corpus)
            .ok()
            .flatten()
            .map(|found| found.start() as f64 * 0.1);
    }
    if query.tokens.is_empty() {
        return Some(0.0);
    }
    let mut worst_tier = 0.0f64;
    let mut quality_total = 0.0f64;
    for token in &query.tokens {
        let matched = match token {
            SearchToken::Phrase(value) => contiguous_token_score(value, targets)?,
            SearchToken::Fuzzy(value) => token_score(value, targets)?,
        };
        worst_tier = worst_tier.max(matched.tier);
        quality_total += matched.quality;
    }
    let quality = quality_total.clamp(0.0, TIER_STRIDE - 1.0);
    Some(worst_tier * TIER_STRIDE + quality)
}

/// The tier stride: the worst token's tier decides a record's rank before any quality does, and
/// `score_search` clamps the summed quality inside one stride so it can never cross a tier
/// boundary.
const TIER_STRIDE: f64 = 100_000.0;

/// One fuzzy token: the best tier it reaches across the targets (TS kept
/// the contiguous-first-then-fuzzy order; this generalizes it per field).
fn token_score(token: &str, targets: &SessionSearchText<'_>) -> Option<TokenMatch> {
    contiguous_token_score(token, targets).or_else(|| {
        let score = fuzzy_match(token, &targets.name)?;
        (score <= STRICT_FUZZY_MAX_TOKEN_SCORE).then_some(TokenMatch {
            tier: 4.0,
            quality: score,
        })
    })
}

/// One contiguous token (or the contiguous phase of a fuzzy token). The tiers mirror VS Code
/// quick-open scoring: the identity match is highest, then the name ranks exact > prefix >
/// substring, then the id prefix and substring, then the CWD basename and full path.
fn contiguous_token_score(token: &str, targets: &SessionSearchText<'_>) -> Option<TokenMatch> {
    let needle = normalize(token);
    if needle.is_empty() {
        return Some(TokenMatch {
            tier: 0.0,
            quality: 0.0,
        });
    }
    if needle == normalize(&targets.id) {
        return Some(TokenMatch {
            tier: 0.0,
            quality: 0.0,
        });
    }
    if let Some(name) = label_score(&needle, &targets.name) {
        return Some(name);
    }
    // Targets normalize like the needle: ids and paths match case-insensitively.
    if let Some(found) = normalize(&targets.id).find(&needle) {
        let tier = if found == 0 { 5.0 } else { 6.0 };
        return Some(TokenMatch {
            tier,
            quality: found as f64,
        });
    }
    if let Some(found) = normalize(&cwd_basename(&targets.cwd)).find(&needle) {
        return Some(TokenMatch {
            tier: 7.0,
            quality: found as f64,
        });
    }
    normalize(&targets.cwd)
        .find(&needle)
        .map(|found| TokenMatch {
            tier: 8.0,
            quality: found as f64,
        })
        // The remote row's tailnet host and display model rank last: they
        // identify the machine, not the session (TS #2516's search fix).
        // The branch identifies the session's line of work: below its directory, above the
        // machine.
        .or_else(|| {
            normalize(&targets.branch)
                .find(&needle)
                .or_else(|| normalize(&targets.pr).find(&needle))
                .map(|found| TokenMatch {
                    tier: 8.5,
                    quality: found as f64,
                })
        })
        .or_else(|| {
            normalize(&targets.host)
                .find(&needle)
                .map(|found| TokenMatch {
                    tier: 9.0,
                    quality: found as f64,
                })
        })
        // The conversation ranks below every identifying field: the opening request, then
        // anything said since.
        .or_else(|| {
            normalize(&targets.first_message)
                .find(&needle)
                .map(|found| TokenMatch {
                    tier: 10.0,
                    quality: found as f64,
                })
        })
        .or_else(|| {
            targets.transcript.find(&needle).map(|found| TokenMatch {
                tier: 11.0,
                quality: found as f64,
            })
        })
}

/// The search normalization (lowercase, whitespace runs collapsed to one space): a target
/// prepared once with this matches the needles the search normalizes the same way.
#[must_use]
pub(crate) fn normalize_search_text(text: &str) -> String {
    normalize(text)
}

/// The name tiers: exact, prefix (shorter labels win), then substring (earlier wins).
fn label_score(needle: &str, name: &str) -> Option<TokenMatch> {
    let name = normalize(name);
    if name.is_empty() {
        return None;
    }
    if name == needle {
        return Some(TokenMatch {
            tier: 1.0,
            quality: 0.0,
        });
    }
    if name.strip_prefix(needle).is_some() {
        return Some(TokenMatch {
            tier: 2.0,
            quality: (name.chars().count() - needle.chars().count()) as f64,
        });
    }
    name.find(needle).map(|found| TokenMatch {
        tier: 3.0,
        quality: found as f64,
    })
}

/// Lowercase and collapse whitespace.
fn normalize(text: &str) -> String {
    text.to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The CWD's last path segment (`Path::file_name`), the directory label.
fn cwd_basename(cwd: &str) -> String {
    std::path::Path::new(cwd)
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default()
}
