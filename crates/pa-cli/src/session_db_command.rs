//! `prime-agent session db <verb>`: the saved-session database
//! (`crates/pa-session-db`, `docs/session-db-design.md`).
//!
//! Verbs: `status`, `backfill [--archive]` (read every session file into the
//! database; safe to repeat, only new bytes are read), `search <query> [-n N]`,
//! `verify [--archive]` (rebuild each file from the database and compare), and
//! `export <session id> [output]`.

use std::path::{Path, PathBuf};

use pa_session_db::{SessionDb, SyncKind, Verdict};

use crate::config::get_agent_dir;

const USAGE: &str = "Usage:\n  \
    prime-agent session db status                    counts and sizes\n  \
    prime-agent session db backfill [--archive]      read every session file into the database\n  \
    prime-agent session db search <query> [-n N]     full-text search (FTS5 syntax)\n  \
    prime-agent session db verify [--archive]        rebuild each file from the database and compare\n  \
    prime-agent session db export <session> [out]    write a session's JSONL back out (stdout by default)\n\n\
The JSONL files stay the source of truth; the database is a copy kept current as sessions append.";

/// Runs the command; returns the process exit code.
#[must_use]
pub fn run(args: &[String]) -> i32 {
    if matches!(
        args.first().map(String::as_str),
        None | Some("-h" | "--help" | "help")
    ) {
        println!("{USAGE}");
        return i32::from(args.is_empty());
    }
    match run_verb(args) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("Error: {error:#}");
            1
        }
    }
}

fn directories(agent_dir: &Path, archive: bool) -> anyhow::Result<Vec<PathBuf>> {
    let mut dirs = vec![pa_daemon::paths::sessions_dir(agent_dir)?];
    if archive {
        dirs.push(agent_dir.join("sessions-archive"));
    }
    Ok(dirs)
}

fn run_verb(args: &[String]) -> anyhow::Result<i32> {
    let agent_dir = get_agent_dir();
    let db = SessionDb::open(&agent_dir)?;
    let rest = &args[1..];
    let archive = rest.iter().any(|arg| arg == "--archive");
    match args[0].as_str() {
        "status" => {
            let status = db.status()?;
            println!(
                "database      {}",
                pa_session_db::db_path(&agent_dir).display()
            );
            println!("files         {}", status.files);
            println!("sessions      {}", status.sessions);
            println!(
                "entries       {} ({} searchable)",
                status.entries, status.searchable_entries
            );
            println!("source bytes  {}", status.source_bytes);
            println!("database      {} bytes", status.db_bytes);
            Ok(0)
        }
        "backfill" => backfill(&db, &directories(&agent_dir, archive)?),
        "search" => search(&db, rest),
        "verify" => verify(&db, &directories(&agent_dir, archive)?),
        "export" => export(&db, rest),
        other => {
            eprintln!("Unknown verb `{other}`.\n\n{USAGE}");
            Ok(1)
        }
    }
}

fn backfill(db: &SessionDb, dirs: &[PathBuf]) -> anyhow::Result<i32> {
    let mut failed = false;
    for dir in dirs {
        let mut done = 0_u64;
        let report = db.backfill(dir, |path, outcome| {
            done += 1;
            if outcome.kind != SyncKind::Unchanged {
                eprintln!(
                    "[{done}] {} +{} entries{}",
                    path.file_name()
                        .map_or_else(String::new, |n| n.to_string_lossy().into_owned()),
                    outcome.entries_added,
                    if outcome.kind == SyncKind::Reindexed {
                        " (reindexed)"
                    } else {
                        ""
                    },
                );
            }
        })?;
        println!(
            "{}: {} files ({} new or grown, {} reindexed, {} unchanged), {} entries added, {} removed",
            dir.display(),
            report.files,
            report.appended,
            report.reindexed,
            report.unchanged,
            report.entries_added,
            report.removed,
        );
        for (path, error) in &report.errors {
            failed = true;
            eprintln!("error: {}: {error}", path.display());
        }
    }
    Ok(i32::from(failed))
}

fn search(db: &SessionDb, rest: &[String]) -> anyhow::Result<i32> {
    let mut limit = 20_usize;
    let mut words = Vec::new();
    let mut iter = rest.iter();
    while let Some(arg) = iter.next() {
        if arg == "-n" {
            limit = iter.next().and_then(|n| n.parse().ok()).unwrap_or(limit);
        } else {
            words.push(arg.as_str());
        }
    }
    if words.is_empty() {
        eprintln!("{USAGE}");
        return Ok(1);
    }
    let hits = db.search(&words.join(" "), limit)?;
    for hit in &hits {
        println!(
            "{}  {}  {}{}  {}",
            hit.session_id.as_deref().unwrap_or("?"),
            hit.ts.as_deref().unwrap_or(""),
            hit.kind,
            hit.role
                .as_deref()
                .map(|role| format!("/{role}"))
                .unwrap_or_default(),
            hit.snippet.replace('\n', " "),
        );
    }
    if hits.is_empty() {
        println!("No matches.");
    }
    Ok(0)
}

fn verify(db: &SessionDb, dirs: &[PathBuf]) -> anyhow::Result<i32> {
    let (mut identical, mut bad) = (0_u64, 0_u64);
    for dir in dirs {
        let mut files: Vec<PathBuf> = std::fs::read_dir(dir)?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
            .collect();
        files.sort();
        for path in files {
            match db.verify_file(&path)? {
                Verdict::Identical => identical += 1,
                other => {
                    bad += 1;
                    println!("{}: {other:?}", path.display());
                }
            }
        }
    }
    println!("{identical} identical, {bad} not");
    Ok(i32::from(bad > 0))
}

fn export(db: &SessionDb, rest: &[String]) -> anyhow::Result<i32> {
    let Some(selector) = rest.first() else {
        eprintln!("{USAGE}");
        return Ok(1);
    };
    let Some(path) = db.find_session_path(selector)? else {
        eprintln!("No single indexed session matches `{selector}`.");
        return Ok(1);
    };
    let Some(bytes) = db.export(&path)? else {
        eprintln!("{} is not indexed.", path.display());
        return Ok(1);
    };
    if let Some(out) = rest.get(1) {
        std::fs::write(out, bytes)?;
    } else {
        use std::io::Write as _;
        std::io::stdout().lock().write_all(&bytes)?;
    }
    Ok(0)
}
