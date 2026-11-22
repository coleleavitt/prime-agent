//! A session's watch: the pull request it is bound to, the looks it took,
//! whether the pass in flight armed its wake-up, and why it ended. Pure
//! state over an injected clock; the feature drives it from host requests
//! and run ends.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::pins::Pins;

/// What a watch is bound to: one pull request on github.com, its head and
/// base branches and the remotes that reach them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Binding {
    pub pr: u64,
    /// `owner/name`.
    pub repo: String,
    /// The code host (`github.com`).
    pub host: String,
    /// The user's login on it.
    pub login: String,
    /// The pull request's head branch (checked out here).
    pub head: String,
    /// Its base branch.
    pub base: String,
    /// The remote the head branch pushes to.
    pub remote: String,
    /// The remote that reaches the base branch.
    pub base_remote: String,
}

impl Binding {
    /// Parse the binding fields of a `ship.start` payload.
    ///
    /// # Errors
    ///
    /// A missing or malformed field, or a name a shell line could not
    /// carry verbatim.
    pub fn from_payload(data: &Value) -> anyhow::Result<Self> {
        let binding: Binding = serde_json::from_value(
            data.get("binding")
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("ship.start needs a binding"))?,
        )
        .map_err(|error| anyhow::anyhow!("ship.start binding: {error}"))?;
        for (field, value) in [
            ("repo", &binding.repo),
            ("host", &binding.host),
            ("login", &binding.login),
            ("head", &binding.head),
            ("base", &binding.base),
            ("remote", &binding.remote),
            ("baseRemote", &binding.base_remote),
        ] {
            let plain = !value.is_empty()
                && !value.starts_with('-')
                && value
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || "._-/".contains(ch));
            if !plain {
                anyhow::bail!("ship.start binding {field} {value:?} is not a plain name");
            }
        }
        Ok(binding)
    }

    /// The wake-up prompt a pass ends with: its first line is the
    /// `/steward --tend N` Claude Code arms; the second tells the model,
    /// which receives the fire verbatim, how to take the pass.
    #[must_use]
    pub fn wake_prompt(&self) -> String {
        format!(
            "{}\nA watch pass for pull request #{}: run `print(await ship.tend({}))` in the Python REPL and follow what it prints.",
            self.wake_line(),
            self.pr,
            self.pr
        )
    }

    /// The wake-up prompt's first line.
    #[must_use]
    pub fn wake_line(&self) -> String {
        format!("/steward --tend {}", self.pr)
    }
}

/// Why a watch ended (Claude Code's `tengu_ship_local_end` reasons that
/// apply here).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndReason {
    Merged,
    Closed,
    TimeLimit,
    MarkChanged,
    NoWakeup,
    ModelStop,
    TypedStop,
    NewStart,
    NewConversation,
    WakeupCancelled,
    ChainEnded,
    StartInterrupted,
    NoLooks,
    OtherBase,
    Unread,
    FlagOff,
    OtherCheckout,
}

impl EndReason {
    /// The telemetry spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            EndReason::Merged => "merged",
            EndReason::Closed => "closed",
            EndReason::TimeLimit => "time_limit",
            EndReason::MarkChanged => "mark_changed",
            EndReason::NoWakeup => "no_wakeup",
            EndReason::ModelStop => "model_stop",
            EndReason::TypedStop => "typed_stop",
            EndReason::NewStart => "new_start",
            EndReason::NewConversation => "new_conversation",
            EndReason::WakeupCancelled => "wakeup_cancelled",
            EndReason::ChainEnded => "chain_ended",
            EndReason::StartInterrupted => "start_interrupted",
            EndReason::NoLooks => "no_looks",
            EndReason::OtherBase => "other_base",
            EndReason::Unread => "unread",
            EndReason::FlagOff => "flag_off",
            EndReason::OtherCheckout => "other_checkout",
        }
    }

    /// Why, in the user's words (Claude Code's `zh`).
    #[must_use]
    pub fn told(self, pr: u64, max_days: u64) -> String {
        match self {
            EndReason::Merged => format!("pull request #{pr} was merged"),
            EndReason::Closed => format!("pull request #{pr} was closed"),
            EndReason::TimeLimit => format!("the watch reached its limit of {max_days} days"),
            EndReason::MarkChanged => "something the watch's commands depend on changed (git's configuration or hooks, gh's settings, the gh or git program, a shell start-up file, the project's agent settings or .mcp.json)".to_string(),
            EndReason::NoWakeup => "a pass ended without setting its next wake-up. A declined permission prompt, an error, an interrupted turn or a usage limit can do that".to_string(),
            EndReason::ModelStop => "the watch was stopped from a pass".to_string(),
            EndReason::TypedStop => "you stopped it".to_string(),
            EndReason::NewStart => "a new watch started".to_string(),
            EndReason::NewConversation => "the conversation changed".to_string(),
            EndReason::WakeupCancelled => {
                "its check-in was cancelled. Esc or Ctrl+C does that".to_string()
            }
            EndReason::ChainEnded => {
                "its check-ins were replaced. Starting a /loop or another wake-up does that"
                    .to_string()
            }
            EndReason::StartInterrupted => {
                "its start was interrupted. Type /steward again to start again".to_string()
            }
            EndReason::NoLooks => format!(
                "for {MAX_PASSES_WITHOUT_LOOK} passes in a row the watch's own looks between them could not tell whether anything had changed, so each pass cost a turn. Most likely a read by gh or git fails: `gh pr checks {pr}` and `git rev-parse HEAD` show which"
            ),
            EndReason::Unread => format!("pull request #{pr} could not be read four times in a row"),
            EndReason::FlagOff => "ship and watch was turned off".to_string(),
            EndReason::OtherCheckout => "the pull request's branch is no longer checked out here".to_string(),
            EndReason::OtherBase => "the pull request's base is no longer the branch it targeted when the watch started. Tell the user to type /steward again to have it watched as it stands now".to_string(),
        }
    }
}

/// What a look at the pull request saw (`tengu_ship_local_look`'s
/// `result`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LookResult {
    NotKnown,
    Unread,
    Ended,
    HeadMoved,
}

impl LookResult {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            LookResult::NotKnown => "not_known",
            LookResult::Unread => "unread",
            LookResult::Ended => "ended",
            LookResult::HeadMoved => "head_moved",
        }
    }
}

/// What a pass's own reading of the pull request reported (`ship.pass`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PassReport {
    /// `OPEN`, `MERGED` or `CLOSED`; `None` when `gh` could not read it.
    pub state: Option<String>,
    /// The pull request's head commit.
    pub head_sha: Option<String>,
    /// The branch checked out here.
    pub branch: Option<String>,
    /// The branch the pull request targets now (`baseRefName`).
    pub base: Option<String>,
    /// How many comparisons the background look has made so far (the
    /// count it keeps in the watch's looks file); `None` when it has made
    /// none or the file cannot be read. Filled by the host, never from the
    /// pass's payload.
    pub background_looks: Option<u64>,
}

impl PassReport {
    #[must_use]
    pub fn from_payload(data: &Value) -> Self {
        let text = |key: &str| {
            data.get(key)
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .map(str::to_string)
        };
        Self {
            state: text("state").map(|state| state.to_ascii_uppercase()),
            head_sha: text("headSha"),
            branch: text("branch"),
            base: text("base"),
            background_looks: None,
        }
    }
}

/// How many unreadable looks in a row end a watch.
pub const MAX_UNREAD_LOOKS: u32 = 4;
/// How many passes in a row without a background comparison between them
/// end a watch (Claude Code's `no_looks`).
pub const MAX_PASSES_WITHOUT_LOOK: u32 = 8;
/// How many base merges one watch makes before the next is the user's.
pub const MAX_BASE_MERGES: u32 = 2;

/// Whether a watch counts its background look's comparisons (it has a
/// looks file to read them from), and the count it saw at the last pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackgroundLooks {
    Uncounted,
    Counted(Option<u64>),
}

/// One session's watch.
#[derive(Debug, Clone)]
pub struct Watch {
    pub binding: Binding,
    /// `/ship` (it reviewed first) rather than `/steward`.
    pub reviews: bool,
    pub started_ms: u64,
    /// Looks taken (passes and the start).
    pub looks: u32,
    /// When the last look happened.
    pub last_look_ms: u64,
    pub last_head: Option<String>,
    pub unread_streak: u32,
    /// The background look's comparison count at the last pass, when the
    /// watch counts them.
    pub background_looks: BackgroundLooks,
    /// Passes in a row with no background comparison since the one before.
    pub passes_without_look: u32,
    pub base_merges: u32,
    /// The current run took a pass (`ship.start` or `ship.pass`).
    pub pass_in_run: bool,
    /// The current pass armed its wake-up.
    pub wakeup_armed: bool,
    pub pins: Pins,
    /// Why it ended; the next pass is told, then the watch is gone.
    pub ended: Option<EndReason>,
}

/// What a pass found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Look {
    pub result: LookResult,
    pub count: u32,
    pub wait_ms: u64,
    /// The watch ended at this look.
    pub ended: Option<EndReason>,
}

impl Watch {
    #[must_use]
    pub fn new(binding: Binding, reviews: bool, pins: Pins, now_ms: u64) -> Self {
        Self {
            binding,
            reviews,
            started_ms: now_ms,
            looks: 1,
            last_look_ms: now_ms,
            last_head: None,
            unread_streak: 0,
            background_looks: BackgroundLooks::Uncounted,
            passes_without_look: 0,
            base_merges: 0,
            pass_in_run: true,
            wakeup_armed: false,
            pins,
            ended: None,
        }
    }

    /// The run the watch started in is still going and has not armed its
    /// check-in: an interrupt now interrupts the start.
    #[must_use]
    pub fn starting(&self) -> bool {
        self.looks == 1 && self.pass_in_run && !self.wakeup_armed
    }

    /// Whether the watch still holds (not ended).
    #[must_use]
    pub fn on(&self) -> bool {
        self.ended.is_none()
    }

    /// End the watch (the first reason stays); `true` when this ended it.
    pub fn end(&mut self, reason: EndReason) -> bool {
        if self.ended.is_some() {
            return false;
        }
        self.ended = Some(reason);
        true
    }

    /// Take one pass's look at `now_ms`: the background look's comparisons
    /// since the last pass, the age limit, the pins (`pins_now`), the
    /// checkout, the pull request's state and head. A look that finds the
    /// watch over says why; the caller ends it.
    pub fn look(
        &mut self,
        report: &PassReport,
        pins_now: &Pins,
        max_age_ms: u64,
        now_ms: u64,
    ) -> Look {
        self.looks = self.looks.saturating_add(1);
        let wait_ms = now_ms.saturating_sub(self.last_look_ms);
        self.last_look_ms = now_ms;
        self.pass_in_run = true;
        self.wakeup_armed = false;
        if let BackgroundLooks::Counted(last) = self.background_looks {
            if report.background_looks.is_some() && report.background_looks != last {
                self.passes_without_look = 0;
                self.background_looks = BackgroundLooks::Counted(report.background_looks);
            } else {
                self.passes_without_look = self.passes_without_look.saturating_add(1);
            }
        }
        let mut result = LookResult::NotKnown;
        let reason = if self.passes_without_look >= MAX_PASSES_WITHOUT_LOOK {
            Some(EndReason::NoLooks)
        } else if now_ms.saturating_sub(self.started_ms) >= max_age_ms {
            Some(EndReason::TimeLimit)
        } else if self.pins.changed(pins_now).is_some() {
            Some(EndReason::MarkChanged)
        } else if report
            .branch
            .as_ref()
            .is_some_and(|branch| *branch != self.binding.head)
        {
            Some(EndReason::OtherCheckout)
        } else {
            match report.state.as_deref() {
                Some("MERGED") => Some(EndReason::Merged),
                Some("CLOSED") => Some(EndReason::Closed),
                Some(_)
                    if report
                        .base
                        .as_ref()
                        .is_some_and(|base| *base != self.binding.base) =>
                {
                    self.unread_streak = 0;
                    Some(EndReason::OtherBase)
                }
                Some(_) => {
                    self.unread_streak = 0;
                    if let Some(head) = &report.head_sha {
                        if self.last_head.as_ref().is_some_and(|last| last != head) {
                            result = LookResult::HeadMoved;
                        }
                        self.last_head = Some(head.clone());
                    }
                    None
                }
                None => {
                    result = LookResult::Unread;
                    self.unread_streak += 1;
                    (self.unread_streak >= MAX_UNREAD_LOOKS).then_some(EndReason::Unread)
                }
            }
        };
        if reason.is_some() {
            result = LookResult::Ended;
        }
        Look {
            result,
            count: self.looks,
            wait_ms,
            ended: reason,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn binding() -> Binding {
        Binding {
            pr: 12,
            repo: "octo/widgets".to_string(),
            host: "github.com".to_string(),
            login: "octocat".to_string(),
            head: "feature".to_string(),
            base: "main".to_string(),
            remote: "origin".to_string(),
            base_remote: "origin".to_string(),
        }
    }

    fn open(head: &str) -> PassReport {
        PassReport {
            state: Some("OPEN".to_string()),
            head_sha: Some(head.to_string()),
            branch: Some("feature".to_string()),
            base: Some("main".to_string()),
            background_looks: None,
        }
    }

    #[test]
    fn looks_report_moves_and_end_the_watch_on_merge_age_and_unread() {
        let pins = Pins::default();
        let day = 24 * 3600 * 1000;
        let mut watch = Watch::new(binding(), true, pins.clone(), 0);
        let looks: Vec<_> = [
            watch.look(&open("a"), &pins, 7 * day, 1000),
            watch.look(&open("a"), &pins, 7 * day, 3000),
            watch.look(&open("b"), &pins, 7 * day, 6000),
            watch.look(&PassReport::default(), &pins, 7 * day, 7000),
        ]
        .into_iter()
        .map(|look| (look.result, look.count, look.wait_ms, look.ended))
        .collect();
        assert_eq!(
            looks,
            vec![
                (LookResult::NotKnown, 2, 1000, None),
                (LookResult::NotKnown, 3, 2000, None),
                (LookResult::HeadMoved, 4, 3000, None),
                (LookResult::Unread, 5, 1000, None),
            ]
        );
        let mut aged = Watch::new(binding(), false, pins.clone(), 0);
        assert_eq!(
            aged.look(&open("a"), &pins, 7 * day, 7 * day).ended,
            Some(EndReason::TimeLimit)
        );
        let mut merged = Watch::new(binding(), false, pins.clone(), 0);
        let mut report = open("a");
        report.state = Some("MERGED".to_string());
        assert_eq!(
            merged.look(&report, &pins, 7 * day, 1).ended,
            Some(EndReason::Merged)
        );
        let mut unread = Watch::new(binding(), false, pins.clone(), 0);
        let ends: Vec<_> = (0..4)
            .map(|n| unread.look(&PassReport::default(), &pins, 7 * day, n).ended)
            .collect();
        assert_eq!(ends, vec![None, None, None, Some(EndReason::Unread)]);
    }

    #[test]
    fn eight_passes_without_a_background_comparison_end_the_watch() {
        let pins = Pins::default();
        let day = 24 * 3600 * 1000;
        let mut watch = Watch::new(binding(), false, pins.clone(), 0);
        watch.background_looks = BackgroundLooks::Counted(None);
        let with_looks = |count: Option<u64>| PassReport {
            background_looks: count,
            ..open("a")
        };
        // The poller compared before the first pass, then twice more; a
        // stalled count is no comparison.
        let mut ends: Vec<_> = [Some(1), Some(1), Some(3)]
            .into_iter()
            .map(|count| watch.look(&with_looks(count), &pins, 7 * day, 1).ended)
            .collect();
        assert_eq!(watch.passes_without_look, 0);
        ends.extend((0..8).map(|_| watch.look(&with_looks(Some(3)), &pins, 7 * day, 2).ended));
        assert_eq!(
            ends,
            [vec![None; 10], vec![Some(EndReason::NoLooks)]].concat()
        );
        // A watch with no looks file does not count.
        let mut uncounted = Watch::new(binding(), false, pins.clone(), 0);
        let ends: Vec<_> = (0..10)
            .map(|_| uncounted.look(&open("a"), &pins, 7 * day, 1).ended)
            .collect();
        assert_eq!(ends, vec![None; 10]);
    }

    #[test]
    fn a_binding_refuses_names_a_shell_line_cannot_carry() {
        let mut payload =
            serde_json::json!({ "binding": serde_json::to_value(binding()).unwrap() });
        assert_eq!(Binding::from_payload(&payload).unwrap(), binding());
        payload["binding"]["head"] = Value::from("feature; rm -rf ~");
        assert!(Binding::from_payload(&payload).is_err());
        payload["binding"]["head"] = Value::from("--force");
        assert!(Binding::from_payload(&payload).is_err());
    }
}
