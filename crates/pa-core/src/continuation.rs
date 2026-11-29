//! Self-continuation: decide whether to push the agent into another turn
//! after it stops, and what to tell it.
//!
//! The host owns the state (task counts, in-flight work, permission mode) and
//! calls [`decide`] when a turn ends. A `Some` result means "inject
//! [`ContinueReason::nudge`] as a user message (jfc wraps it in
//! `<system-reminder>` tags) and start the next turn". The host also owns the
//! counter: increment it on every self-continuation and reset it to 0 when the
//! user types something.

/// Default cap on consecutive self-continuations (jfc's
/// `[continuation] max_self_continuations`).
pub const DEFAULT_MAX_SELF_CONTINUATIONS: u32 = 25;

/// Why the provider ended the turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    StopSequence,
    PauseTurn,
    Refusal,
    Other(String),
}

/// Refusals never self-continue: re-prompting a refusal is a retry loop.
#[must_use]
pub fn should_self_continue_after_stop_reason(stop_reason: &StopReason) -> bool {
    !matches!(stop_reason, StopReason::Refusal)
        && !matches!(stop_reason, StopReason::Other(s) if looks_like_refusal_stop_reason(s))
}

#[must_use]
pub fn looks_like_refusal_stop_reason(reason: &str) -> bool {
    reason == "content_filter" || reason.contains("refusal")
}

/// Snapshot of the runtime fields that must all be quiet before the next turn
/// may start.
#[derive(Debug, Clone, Copy, Default)]
pub struct TurnIdleness {
    pub is_streaming: bool,
    pub pending_approval: bool,
    pub approval_queue_len: usize,
    pub pending_tool_calls_len: usize,
    pub queued_prompts_len: usize,
    pub pending_classifications: usize,
    pub in_flight_eager_dispatches: usize,
    pub in_flight_tool_batches: usize,
}

/// True iff the runtime is quiescent. The `in_flight_*` checks matter: when a
/// turn ends with `ToolUse`, the host dispatches the tool batch and only then
/// reaches this check. Continuing while those counters are positive starts the
/// next turn over still-running tools, which then come back as abandoned.
#[must_use]
pub fn turn_is_idle_for_self_continue(idle: &TurnIdleness) -> bool {
    !idle.is_streaming
        && !idle.pending_approval
        && idle.approval_queue_len == 0
        && idle.pending_tool_calls_len == 0
        && idle.queued_prompts_len == 0
        && idle.pending_classifications == 0
        && idle.in_flight_eager_dispatches == 0
        && idle.in_flight_tool_batches == 0
}

/// Detect a "permission-asking stall": the assistant finished a chunk of work
/// and ended the turn by *asking whether to do the next obvious step* instead
/// of doing it. Corpus analysis of 133 jfc turns where the user had to type
/// "continue" showed ~41% ended this way ("Want me to …?", a trailing
/// question, "shall I", "let me know").
///
/// `text` is the plain text of the last assistant message. Pass it only when
/// that message made no tool calls; tool-bearing turns continue through the
/// normal agent loop instead.
/// Permission-asking phrases in the tail of a stalled turn.
const STALL_PHRASES: &[&str] = &[
    "want me to",
    "shall i ",
    "should i ",
    "would you like",
    "do you want",
    "let me know",
    "if you want",
    "if you'd like",
    "ready to proceed",
    "ready to implement",
    "want to pick",
    "any changes before",
    "or call this a stable checkpoint",
];

#[must_use]
pub fn assistant_text_stalls(text: &str) -> bool {
    let trimmed = text.trim_end();
    if trimmed.is_empty() {
        return false;
    }

    // Inspect the closing window (last ~240 bytes) — stalls live at the end.
    let tail = lowercase_tail(trimmed, 240);

    if STALL_PHRASES.iter().any(|p| tail.contains(p)) {
        return true;
    }

    // Action announced but not taken: the turn ended by *narrating the next
    // step* ("Now I'll implement …", "Let me verify …", "I'll start by …")
    // with no tool call. Corpus mining of the user's jfc + prime-agent
    // transcripts (2026-11-12) found this is how the model stalls most often:
    // of 36 non-error text turns the user had to resume by hand, the
    // permission-phrase + trailing-`?` rule caught 3 (8%); adding this one
    // raised it to 25 (69%). Safe here because this guard only sees genuinely
    // ended, tool-free turns — an announced action with no tool run is a stall.
    if assistant_announces_action(trimmed) || hands_off_on_a_word(&tail) {
        return true;
    }

    // Ended on a dumped table/data block with no closing prose, or by listing
    // what is still undone without claiming the next step — both are "there is
    // obviously more to do" stalls that a user drives through with "continue".
    if ends_on_data_block(trimmed) || REMAINING_WORK_MARKERS.iter().any(|m| tail.contains(m)) {
        return true;
    }

    // A trailing question mark is a weaker but real signal: the turn ended on
    // a question, which in a factory context is a request for direction.
    trimmed.ends_with('?')
}

/// Phrases that hand the next step to a one-word reply ("Say \"publish\" and I'll
/// run them.", "Reply **\"go\"** and I'll run the 6 steps", "Your call.").
const WORD_HANDOFF_PHRASES: &[&str] = &["say \"", "reply \"", "say the word", "your call"];

/// Actions a self-continue must not take on the strength of a word handoff:
/// they reach outside the machine or cannot be undone.
const OUTWARD_ACTIONS: &[&str] = &["push", "publish", "deploy", "merge", "delete", "release"];

/// True when the closing window asks for a one-word go-ahead and the step it
/// gates stays on the machine. `tail` is [`lowercase_tail`]'s window.
fn hands_off_on_a_word(tail: &str) -> bool {
    let tail = tail.replace('*', "");
    WORD_HANDOFF_PHRASES.iter().any(|p| tail.contains(p))
        && !tail.split(|c: char| !c.is_alphanumeric()).any(|word| {
            OUTWARD_ACTIONS
                .iter()
                .any(|action| word.starts_with(action))
        })
}

/// The turn ended by dumping a markdown table or data block and stopping: the
/// last non-empty line is a table row with no sentence summarizing it.
fn ends_on_data_block(text: &str) -> bool {
    let last = text
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    last.starts_with('|') && last.ends_with('|') && last.matches('|').count() >= 3
}

/// Phrases that enumerate remaining work without claiming the next step
/// ("X still needs...", "Y is still unverified", "after that, ..."). Distinct
/// from a legitimate wait ("still before the nightly"), which stays undetected.
const REMAINING_WORK_MARKERS: &[&str] = &[
    "still needs",
    "still unverified",
    "still open",
    "still to be",
    "still has to",
    "what's left",
    "what remains",
    "after that,",
];

/// Strong continue signal: the turn ended by announcing or listing a next
/// action it did not take ("Now I'll …", "Let me …", "Next steps: 1. …"), or by
/// teeing up output with a trailing colon and then stopping ("Now rebuild and
/// check:"). True in both modes. The trailing-colon case ran 31% continue in the
/// 2026-11-12 corpus vs an 8% baseline — the model was about to produce content
/// and the turn ended before it did.
#[must_use]
pub fn assistant_announces_action(text: &str) -> bool {
    let trimmed = text.trim_end();
    last_sentence_announces_action(trimmed)
        || announces_plan_list(trimmed)
        || ends_on_teed_up_colon(trimmed)
        || ends_mid_sentence(trimmed)
}

/// Words a finished sentence never ends on: a reply that stops on one ("...I'll
/// fan out independent audits for") was cut off, though the provider reported a
/// normal stop.
const DANGLING_WORDS: &[&str] = &[
    "the", "a", "an", "for", "to", "of", "and", "with", "in", "on", "by", "from", "into", "at",
    "or", "that",
];

fn ends_mid_sentence(text: &str) -> bool {
    text.ends_with(|c: char| c.is_alphabetic())
        && text
            .split_whitespace()
            .next_back()
            .is_some_and(|word| DANGLING_WORDS.contains(&word.to_lowercase().as_str()))
}

/// True when the turn ends on a `:` that tees up content the model never wrote.
/// Guards against a bare label by requiring a few words before the colon.
fn ends_on_teed_up_colon(text: &str) -> bool {
    let last = text.lines().next_back().unwrap_or("").trim();
    last.ends_with(':') && last.split_whitespace().count() >= 3
}

/// The last `max_bytes` of `text`, lowercased — the closing window where stalls,
/// waits and provider errors live. The cut snaps forward to a char boundary so a
/// multi-byte char (an em-dash, an emoji) straddling it cannot panic the slice.
fn lowercase_tail(text: &str, max_bytes: usize) -> String {
    text[text.ceil_char_boundary(text.len().saturating_sub(max_bytes))..]
        .to_lowercase()
        .replace('\u{2019}', "'")
}

/// The last non-empty sentence of `text`, lowercased.
fn last_sentence(text: &str) -> String {
    text.rsplit(['.', '!', '?', '\n'])
        .map(str::trim)
        .find(|s| !s.is_empty())
        .unwrap_or("")
        .to_lowercase()
        .replace('\u{2019}', "'")
}

/// "Next steps:" / "Next:" / numbered-plan ending with no action taken.
fn announces_plan_list(text: &str) -> bool {
    let tl = text.trim_end();
    let tl = lowercase_tail(tl, 200);
    ["next steps:", "remaining steps:", "plan:", "next:"]
        .iter()
        .any(|marker| tl.contains(marker))
}

/// Near-future action leads: the model says it is *about to* do something.
const ACTION_LEADS: &[&str] = &[
    "let me ",
    "let's ",
    "i'll ",
    "i will ",
    "i am going to ",
    "i'm going to ",
    "now i'll ",
    "now i will ",
    "now let me ",
    "next i'll ",
    "next, i'll ",
    "next let me ",
];

/// Connectives after which an action lead still announces the next step
/// ("...so first I'll reread", "...then let me check"). Each carries its own
/// surrounding spaces so a substring match cannot fire inside a word
/// ("underst`and i'll`").
const ACTION_CONNECTIVES: &[&str] = &[" so ", " then ", " first ", ", so ", ", then "];

/// True when the last sentence of `text` starts with — or, after a connective
/// like "—", "so", "then", "first", contains — a near-future action lead.
/// Checking only the last sentence keeps a mid-report "let me explain" from
/// tripping it.
fn last_sentence_announces_action(text: &str) -> bool {
    let last = last_sentence(text);
    ACTION_LEADS.iter().any(|lead| {
        last.starts_with(lead)
            || last.contains(&format!("— {lead}"))
            || last.contains(&format!(". {lead}"))
            || ACTION_CONNECTIVES
                .iter()
                .any(|conn| last.contains(&format!("{conn}{lead}")))
    })
}

/// Provider-degradation lines that render as ordinary assistant text. A
/// self-continue here just re-runs the failing request — the user should retry
/// or the host should back off. jfc's refusal gate does not cover these because
/// they arrive with a normal stop reason, not `Refusal`. prime-agent surfaces its
/// own provider failures as `stopReason: "error"` with empty text, so only
/// banner phrases stay here: "rate limit", "try again" and "content filter"
/// matched 12 of 2,087 real turn-ends, all ordinary prose ("Try again: `-m ...`",
/// "paced to avoid the site's rate limit:").
const PROVIDER_ERROR_MARKERS: &[&str] = &["overloaded", "accounts exhausted", "press ctrl+r"];

/// True when the assistant text is really a surfaced provider error.
#[must_use]
pub fn looks_like_provider_error(text: &str) -> bool {
    let tl = text.trim_end();
    let tl = lowercase_tail(tl, 300);
    PROVIDER_ERROR_MARKERS.iter().any(|m| tl.contains(m))
}

/// The model kicked off background work and is correctly waiting for it
/// (64 such turn-ends in the 2026-11-12 corpus, none of which a human resumed by
/// hand). Continuing here interrupts a legitimate wait, so it suppresses a
/// self-continue regardless of mode.
const WAIT_MARKERS: &[&str] = &[
    "in the background",
    "running in the background",
    "i'll report",
    "will report back",
    "once it finishes",
    "once it completes",
    "once the build",
    "waiting for",
    "let it run",
    "kicked off",
    "i'll check on",
    "check back",
    "waiting on",
    "i'll wait for",
    "wait for the",
];

/// The model handed a step to the user and waits for them to report back
/// ("Let me know once you've done the DFU step and I'll check", "Run this
/// yourself: ..."). Continuing cannot do the user's part.
const USER_HANDOFF_MARKERS: &[&str] = &[
    "let me know once you",
    "let me know when you",
    "tell me when you",
    "run this yourself",
    "once you've done",
];

/// Verbs that say a started job ended: "when it finishes", "once the build
/// completes", "after the renamer merge lands", "when the monitor reports".
const COMPLETION_WORDS: &[&str] = &[
    "finish",
    "finishes",
    "complete",
    "completes",
    "land",
    "lands",
    "reports",
    "arrives",
    "returns",
];

/// True when the last sentence defers to a job's end: a "when"/"once"/"after"
/// plus a completion verb, as whole words.
fn last_sentence_awaits_completion(text: &str) -> bool {
    let last = last_sentence(text);
    let words: Vec<&str> = last.split(|c: char| !c.is_alphanumeric()).collect();
    words
        .iter()
        .any(|w| matches!(*w, "when" | "once" | "after"))
        && (words.iter().any(|w| COMPLETION_WORDS.contains(w))
            || last.contains("is ready")
            || last.contains("is done"))
}

fn has_wait_marker(text: &str) -> bool {
    WAIT_MARKERS
        .iter()
        .chain(USER_HANDOFF_MARKERS)
        .any(|m| text.contains(m))
}

/// True when the last sentence says the model is waiting on something it already
/// started, or on a step it handed to the user.
#[must_use]
pub fn assistant_is_waiting(text: &str) -> bool {
    let trimmed = text.trim_end();
    let window = lowercase_tail(trimmed, 240);
    let awaits_completion = last_sentence_awaits_completion(trimmed);
    if !has_wait_marker(&window) && !awaits_completion {
        return false;
    }
    // An action announced after the wait, or a `:` teeing one up, is a stall the
    // wait does not cover: "...running in the background. While it runs, I'll do
    // some static recon." / "Let me start it in the background and open it:".
    let last = last_sentence(trimmed);
    let announces_after_wait =
        last_sentence_announces_action(trimmed) && !has_wait_marker(&last) && !awaits_completion;
    !(announces_after_wait || ends_on_teed_up_colon(trimmed))
}

/// How aggressively to self-continue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ContinueMode {
    /// A session the user is driving by hand. A bare question ("want me to?",
    /// trailing "?") is treated as a real question for the user to answer, not a
    /// stall to drive through — in the corpus humans answered those 99.6% of the
    /// time. Only a strong signal continues: an announced-but-untaken action,
    /// queued tasks, or an output-truncated reply.
    #[default]
    Interactive,
    /// An autonomous / factory run with no user at the keyboard. Any stall —
    /// including a bare permission question — drives the next step. This is
    /// jfc's original behavior.
    Autonomous,
}

impl ContinueMode {
    /// The mode a `continueMode` setting names (`"interactive"` /
    /// `"autonomous"`, any case); `None` for anything else.
    #[must_use]
    pub fn from_setting(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "interactive" => Some(Self::Interactive),
            "autonomous" => Some(Self::Autonomous),
            _ => None,
        }
    }

    /// Whether `text` is a stall this mode drives through — the one place that
    /// maps a mode to its signal leaf. `Interactive` takes only the strong
    /// announced-but-untaken-action signal; `Autonomous` takes any stall,
    /// including a bare permission question.
    #[must_use]
    pub fn text_stalls(self, text: &str) -> bool {
        match self {
            Self::Interactive => assistant_announces_action(text),
            Self::Autonomous => assistant_text_stalls(text),
        }
    }
}

/// Why the agent is being pushed into another turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContinueReason {
    /// The reply hit the output-token limit mid-answer.
    OutputTruncated,
    /// The task list still has open work.
    TasksRemain { pending: usize, in_progress: usize },
    /// The reply ended by asking permission for the next step.
    Stalled,
}

impl ContinueReason {
    /// The message jfc injects as the next user turn.
    #[must_use]
    pub fn nudge(&self) -> String {
        match self {
            Self::OutputTruncated => {
                "Your previous response was cut off because it reached the maximum output \
                 length. Continue it from exactly where it stopped — do not repeat what you \
                 already wrote, and do not restart. Pick up mid-sentence if needed."
                    .to_string()
            }
            Self::TasksRemain {
                pending,
                in_progress,
            } => format!(
                "Continue the remaining work. There are {pending} pending and {in_progress} in-progress task(s) — \
                 work through them. Do NOT stop to ask permission for the next in-scope step; \
                 only pause for genuine forks (incompatible interpretations, irreversible actions, \
                 or missing external input). When the whole scope is done, verify (build/test/commit) \
                 and report."
            ),
            Self::Stalled => {
                "Continue — do the next step you just proposed instead of asking whether to. \
                 Only pause for genuine forks (incompatible interpretations, irreversible actions, \
                 or missing external input). When the full scope is done, verify and report."
                    .to_string()
            }
        }
    }
}

/// Everything [`decide`] reads at the end of a turn.
#[derive(Debug, Clone, Copy)]
pub struct TurnEnd<'a> {
    pub stop_reason: &'a StopReason,
    pub idle: TurnIdleness,
    /// Plan mode is read-only by contract: never auto-act.
    pub plan_mode: bool,
    /// Host switch (jfc: `JFC_AUTO_CONTINUE`, then `[continuation] auto_continue`).
    pub auto_continue: bool,
    pub pending_tasks: usize,
    pub in_progress_tasks: usize,
    /// Text of the last assistant message, or `None` when it made tool calls.
    pub last_assistant_text: Option<&'a str>,
    /// Consecutive self-continuations since the user last typed.
    pub self_continuation_count: u32,
    pub max_self_continuations: u32,
    /// How aggressively to continue (see [`ContinueMode`]).
    pub mode: ContinueMode,
}

/// Decide whether to self-continue. Same order of checks as jfc's
/// `maybe_self_continue`: stop reason, idleness, plan mode, the switch, a
/// reason to continue, then the cap.
#[must_use]
pub fn decide(turn: &TurnEnd<'_>) -> Option<ContinueReason> {
    if !should_self_continue_after_stop_reason(turn.stop_reason)
        || !turn_is_idle_for_self_continue(&turn.idle)
        || turn.plan_mode
        || !turn.auto_continue
    {
        return None;
    }
    // A surfaced provider error (Overloaded, accounts exhausted, content
    // filtering) is not a stall to drive through — resuming re-runs the failure.
    // The model correctly waiting on background work it already started is not a
    // stall either — continuing would interrupt the wait.
    if turn
        .last_assistant_text
        .is_some_and(|text| looks_like_provider_error(text) || assistant_is_waiting(text))
    {
        return None;
    }
    let output_truncated = matches!(turn.stop_reason, StopReason::MaxTokens);
    let tasks_remain = turn.pending_tasks > 0 || turn.in_progress_tasks > 0;
    // The stall signal depends on the mode. Interactive only drives through a
    // strong signal (an announced-but-untaken action); a bare permission
    // question is left for the user. Autonomous drives through any stall,
    // including a bare question (jfc's original behavior).
    let stalled = turn
        .last_assistant_text
        .is_some_and(|t| turn.mode.text_stalls(t));
    if !tasks_remain && !stalled && !output_truncated {
        return None;
    }
    if turn.self_continuation_count >= turn.max_self_continuations {
        return None;
    }
    Some(if output_truncated {
        ContinueReason::OutputTruncated
    } else if tasks_remain {
        ContinueReason::TasksRemain {
            pending: turn.pending_tasks,
            in_progress: turn.in_progress_tasks,
        }
    } else {
        ContinueReason::Stalled
    })
}
