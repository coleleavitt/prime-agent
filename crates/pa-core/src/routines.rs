//! Routines: prompts that run on a schedule as fresh headless sessions,
//! optionally as a teammate (`prime-agent -p PROMPT --agent NAME`), with
//! their output kept for the user. The daemon starts a run when one is due
//! (`prime-agent routines run-due` does the same from a system timer).
//!
//! Guardrails: a schedule may fire at most every [`MIN_INTERVAL_MINUTES`]
//! minutes; a missed run fires once, never as a backlog; a routine whose
//! results nobody read for [`UNREAD_PAUSE_DAYS`] days pauses itself. A
//! routine can deliver only when it found something (the session answers
//! [`NOTHING`] otherwise), skip the user's quiet hours, and raise a desktop
//! notification. Check-ins and the morning brief are routines like that.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::Timelike as _;
use serde::{Deserialize, Serialize};

use crate::cron::tasks::expr::{self, SystemZone};

/// The routine book inside the agent directory.
pub const ROUTINES_FILE: &str = "routines.json";
/// Where run outputs are kept: `<agent dir>/routines/<name>/<stamp>.md`.
pub const ROUTINES_DIR: &str = "routines";
/// The shortest allowed gap between two runs.
pub const MIN_INTERVAL_MINUTES: i64 = 5;
/// Unread results this old pause the routine.
pub const UNREAD_PAUSE_DAYS: i64 = 7;
/// What a session answers when an only-if-found routine found nothing.
pub const NOTHING: &str = "NOTHING";
/// How the pause reason of a routine nobody read begins.
pub const UNREAD_PAUSE: &str = "nobody read its results";
/// A run that takes longer is stopped.
const RUN_TIMEOUT: Duration = Duration::from_mins(30);
const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// When a routine tells the user.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Delivery {
    /// Every run's output is kept for the user.
    #[default]
    Always,
    /// Only a run that found something; the session answers `NOTHING`
    /// otherwise.
    OnlyIfFound,
}

/// One routine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Routine {
    pub name: String,
    pub prompt: String,
    /// A prime-agent subcommand to run instead of a model session (its
    /// arguments, e.g. `["learning", "consolidate"]`); `prompt` is then only
    /// a description. No model is called, so it costs nothing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    /// Five-field cron expression, local time.
    pub cron: String,
    /// The teammate it runs as (`--agent`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub teammate: Option<String>,
    /// The model it runs on (`--model`); the user's default when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The reasoning level (`--thinking`); the user's default when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    /// The directory the session runs in.
    pub cwd: PathBuf,
    /// Why it is paused; `None` while active.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused: Option<String>,
    #[serde(default)]
    pub delivery: Delivery,
    /// Raise a desktop notification when it delivers.
    #[serde(default)]
    pub notify: bool,
    /// Skip runs that fall in the quiet hours.
    #[serde(default)]
    pub quiet: bool,
    pub created_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_run_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_exit: Option<i32>,
    #[serde(default)]
    pub runs: u64,
    /// Output files the user has not read yet.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unread: Vec<PathBuf>,
    /// When the user last read its results.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_read_ms: Option<i64>,
}

/// Quiet hours, local minutes of the day; `start` may be after `end`
/// (overnight).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuietHours {
    pub start: u32,
    pub end: u32,
}

impl QuietHours {
    /// Parse `HH:MM-HH:MM`.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let (start, end) = text.split_once('-')?;
        Some(Self {
            start: parse_clock(start)?,
            end: parse_clock(end)?,
        })
    }

    /// Whether local minute-of-day `minute` falls inside.
    #[must_use]
    pub fn contains(self, minute: u32) -> bool {
        if self.start <= self.end {
            (self.start..self.end).contains(&minute)
        } else {
            minute >= self.start || minute < self.end
        }
    }

    #[must_use]
    pub fn label(self) -> String {
        format!("{}-{}", clock(self.start), clock(self.end))
    }
}

/// `HH:MM` as minutes of the day.
#[must_use]
pub fn parse_clock(text: &str) -> Option<u32> {
    let (hour, minute) = text.trim().split_once(':')?;
    let (hour, minute): (u32, u32) = (hour.parse().ok()?, minute.parse().ok()?);
    (hour < 24 && minute < 60).then_some(hour * 60 + minute)
}

fn clock(minute: u32) -> String {
    format!("{:02}:{:02}", minute / 60, minute % 60)
}

/// Every routine and the quiet hours.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutineBook {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_hours: Option<QuietHours>,
    #[serde(default)]
    pub routines: Vec<Routine>,
}

#[must_use]
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
        })
}

impl RoutineBook {
    #[must_use]
    pub fn load(agent_dir: &Path) -> Self {
        std::fs::read_to_string(agent_dir.join(ROUTINES_FILE))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    /// Write the book atomically.
    ///
    /// # Errors
    ///
    /// The file cannot be written.
    pub fn save(&self, agent_dir: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(agent_dir)?;
        let path = agent_dir.join(ROUTINES_FILE);
        let staged = path.with_extension("json.saving");
        std::fs::write(
            &staged,
            serde_json::to_string_pretty(self).map_err(std::io::Error::other)?,
        )?;
        std::fs::rename(&staged, &path)
    }

    #[must_use]
    pub fn get(&self, name: &str) -> Option<&Routine> {
        self.routines.iter().find(|routine| routine.name == name)
    }

    pub fn get_mut(&mut self, name: &str) -> Option<&mut Routine> {
        self.routines
            .iter_mut()
            .find(|routine| routine.name == name)
    }

    /// Whether any active routine is due at `now`.
    #[must_use]
    pub fn any_due(&self, now: i64) -> bool {
        self.routines.iter().any(|routine| {
            routine.paused.is_none() && routine.next_run_ms.is_some_and(|next| next <= now)
        })
    }

    fn in_quiet_hours(&self, now: i64) -> bool {
        self.quiet_hours.is_some_and(|quiet| {
            let local = SystemZone::system().local(now);
            quiet.contains(local.hour() * 60 + local.minute())
        })
    }
}

/// Check a schedule: a valid expression whose runs are at least
/// [`MIN_INTERVAL_MINUTES`] apart. Returns the next run after `now`.
///
/// # Errors
///
/// What is wrong with the expression.
pub fn check_schedule(cron: &str, now: i64) -> Result<i64, String> {
    let zone = SystemZone::system();
    let first = expr::next_fire(cron, now, &zone)
        .ok_or_else(|| format!("{cron:?} is not a five-field cron schedule that ever runs"))?;
    let mut previous = first;
    for _ in 0..24 {
        let Some(next) = expr::next_fire(cron, previous, &zone) else {
            break;
        };
        if next - previous < MIN_INTERVAL_MINUTES * 60 * 1000 {
            return Err(format!(
                "{cron:?} runs more often than every {MIN_INTERVAL_MINUTES} minutes"
            ));
        }
        previous = next;
    }
    Ok(first)
}

/// Whether a routine pauses itself: it has unread results and nobody read
/// any for [`UNREAD_PAUSE_DAYS`] days.
#[must_use]
pub fn unread_too_long(routine: &Routine, now: i64) -> bool {
    !routine.unread.is_empty()
        && now - routine.last_read_ms.unwrap_or(routine.created_ms) > UNREAD_PAUSE_DAYS * DAY_MS
}

/// The routines waiting on the user: results not read yet, or paused
/// because nobody read them.
pub fn awaiting_user(book: &RoutineBook) -> impl Iterator<Item = &Routine> {
    book.routines.iter().filter(|routine| {
        !routine.unread.is_empty()
            || routine
                .paused
                .as_deref()
                .is_some_and(|why| why.starts_with(UNREAD_PAUSE))
    })
}

/// The prompt a run sends.
#[must_use]
pub fn run_prompt(routine: &Routine) -> String {
    match routine.delivery {
        Delivery::Always => routine.prompt.clone(),
        Delivery::OnlyIfFound => format!(
            "{}\n\nIf nothing needs the user's attention, reply with exactly {NOTHING} and nothing else.",
            routine.prompt.trim()
        ),
    }
}

/// What one run produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOutcome {
    pub exit: i32,
    /// The kept output file; `None` when it found nothing to deliver.
    pub output: Option<PathBuf>,
    /// The output text (stdout).
    pub text: String,
}

/// Run `routine` now with `exe` (this binary) and keep its output.
///
/// # Errors
///
/// The session could not start, or the output could not be written.
pub async fn run(agent_dir: &Path, exe: &Path, routine: &Routine) -> anyhow::Result<RunOutcome> {
    let mut command = tokio::process::Command::new(exe);
    command
        .current_dir(&routine.cwd)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    if routine.command.is_empty() {
        // The result is kept in the routine's own output file, so the run
        // leaves no saved session behind.
        command
            .arg("-p")
            .arg(run_prompt(routine))
            .arg("--no-session");
        if let Some(teammate) = &routine.teammate {
            command.arg("--agent").arg(teammate);
        }
        if let Some(model) = &routine.model {
            command.arg("--model").arg(model);
        }
        if let Some(thinking) = &routine.thinking {
            command.arg("--thinking").arg(thinking);
        }
    } else {
        command.args(&routine.command);
    }
    let output = tokio::time::timeout(RUN_TIMEOUT, command.output())
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "the run took longer than {} minutes",
                RUN_TIMEOUT.as_secs() / 60
            )
        })??;
    let exit = output.status.code().unwrap_or(-1);
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let nothing = exit == 0
        && routine.delivery == Delivery::OnlyIfFound
        && text.trim_matches(['.', ' ']) == NOTHING;
    if nothing {
        return Ok(RunOutcome {
            exit,
            output: None,
            text,
        });
    }
    let stamp = crate::session::manager::format_iso_now().replace(':', "-");
    let dir = agent_dir
        .join(ROUTINES_DIR)
        .join(crate::definitions::file_stem(&routine.name));
    std::fs::create_dir_all(&dir)?;
    let file = dir.join(format!("{stamp}.md"));
    let mut body = format!(
        "# {} — {}\n\n{text}\n",
        routine.name,
        crate::session::manager::format_iso_now()
    );
    if exit != 0 {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let tail: Vec<&str> = stderr.lines().rev().take(20).collect();
        let _ = write!(
            body,
            "\n(exit {exit})\n```\n{}\n```\n",
            tail.into_iter().rev().collect::<Vec<_>>().join("\n")
        );
    }
    std::fs::write(&file, body)?;
    Ok(RunOutcome {
        exit,
        output: Some(file),
        text,
    })
}

/// Raise a desktop notification (best effort).
pub fn notify(title: &str, text: &str) {
    let summary: String = text.chars().take(240).collect();
    let _ = std::process::Command::new("notify-send")
        .arg("--app-name=prime-agent")
        .arg(title)
        .arg(summary)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

/// Record a finished run on the routine.
pub fn record(routine: &mut Routine, now: i64, outcome: &RunOutcome) {
    routine.last_run_ms = Some(now);
    routine.last_exit = Some(outcome.exit);
    routine.runs += 1;
    if let Some(output) = &outcome.output {
        routine.unread.push(output.clone());
    }
}

/// Mark `routine`'s results read.
pub fn mark_read(routine: &mut Routine, now: i64) {
    routine.unread.clear();
    routine.last_read_ms = Some(now);
}

/// A lock so two runners never start the same runs: `<agent dir>/routines.lock`,
/// taken while due runs are claimed; a lock older than an hour is stale.
struct Lock(PathBuf);

impl Lock {
    fn take(agent_dir: &Path) -> Option<Self> {
        let path = agent_dir.join("routines.lock");
        let stale = std::fs::metadata(&path)
            .and_then(|meta| meta.modified())
            .is_ok_and(|modified| {
                modified
                    .elapsed()
                    .is_ok_and(|age| age > Duration::from_secs(3600))
            });
        if stale {
            let _ = std::fs::remove_file(&path);
        }
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .ok()
            .map(|_| Self(path))
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// What a `run-due` pass did, per routine name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DuePass {
    pub ran: Vec<(String, RunOutcome)>,
    pub paused: Vec<String>,
    pub quiet: Vec<String>,
    pub failed: Vec<(String, String)>,
}

/// Run every due routine once. Due runs are claimed (their next run moved
/// on) before any starts, so a second runner finds nothing to do; a run
/// missed while the machine was off fires once.
///
/// # Errors
///
/// The book cannot be written.
pub async fn run_due(agent_dir: &Path, exe: &Path) -> anyhow::Result<DuePass> {
    let Some(_lock) = Lock::take(agent_dir) else {
        return Ok(DuePass::default());
    };
    let now = now_ms();
    let zone = SystemZone::system();
    let mut book = RoutineBook::load(agent_dir);
    let quiet_now = book.in_quiet_hours(now);
    let mut pass = DuePass::default();
    let mut due: Vec<Routine> = Vec::new();
    for routine in &mut book.routines {
        if routine.paused.is_some() || routine.next_run_ms.is_none_or(|next| next > now) {
            continue;
        }
        routine.next_run_ms = expr::next_fire(&routine.cron, now, &zone);
        if unread_too_long(routine, now) {
            routine.paused = Some(format!(
                "{UNREAD_PAUSE} for {UNREAD_PAUSE_DAYS} days; read them with `prime-agent routines log {}`, then resume it",
                routine.name
            ));
            pass.paused.push(routine.name.clone());
            continue;
        }
        if routine.quiet && quiet_now {
            pass.quiet.push(routine.name.clone());
            continue;
        }
        due.push(routine.clone());
    }
    book.save(agent_dir)?;
    for routine in due {
        match run(agent_dir, exe, &routine).await {
            Ok(outcome) => {
                let mut book = RoutineBook::load(agent_dir);
                if let Some(stored) = book.get_mut(&routine.name) {
                    record(stored, now_ms(), &outcome);
                }
                book.save(agent_dir)?;
                if routine.notify && outcome.output.is_some() {
                    notify(&format!("prime-agent: {}", routine.name), &outcome.text);
                }
                pass.ran.push((routine.name.clone(), outcome));
            }
            Err(error) => pass.failed.push((routine.name.clone(), error.to_string())),
        }
    }
    Ok(pass)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn routine(name: &str, cron: &str, now: i64) -> Routine {
        Routine {
            name: name.to_string(),
            prompt: "Say hi".to_string(),
            command: Vec::new(),
            cron: cron.to_string(),
            teammate: None,
            model: None,
            thinking: None,
            cwd: std::env::temp_dir(),
            paused: None,
            delivery: Delivery::Always,
            notify: false,
            quiet: false,
            created_ms: now,
            next_run_ms: Some(now - 1),
            last_run_ms: None,
            last_exit: None,
            runs: 0,
            unread: Vec::new(),
            last_read_ms: None,
        }
    }

    #[test]
    fn schedules_must_be_valid_and_not_too_frequent() {
        let now = now_ms();
        assert!(check_schedule("0 9 * * 1-5", now).is_ok());
        assert!(check_schedule("*/10 * * * *", now).is_ok());
        assert!(
            check_schedule("* * * * *", now)
                .unwrap_err()
                .contains("more often")
        );
        assert!(check_schedule("not cron", now).is_err());
    }

    #[test]
    fn quiet_hours_wrap_midnight() {
        let quiet = QuietHours::parse("22:00-07:30").unwrap();
        assert!(quiet.contains(23 * 60) && quiet.contains(60) && !quiet.contains(8 * 60));
        let day = QuietHours::parse("12:00-13:00").unwrap();
        assert!(day.contains(12 * 60 + 30) && !day.contains(13 * 60));
        assert!(QuietHours::parse("25:00-07:00").is_none());
    }

    #[test]
    fn unread_results_pause_after_a_week() {
        let now = now_ms();
        let mut routine = routine("r", "0 9 * * *", now - 8 * DAY_MS);
        assert!(!unread_too_long(&routine, now));
        routine.unread.push(PathBuf::from("/x.md"));
        assert!(unread_too_long(&routine, now));
        mark_read(&mut routine, now);
        assert!(!unread_too_long(&routine, now));
    }

    #[test]
    fn unread_results_and_unread_pauses_wait_on_the_user() {
        let now = now_ms();
        let mut unread = routine("unread", "0 9 * * *", now);
        unread.unread.push(PathBuf::from("/x.md"));
        let mut paused = routine("paused", "0 9 * * *", now);
        paused.paused = Some(format!("{UNREAD_PAUSE} for 7 days"));
        let mut by_hand = routine("by-hand", "0 9 * * *", now);
        by_hand.paused = Some("paused by hand".to_string());
        let book = RoutineBook {
            quiet_hours: None,
            routines: vec![unread, paused, by_hand, routine("quiet", "0 9 * * *", now)],
        };
        let names: Vec<&str> = awaiting_user(&book).map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["unread", "paused"]);
    }

    #[test]
    fn only_if_found_asks_for_nothing() {
        let mut routine = routine("r", "0 9 * * *", 0);
        routine.delivery = Delivery::OnlyIfFound;
        assert!(run_prompt(&routine).ends_with("reply with exactly NOTHING and nothing else."));
    }

    #[tokio::test]
    async fn a_command_routine_runs_the_subcommand_and_no_session() {
        let dir = tempfile::tempdir().unwrap();
        let agent = dir.path().join("agent");
        // A stand-in binary that echoes its arguments.
        let exe = dir.path().join("fake-agent");
        std::fs::write(&exe, "#!/bin/sh\necho \"args: $*\"\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut learning = routine("learning", "13 3 * * *", now_ms());
        learning.command = vec!["learning".to_string(), "consolidate".to_string()];
        learning.model = Some("not-passed".to_string());
        let outcome = run(&agent, &exe, &learning).await.unwrap();
        assert_eq!(outcome.text, "args: learning consolidate");
    }

    #[tokio::test]
    async fn a_due_run_is_claimed_recorded_and_a_found_nothing_run_keeps_no_output() {
        let dir = tempfile::tempdir().unwrap();
        let agent = dir.path().join("agent");
        let now = now_ms();
        // A stand-in binary: prints the -p prompt's first word, or NOTHING.
        let exe = dir.path().join("fake-agent");
        std::fs::write(
            &exe,
            "#!/bin/sh\ncase \"$2\" in *NOTHING*) echo NOTHING;; *) echo \"ran: $2\";; esac\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut quiet = routine("checkin", "0 * * * *", now);
        quiet.delivery = Delivery::OnlyIfFound;
        let book = RoutineBook {
            quiet_hours: None,
            routines: vec![routine("brief", "0 8 * * *", now), quiet, {
                let mut paused = routine("paused", "0 8 * * *", now);
                paused.paused = Some("by hand".to_string());
                paused
            }],
        };
        book.save(&agent).unwrap();

        let pass = run_due(&agent, &exe).await.unwrap();
        let ran: Vec<&str> = pass.ran.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(ran, vec!["brief", "checkin"]);
        let book = RoutineBook::load(&agent);
        let brief = book.get("brief").unwrap();
        assert_eq!(brief.runs, 1);
        assert_eq!(brief.unread.len(), 1);
        assert!(
            std::fs::read_to_string(&brief.unread[0])
                .unwrap()
                .contains("ran: Say hi")
        );
        assert!(
            brief.next_run_ms.unwrap() > now,
            "claimed: the next run moved on"
        );
        let checkin = book.get("checkin").unwrap();
        assert_eq!(
            (checkin.runs, checkin.unread.len()),
            (1, 0),
            "found nothing: nothing to read"
        );
        assert_eq!(book.get("paused").unwrap().runs, 0);

        let again = run_due(&agent, &exe).await.unwrap();
        assert!(again.ran.is_empty(), "nothing is due twice");
    }
}
