//! `prime-agent learning lessons [--json]`: run the lessons pass and say what
//! it wrote.

use super::{LessonEnv, LessonReport, consolidate_lessons};
use crate::command::{
    LearningCommandIo,
    LearningCommandOutcome,
    LearningOutcome,
    LearningRunReport,
    LearningSubcommand,
};
use crate::issues::command::IssueCommandContext;

fn outcome(ok: bool) -> LearningCommandOutcome {
    LearningCommandOutcome {
        exit_code: i32::from(!ok),
        report: Some(LearningRunReport {
            subcommand: LearningSubcommand::Lessons,
            outcome: if ok {
                LearningOutcome::Reported
            } else {
                LearningOutcome::Failed
            },
            days: 0,
            sealed: 0,
            backfill: false,
        }),
    }
}

fn section(io: &mut dyn LearningCommandIo, title: &str, lines: &[String]) {
    if !lines.is_empty() {
        io.stdout(title);
        for line in lines {
            io.stdout(&format!("  {line}"));
        }
    }
}

/// The report as the command prints it.
fn print_report(io: &mut dyn LearningCommandIo, report: &LessonReport) {
    if report.is_empty() && report.errors.is_empty() {
        io.stdout(
            "No new lessons: nothing fixed in 2 or more sessions is missing from its destination.",
        );
    }
    section(
        io,
        "Project facts written (prime-agent and Claude Code memory):",
        &report.facts,
    );
    section(io, "Companion skill lines written:", &report.skill);
    section(
        io,
        "Pushed out of the companion skill by its 25-line cap:",
        &report.dropped,
    );
    section(
        io,
        "Draft rules stored (they only remind until they prove themselves):",
        &report.rules,
    );
    let proposed: Vec<String> = report
        .proposed
        .iter()
        .map(|id| format!("{id}  (prime-agent proposals show {id})"))
        .collect();
    section(io, "Proposed to your skill:", &proposed);
    section(io, "Already in your skill (not written):", &report.covered);
    section(io, "Problems:", &report.errors);
}

/// Run `learning lessons [--json]`.
pub fn run_lessons(
    args: &[String],
    context: &IssueCommandContext,
    io: &mut dyn LearningCommandIo,
) -> LearningCommandOutcome {
    let mut json = false;
    for arg in args {
        match arg.as_str() {
            "--json" => json = true,
            other => {
                io.stderr(&format!("Error: unknown option {other}"));
                io.stderr("Usage: prime-agent learning lessons [--json]");
                return outcome(false);
            }
        }
    }
    let env = LessonEnv::from_environment(&context.agent_dir, context.project_memory);
    let now = pa_ledger::iso_from_millis(io.now());
    let report = match consolidate_lessons(&env, &now) {
        Ok(report) => report,
        Err(error) => {
            io.stderr(&format!("Error: the lessons pass could not run: {error}"));
            return outcome(false);
        }
    };
    if json {
        io.stdout(&serde_json::to_string_pretty(&report).unwrap_or_default());
    } else {
        print_report(io, &report);
    }
    outcome(report.errors.is_empty())
}
