//! `prime-agent proposals`: review the changes Claude proposed to your
//! skills and teammates — list them, see one as a diff, accept or reject
//! it. A proposal waits 14 days, then expires.

use std::path::Path;

use pa_core::definitions::{DefinitionKind, diff, proposals};

/// The command's exit code.
pub(crate) fn run(args: &[String], agent_dir: &Path) -> i32 {
    let args = &args[1..];
    let force = args.iter().any(|arg| arg == "--force");
    let positional: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .filter(|arg| *arg != "--force")
        .collect();
    let subcommand = positional.first().copied().unwrap_or("list");
    let id = positional.get(1).copied();
    match (subcommand, id) {
        ("list", _) => list(agent_dir),
        ("show", Some(id)) => show(agent_dir, id),
        ("accept", Some(id)) => match proposals::accept(agent_dir, id, force) {
            Ok(saved) => {
                println!("accepted {id}: saved as version {}", saved.version);
                0
            }
            Err(message) => {
                eprintln!("{message}");
                1
            }
        },
        ("reject", Some(id)) => match proposals::reject(agent_dir, id) {
            Ok(()) => {
                println!("rejected {id}; nothing was changed");
                0
            }
            Err(message) => {
                eprintln!("{message}");
                1
            }
        },
        ("show" | "accept" | "reject", None) => usage(&format!("{subcommand} needs a proposal id")),
        ("help" | "--help" | "-h", _) => {
            print_help();
            0
        }
        (other, _) => usage(&format!("unknown subcommand {other:?}")),
    }
}

fn kind_label(kind: DefinitionKind) -> &'static str {
    match kind {
        DefinitionKind::Skill => "skill",
        DefinitionKind::Teammate => "teammate",
        DefinitionKind::Rule => "rule",
    }
}

fn list(agent_dir: &Path) -> i32 {
    let pending = proposals::list(agent_dir);
    if pending.is_empty() {
        println!("no proposals waiting");
        return 0;
    }
    for proposal in &pending {
        let what = if proposal.base_text.is_some() {
            "update"
        } else {
            "new"
        };
        let stale = if proposals::is_stale(proposal) {
            "  (file changed since)"
        } else {
            ""
        };
        let reason = proposal.reason.as_deref().map_or(String::new(), |reason| {
            format!(" — {}", crate::definitions_cli::one_line(reason, 70))
        });
        println!(
            "{:<34} {:<8} {:<6} {}{reason}{stale}",
            proposal.id,
            kind_label(proposal.kind),
            what,
            proposal.name
        );
    }
    println!("\nprime-agent proposals show ID   to see one; accept ID / reject ID to answer it");
    0
}

fn show(agent_dir: &Path, id: &str) -> i32 {
    let Some(proposal) = proposals::get(agent_dir, id) else {
        eprintln!("no pending proposal {id}");
        return 1;
    };
    println!(
        "{} {} ({})",
        kind_label(proposal.kind),
        proposal.name,
        proposal.path.display()
    );
    println!("proposed by {} at {}", proposal.source, proposal.created_at);
    if let Some(reason) = &proposal.reason {
        println!("why: {reason}");
    }
    if proposals::is_stale(&proposal) {
        println!(
            "note: the file changed after this was proposed; accepting needs --force and replaces that change"
        );
    }
    println!();
    match &proposal.base_text {
        Some(base) => print!("{}", diff::unified(base, &proposal.text, 3)),
        None => print!("{}", proposal.text),
    }
    0
}

fn usage(message: &str) -> i32 {
    eprintln!(
        "{message}
"
    );
    print_help();
    2
}

fn print_help() {
    println!(
        "usage: prime-agent proposals [list|show|accept|reject] [ID] [--force]

  list                      the changes waiting for your answer
  show ID                   one proposal: why, and the change as a diff
  accept ID [--force]       save it (scanned, kept as a version); --force
                            replaces a file that changed since
  reject ID                 drop it; nothing changes

Claude proposes changes to the skills and teammates you own (from a
session, or when a refinement learns something) instead of editing them.
A proposal waits 14 days, then expires."
    );
}
