//! Host patterns and the allow/deny policy over them (Codex's
//! `network-proxy` domain matcher, reduced to its three selectors).
//!
//! - `example.com`: exactly that host (an IP literal works the same way);
//! - `*.example.com`: any subdomain, not the apex;
//! - `**.example.com`: the apex and any subdomain.
//!
//! Matching is ASCII case-insensitive and ignores a trailing dot; there is
//! no IDNA conversion, so an internationalized name is listed in its
//! Punycode spelling. The global `*` is refused: "every host" is
//! `sandbox.network: true`, not an allow list.

use std::net::IpAddr;

/// One parsed host pattern.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostPattern {
    /// The host itself.
    Exact(String),
    /// `*.domain`: subdomains of `domain`, not `domain`.
    Subdomains(String),
    /// `**.domain`: `domain` and its subdomains.
    DomainAndSubdomains(String),
}

impl HostPattern {
    /// Parse one pattern.
    ///
    /// # Errors
    ///
    /// The reason, for an empty pattern, the global `*`, a wildcard
    /// anywhere but a leading `*.` / `**.`, a port, a path or whitespace.
    pub fn parse(pattern: &str) -> Result<Self, String> {
        let raw = pattern.trim();
        let refuse = |why: &str| Err(format!("host pattern `{pattern}`: {why}"));
        if raw.is_empty() {
            return refuse("empty");
        }
        if raw == "*" || raw == "**" {
            return refuse(
                "the global wildcard is not an allow list (use `sandbox.network: true` for every \
                 host)",
            );
        }
        if raw.contains(['/', '\\', '{', '}', '?']) || raw.chars().any(char::is_whitespace) {
            return refuse("only a host name, an IP address, `*.domain` or `**.domain`");
        }
        let (make, domain): (fn(String) -> HostPattern, &str) =
            if let Some(domain) = raw.strip_prefix("**.") {
                (HostPattern::DomainAndSubdomains, domain)
            } else if let Some(domain) = raw.strip_prefix("*.") {
                (HostPattern::Subdomains, domain)
            } else {
                (HostPattern::Exact, raw)
            };
        if domain.contains('*') {
            return refuse("a wildcard may only lead the pattern (`*.domain` or `**.domain`)");
        }
        let host = normalize_host(domain);
        if host.is_empty() {
            return refuse("empty domain");
        }
        if host.contains(':') && host.parse::<IpAddr>().is_err() {
            return refuse("ports are not part of a host pattern");
        }
        Ok(make(host))
    }

    /// Whether `host` (already [`normalize_host`]d) matches.
    #[must_use]
    pub fn matches(&self, host: &str) -> bool {
        match self {
            HostPattern::Exact(exact) => host == exact,
            HostPattern::Subdomains(domain) => is_subdomain(host, domain),
            HostPattern::DomainAndSubdomains(domain) => {
                host == domain || is_subdomain(host, domain)
            }
        }
    }
}

fn is_subdomain(host: &str, domain: &str) -> bool {
    host.strip_suffix(domain)
        .and_then(|label| label.strip_suffix('.'))
        .is_some_and(|label| !label.is_empty())
}

/// A host as patterns compare it: trimmed, brackets dropped from an IPv6
/// literal, ASCII-lowercased, without a trailing dot.
#[must_use]
pub fn normalize_host(host: &str) -> String {
    let host = host.trim();
    let host = host
        .strip_prefix('[')
        .and_then(|inner| inner.strip_suffix(']'))
        .unwrap_or(host);
    host.trim_end_matches('.').to_ascii_lowercase()
}

/// How the policy classifies one host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostVerdict {
    /// A deny pattern matches: refused, never asked.
    Denied,
    /// An allow pattern matches; `exact` when an exact pattern does (a
    /// wildcard match must also resolve to a public address).
    Allowed { exact: bool },
    /// Neither list names it: the user may be asked.
    Unlisted,
}

/// The allow and deny lists. Deny wins.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostPolicy {
    allow: Vec<HostPattern>,
    deny: Vec<HostPattern>,
}

impl HostPolicy {
    /// The policy of two pattern lists, and the reason for each pattern
    /// that does not parse (it is left out: a bad allow entry allows
    /// nothing, a bad deny entry denies nothing, and the caller reports it).
    #[must_use]
    pub fn from_lists(allow: &[String], deny: &[String]) -> (Self, Vec<String>) {
        let mut errors = Vec::new();
        let mut parse = |patterns: &[String]| -> Vec<HostPattern> {
            patterns
                .iter()
                .filter_map(|pattern| {
                    HostPattern::parse(pattern)
                        .map_err(|error| errors.push(error))
                        .ok()
                })
                .collect()
        };
        let allow = parse(allow);
        let deny = parse(deny);
        (Self { allow, deny }, errors)
    }

    /// Classify `host` (any spelling; it is normalized here).
    #[must_use]
    pub fn verdict(&self, host: &str) -> HostVerdict {
        let host = normalize_host(host);
        if self.deny.iter().any(|pattern| pattern.matches(&host)) {
            return HostVerdict::Denied;
        }
        let mut matching = self.allow.iter().filter(|pattern| pattern.matches(&host));
        match matching.next() {
            None => HostVerdict::Unlisted,
            Some(first) => HostVerdict::Allowed {
                exact: matches!(first, HostPattern::Exact(_))
                    || matching.any(|pattern| matches!(pattern, HostPattern::Exact(_))),
            },
        }
    }
}

/// Whether `ip` is a loopback, private, link-local, shared (CGNAT),
/// unique-local or unspecified address: somewhere a wildcard allow entry
/// must not lead (a name under an allowed domain resolving to a machine on
/// the local network).
#[must_use]
pub fn is_local_address(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => {
            let [first, second, ..] = ip.octets();
            ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || ip.is_unspecified()
                || ip.is_broadcast()
                || (first == 100 && (64..128).contains(&second))
        }
        IpAddr::V6(ip) => {
            let first = ip.segments()[0];
            ip.is_loopback()
                || ip.is_unspecified()
                || (first & 0xfe00) == 0xfc00
                || (first & 0xffc0) == 0xfe80
        }
    }
}
