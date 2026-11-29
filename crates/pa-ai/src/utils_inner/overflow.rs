//! Context overflow detection: the provider pattern table and the silent-overflow heuristics.

use std::sync::OnceLock;

use regex::Regex;

use crate::types::{AssistantMessage, StopReason};

fn overflow_patterns() -> &'static Vec<Regex> {
    static PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        [
            r"prompt is too long",                             // Anthropic token overflow
            r"request_too_large", // Anthropic request byte-size overflow (HTTP 413)
            r"input is too long for requested model", // Amazon Bedrock
            r"exceeds the context window", // OpenAI (Completions & Responses API)
            r"(?i)input token count.*exceeds the maximum", // Google (Gemini)
            r"(?i)maximum prompt length is \d+", // xAI (Grok)
            r"(?i)reduce the length of the messages", // Groq
            r"(?i)maximum context length is \d+ tokens", // OpenRouter (all backends)
            r"(?i)exceeds the model's maximum context length", // LiteLLM
            r"(?i)exceeds the limit of \d+", // GitHub Copilot
            r"(?i)exceeds the available context size", // llama.cpp server
            r"(?i)greater than the context length", // LM Studio
            r"(?i)context window exceeds limit", // MiniMax
            r"(?i)exceeded model token limit", // Kimi For Coding
            r"(?i)too large for model with \d+ maximum context length", // Mistral
            r"(?i)model_context_window_exceeded", // z.ai non-standard finish_reason surfaced as error text
            r"(?i)combined input and output tokens", // Prime Inference-style combined ceilings
            r"(?i)accepts at most \d+ combined",  // "accepts at most 1048576 combined tokens"
            r"(?i)reduce the input length or requested output length", // combined-limit remedy text
            r"(?i)prompt too long; exceeded (?:max )?context length", // Ollama explicit overflow error
            r"(?i)context[_ ]length[_ ]exceeded",                     // Generic fallback
            r"(?i)too many tokens",                                   // Generic fallback
            r"(?i)token limit exceeded",                              // Generic fallback
            r"(?i)^4(?:00|13)\s*(?:status code)?\s*\(no body\)", // Cerebras: 400/413 with no body
            // Any HTTP 413 is a request-size overflow regardless of provider or body
            // wording: an oversized request body can never succeed on retry, so
            // it belongs with the compact-and-retry arm, not the error ladder.
            // The primary claim is the structured status on the
            // `provider_stream_failure` diagnostic (`is_context_overflow` reads
            // it); the arms below cover message-text-only paths - the
            // SDK-composed `"413 <body>"`, the `"X API error (413): ..."`
            // composition, and the 413 wording families.
            r"(?i)^(?:[\w -]+ API error \(413\):|413(?:\s|:|$))",
            // "413 Request Entity Too Large" (nginx), "request entity too large"
            // (express/body-parser), "request body too large" (Go MaxBytesReader).
            r"(?i)request[_ ](?:body|entity)[_ ](?:is[_ ])?too[_ ]large",
            r"(?i)exceeds the body size limit", // Prime Inference 413 wording
            r"(?i)payload too large",           // the HTTP 413 reason phrase
        ]
        .iter()
        .map(|pattern| Regex::new(pattern).expect("static regex"))
        .collect()
    })
}

fn non_overflow_patterns() -> &'static Vec<Regex> {
    static PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        [
            r"(?i)^(Throttling error|Service unavailable):", // AWS Bedrock non-overflow errors
            r"(?i)rate limit",                               // Generic rate limiting
            r"(?i)too many requests",                        // Generic HTTP 429 style
        ]
        .iter()
        .map(|pattern| Regex::new(pattern).expect("static regex"))
        .collect()
    })
}

/// The HTTP status recorded on the message's `provider_stream_failure` diagnostic by the
/// provider terminal path, when one was recorded.
fn stream_failure_status(message: &AssistantMessage) -> Option<u16> {
    message
        .diagnostics
        .as_ref()?
        .iter()
        .find(|diagnostic| diagnostic.type_ == "provider_stream_failure")
        .and_then(|diagnostic| diagnostic.details.as_ref())
        .and_then(|details| details.get("status"))
        .and_then(serde_json::Value::as_u64)
        .and_then(|status| u16::try_from(status).ok())
}

/// Check if an assistant message represents a context overflow error.
///
/// Handles error-based overflow (`stop_reason` "error" with a pattern-matching message), silent
/// overflow (usage.input exceeds the context window while the stream reported success), and
/// length-stop overflow (server truncates input, returns `stop_reason` "length" with zero output).
#[must_use]
pub fn is_context_overflow(message: &AssistantMessage, context_window: Option<u64>) -> bool {
    // A 413 recorded on the failure diagnostic is the request-size overflow regardless of
    // how the provider composed the message text (`from_http_status_body` rewrites the
    // text; the structured status covers every provider).
    if message.stop_reason == StopReason::Error && stream_failure_status(message) == Some(413) {
        return true;
    }
    if message.stop_reason == StopReason::Error
        && let Some(error_message) = &message.error_message
    {
        let is_non_overflow = non_overflow_patterns()
            .iter()
            .any(|p| p.is_match(error_message));
        if !is_non_overflow
            && overflow_patterns()
                .iter()
                .any(|p| p.is_match(error_message))
        {
            return true;
        }
    }

    if let Some(context_window) = context_window {
        if message.stop_reason == StopReason::Stop {
            let input_tokens = message.usage.input + message.usage.cache_read;
            if input_tokens > context_window {
                return true;
            }
        }

        // Length-stop overflow (Xiaomi MiMo style): server truncates oversized input to fit the
        // context window, leaving no room for output.
        if message.stop_reason == StopReason::Length && message.usage.output == 0 {
            let input_tokens = message.usage.input + message.usage.cache_read;
            #[expect(
                clippy::cast_precision_loss,
                reason = "the 0.99 ratio threshold is the TS port's f64 comparison; token counts sit far below 2^53"
            )]
            if (input_tokens as f64) >= context_window as f64 * 0.99 {
                return true;
            }
        }
    }

    false
}

/// Convenience used by providers when assembling error messages from a raw body.
#[must_use]
pub fn error_message_has_overflow(error_message: &str) -> bool {
    let is_non_overflow = non_overflow_patterns()
        .iter()
        .any(|p| p.is_match(error_message));
    !is_non_overflow
        && overflow_patterns()
            .iter()
            .any(|p| p.is_match(error_message))
}
