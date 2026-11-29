//! The #2117 error classifier: a failed model call's message becomes a
//! fixed (category, subtype, code, `http_status`) tuple plus a fixed
//! diagnostic; raw provider text never uploads. Order: a bounded HTTP
//! status, then a safe error code, then the reviewed fixed-string set.

/// The fixed diagnostic messages per subtype (#2117 `TELEMETRY_ERROR_MESSAGES`):
/// the only error descriptions eligible for upload.
pub const ERROR_DIAGNOSTICS: &[(&str, &str)] = &[
    ("credential_missing", "No API key found for [provider]."),
    (
        "credential_invalid",
        "Provider rejected the supplied credentials.",
    ),
    ("credential_expired", "Provider credentials have expired."),
    (
        "authentication_rejected",
        "Provider rejected authentication; the underlying reason is unknown.",
    ),
    (
        "permission_denied",
        "Provider denied access to the requested resource.",
    ),
    (
        "model_access_denied",
        "The selected model is not accessible.",
    ),
    (
        "insufficient_balance",
        "The provider reported insufficient balance.",
    ),
    (
        "quota_exceeded",
        "The provider reported an exhausted quota.",
    ),
    ("rate_limited", "Provider rate limit exceeded."),
    ("network_error", "A network connection failed."),
    ("timeout", "The operation timed out."),
    (
        "provider_unavailable",
        "The provider is temporarily unavailable.",
    ),
    (
        "refusal",
        "The provider refused the request or blocked the response.",
    ),
    (
        "malformed_response",
        "Provider returned a malformed response.",
    ),
    (
        "stream_drop",
        "The provider ended the response stream without a stop signal.",
    ),
    (
        "context_limit",
        "The request exceeded the model context limit.",
    ),
    (
        "configuration_error",
        "The application could not load or use its configuration.",
    ),
    ("filesystem_error", "A local file operation failed."),
    (
        "session_unavailable",
        "The requested session is unavailable.",
    ),
    ("cancelled", "Request was aborted."),
    (
        "unknown",
        "An error occurred; private error details were omitted.",
    ),
];

/// The fixed provider transport disclosures pa-ai emits when the turn's
/// auto-retries exhaust (`ProviderConnectionError::message` and the
/// AWS h2 failure texts, `crates/pa-ai/src/utils_inner/stream_failure.rs`):
/// a recognized disclosure prefix is typed evidence, unlike a bare
/// keyword. Prefix-matched because some families append a cause
/// (`Request timed out: <cause>`) or the SDK's wrapper
/// (`Unexpected HTTP client error: TypeError: <raw>`).
const TRANSPORT_DISCLOSURES: &[(&str, &str)] = &[
    ("Connection error.", "network_error"),
    ("Request timed out", "timeout"),
    (
        "Unable to connect. Is the computer able to access the url?",
        "network_error",
    ),
    (
        "Unexpected HTTP client error: TypeError: Unable to connect",
        "network_error",
    ),
    ("Protocol error", "network_error"),
    ("Stream closed with error code", "network_error"),
    ("Session closed with error code", "network_error"),
    ("The pending stream has been canceled", "network_error"),
];

/// The reviewed fixed-string error messages (#2117
/// `TELEMETRY_SAFE_ERROR_MESSAGES`): an exact match may ride as `error_message`.
const REVIEWED_MESSAGES: &[(&str, &str)] = &[
    ("cancelled", "Request was aborted"),
    ("cancelled", "The operation was aborted."),
    ("cancelled", "The operation was aborted"),
    ("network_error", "fetch failed"),
    ("provider_unavailable", "Provider overloaded"),
    ("rate_limited", "Provider rate limit exceeded"),
    (
        "malformed_response",
        "Provider returned a malformed response",
    ),
    ("refusal", "Model refused to respond"),
    ("refusal", "Response blocked by provider safety filters"),
    ("refusal", "Provider finish_reason: content_filter"),
    ("network_error", "Provider finish_reason: network_error"),
    ("provider_unavailable", "Provider server error"),
    ("authentication_rejected", "Provider authentication failed"),
    (
        "permission_denied",
        "Provider denied access to the requested resource",
    ),
    ("malformed_response", "Provider rejected the request"),
    ("network_error", "Provider stream failed"),
    ("filesystem_error", "Failed to acquire auth storage lock"),
    ("filesystem_error", "Auth storage lock was compromised"),
];

/// The safe error codes and their subtypes (#2117 `CODE_SUBTYPES`): a code
/// token classifies the error; the message text itself never uploads.
const CODE_SUBTYPES: &[(&str, &str)] = &[
    ("invalid_api_key", "credential_invalid"),
    ("invalid_token", "credential_invalid"),
    ("invalid_grant", "credential_invalid"),
    ("token_expired", "credential_expired"),
    ("expired_token", "credential_expired"),
    ("missing_api_key", "credential_missing"),
    ("authentication_error", "authentication_rejected"),
    ("unauthorized", "authentication_rejected"),
    ("permission_error", "permission_denied"),
    ("permission_denied", "permission_denied"),
    ("access_denied", "permission_denied"),
    ("forbidden", "permission_denied"),
    ("model_not_found", "model_access_denied"),
    ("model_access_denied", "model_access_denied"),
    ("usage_not_included", "model_access_denied"),
    ("insufficient_funds", "insufficient_balance"),
    ("insufficient_balance", "insufficient_balance"),
    ("insufficient_quota", "quota_exceeded"),
    ("quota_exceeded", "quota_exceeded"),
    ("resource_exhausted", "quota_exceeded"),
    ("rate_limit_error", "rate_limited"),
    ("rate_limit_exceeded", "rate_limited"),
    ("too_many_requests", "rate_limited"),
    ("overloaded_error", "provider_unavailable"),
    ("server_error", "provider_unavailable"),
    ("api_error", "provider_unavailable"),
    ("service_unavailable", "provider_unavailable"),
    ("refusal", "refusal"),
    ("content_filter", "refusal"),
    ("safety", "refusal"),
    ("malformed_response", "malformed_response"),
    ("stream_drop", "stream_drop"),
    ("context_length_exceeded", "context_limit"),
    ("context_window_exceeded", "context_limit"),
    ("ECONNRESET", "network_error"),
    ("ECONNREFUSED", "network_error"),
    ("EHOSTUNREACH", "network_error"),
    ("ENETUNREACH", "network_error"),
    ("ENOTFOUND", "network_error"),
    ("EAI_AGAIN", "network_error"),
    ("EPIPE", "network_error"),
    ("ETIMEDOUT", "timeout"),
    ("UND_ERR_CONNECT_TIMEOUT", "timeout"),
    ("UND_ERR_HEADERS_TIMEOUT", "timeout"),
    ("UND_ERR_BODY_TIMEOUT", "timeout"),
    ("UND_ERR_SOCKET", "network_error"),
    ("ENOENT", "filesystem_error"),
    ("EACCES", "filesystem_error"),
    ("EPERM", "filesystem_error"),
    ("ENOSPC", "filesystem_error"),
    ("EMFILE", "filesystem_error"),
    ("EROFS", "filesystem_error"),
    ("ELOCKED", "filesystem_error"),
];

/// The subtype's legacy category: structured evidence names the
/// category, never the raw message wording.
fn subtype_category(subtype: &str) -> &'static str {
    match subtype {
        "credential_missing"
        | "credential_invalid"
        | "credential_expired"
        | "authentication_rejected" => "authentication",
        "quota_exceeded" | "rate_limited" => "rate_limit",
        "network_error" | "stream_drop" => "network",
        "timeout" => "timeout",
        "provider_unavailable" => "provider_unavailable",
        "context_limit" => "context_limit",
        _ => "other",
    }
}

/// Whether the subtype's failures are retryable by the auto-retry policy
/// (the classifier's static verdict).
fn subtype_retryable(subtype: &str) -> bool {
    matches!(
        subtype,
        "quota_exceeded"
            | "rate_limited"
            | "network_error"
            | "stream_drop"
            | "timeout"
            | "provider_unavailable"
            | "malformed_response"
            | "insufficient_balance"
    )
}

/// One failed call's classification. No raw message text is carried.
#[derive(Debug, Clone, PartialEq)]
pub struct ErrorClassification {
    /// The fixed diagnostic for the subtype.
    pub diagnostic: &'static str,
    /// The reviewed fixed-string message, when the raw text matched one
    /// exactly (the only message text eligible for upload).
    pub safe_message: Option<(&'static str, &'static str)>,
    /// `category` is the legacy `error_category` vocabulary.
    pub category: &'static str,
    pub subtype: &'static str,
    /// The recognized safe error code, when one named the subtype.
    pub code: Option<&'static str>,
    /// A bounded HTTP status observed in the text.
    pub http_status: Option<u64>,
    /// How the classification was reached.
    pub classification_source: &'static str,
    /// The static retryability verdict for the subtype.
    pub retryable: bool,
}

impl ErrorClassification {
    /// The nano-rlm #200 ACP-boundary view: only the exhausted model
    /// connection family is `model_transport` (the one class a host may
    /// re-prompt on). HTTP status errors keep their provider categories —
    /// a host retry is a fresh prompt, not an idempotent replay, so
    /// `retryable` verdicts from the auto-retry policy (rate limits,
    /// quota, balance, malformed responses) do not transfer to the
    /// boundary.
    #[must_use]
    pub fn is_model_transport(&self) -> bool {
        // An HTTP-status classification (a 408 reads as `timeout`) is a
        // provider answer over a live connection, not a model-connection
        // failure: the status verdicts keep their provider categories.
        matches!(self.subtype, "network_error" | "stream_drop" | "timeout")
            && self.http_status.is_none()
    }
}

/// Classify one failed call's error message. The message itself never
/// uploads: only the fixed tuples, the diagnostic, and a reviewed string.
#[must_use]
pub fn classify_error_message(message: &str) -> ErrorClassification {
    let diagnostic = |subtype: &str| {
        ERROR_DIAGNOSTICS
            .iter()
            .find(|(known, _)| *known == subtype)
            .map_or(
                "An error occurred; private error details were omitted.",
                |(_, diagnostic)| *diagnostic,
            )
    };
    // 1. A bounded HTTP status is the strongest structured evidence.
    if let Some(status) = bounded_http_status(message) {
        let subtype = match status {
            401 | 403 => "authentication_rejected",
            402 => "insufficient_balance",
            404 => "model_access_denied",
            408 => "timeout",
            413 => "context_limit",
            429 => "rate_limited",
            500..=599 => "provider_unavailable",
            _ => "unknown",
        };
        return ErrorClassification {
            diagnostic: diagnostic(subtype),
            safe_message: None,
            category: subtype_category(subtype),
            subtype,
            code: None,
            http_status: Some(status),
            classification_source: "http_status",
            retryable: subtype_retryable(subtype),
        };
    }
    // 2. A recognized safe error code token names the subtype. The match
    // runs case-insensitively in both directions; the code keeps its
    // canonical spelling.
    let lowered = message.to_ascii_lowercase();
    if let Some((code, subtype)) = CODE_SUBTYPES.iter().find(|(code, _)| {
        let lowered_code = code.to_ascii_lowercase();
        lowered.contains(&lowered_code) || message.contains(*code)
    }) {
        return ErrorClassification {
            diagnostic: diagnostic(subtype),
            safe_message: None,
            category: subtype_category(subtype),
            subtype,
            code: Some(code),
            http_status: None,
            classification_source: "typed_error",
            retryable: subtype_retryable(subtype),
        };
    }
    // 3. A fixed provider transport disclosure (prefix match): the
    // exhausted-connection family pa-ai itself discloses, so the most
    // common real connection failures classify instead of reading as
    // `unknown`.
    if let Some((_, subtype)) = TRANSPORT_DISCLOSURES
        .iter()
        .find(|(disclosure, _)| message.starts_with(disclosure))
    {
        return ErrorClassification {
            diagnostic: diagnostic(subtype),
            safe_message: None,
            category: subtype_category(subtype),
            subtype,
            code: None,
            http_status: None,
            classification_source: "transport_disclosure",
            retryable: subtype_retryable(subtype),
        };
    }
    // 4. A reviewed fixed-string message (exact match, the only text that
    // may upload).
    if let Some((subtype, reviewed)) = REVIEWED_MESSAGES
        .iter()
        .find(|(_, reviewed)| reviewed == &message)
    {
        return ErrorClassification {
            diagnostic: diagnostic(subtype),
            safe_message: Some(("reviewed_literal", reviewed)),
            category: subtype_category(subtype),
            subtype,
            code: None,
            http_status: None,
            classification_source: "reviewed_message",
            retryable: subtype_retryable(subtype),
        };
    }
    // 5. Unmatched: the generic diagnostic; the raw text never uploads.
    ErrorClassification {
        diagnostic: diagnostic("unknown"),
        safe_message: None,
        category: "other",
        subtype: "unknown",
        code: None,
        http_status: None,
        classification_source: "unknown",
        retryable: false,
    }
}

/// A digit-bounded `[45]dd` HTTP status in the text.
fn bounded_http_status(message: &str) -> Option<u64> {
    let bytes = message.as_bytes();
    for index in 0..bytes.len() {
        if !matches!(bytes[index], b'4' | b'5') || index + 2 >= bytes.len() {
            continue;
        }
        let (b, c) = (bytes[index + 1], bytes[index + 2]);
        if !b.is_ascii_digit() || !c.is_ascii_digit() {
            continue;
        }
        let digit_before = index > 0 && bytes[index - 1].is_ascii_digit();
        let digit_after = index + 3 < bytes.len() && bytes[index + 3].is_ascii_digit();
        // A word boundary, not just a digit boundary: `500ms` / `429s`
        // (durations in the message text) never read as statuses.
        let unit_after = index + 3 < bytes.len() && bytes[index + 3].is_ascii_alphabetic();
        if !digit_before && !digit_after && !unit_after {
            let status = u64::from(bytes[index] - b'0') * 100
                + u64::from(b - b'0') * 10
                + u64::from(c - b'0');
            return Some(status);
        }
    }
    None
}
