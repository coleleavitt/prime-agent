//! `prime-agent routines`: prompts that run on a schedule as fresh headless
//! sessions (optionally as a teammate), with the morning brief and
//! check-ins as presets. The daemon starts due runs; `run-due` does the
//! same from a system timer.

use std::path::{Path, PathBuf};

use pa_core::cron::tasks::expr::{SystemZone, human_schedule, local_stamp};
use pa_core::routines::{self, Delivery, QuietHours, Routine, RoutineBook, now_ms};

const BRIEF_PROMPT: &str = "Write the user's morning brief: a short list (at most 7 items) of what needs their attention today. Look at what you can reach from here: changes waiting for their review (`prime-agent proposals`), open items and blockers in recent memories (brain.search), and the repositories under the working directory (uncommitted work, failing checks you can see). For each item say what it is and the next step. Do not invent items.";
const CHECKIN_PROMPT: &str = "Check whether anything needs the user's attention before they next look: something broken or failing that they would want to know about now, a change waiting for their review that blocks other work, or a deadline today. Look at what you can reach from here (`prime-agent proposals`, recent memories via brain.search, the repositories under the working directory). Report only what cannot wait, in at most 3 short lines.";

#[expect(
    clippy::struct_excessive_bools,
    reason = "one field per command-line switch"
)]
struct Flags {
    cron: Option<String>,
    prompt: Option<String>,
    teammate: Option<String>,
    cwd: Option<PathBuf>,
    only_if_found: bool,
    notify: bool,
    quiet: bool,
    at: Option<String>,
    every_hours: Option<u32>,
    all: bool,
}

/// The command's exit code.
pub(crate) fn run(args: &[String], agent_dir: &Path, cwd: &Path) -> i32 {
    let args = &args[1..];
    let mut flags = Flags {
        cron: None,
        prompt: None,
        teammate: None,
        cwd: None,
        only_if_found: false,
        notify: false,
        quiet: false,
        at: None,
        every_hours: None,
        all: false,
    };
    let mut positional: Vec<String> = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let value = args.get(index + 1).cloned();
        let takes_value = matches!(
            args[index].as_str(),
            "--cron" | "--prompt" | "--teammate" | "--cwd" | "--at" | "--every-hours"
        );
        if takes_value && value.is_none() {
            return usage(&format!("{} needs a value", args[index]));
        }
        match args[index].as_str() {
            "--cron" => flags.cron = value,
            "--prompt" => flags.prompt = value,
            "--teammate" => flags.teammate = value,
            "--cwd" => flags.cwd = value.map(PathBuf::from),
            "--at" => flags.at = value,
            "--every-hours" => match value
                .and_then(|v| v.parse().ok())
                .filter(|hours: &u32| (1..=23).contains(hours))
            {
                Some(hours) => flags.every_hours = Some(hours),
                None => return usage("--every-hours takes 1 to 23"),
            },
            "--only-if-found" => flags.only_if_found = true,
            "--notify" => flags.notify = true,
            "--quiet-hours" | "--quiet" => flags.quiet = true,
            "--all" => flags.all = true,
            other => positional.push(other.to_string()),
        }
        index += if takes_value { 2 } else { 1 };
    }
    let subcommand = positional.first().map(String::as_str).unwrap_or("list");
    let name = positional.get(1).map(String::as_str);
    match (subcommand, name) {
        ("list", _) => list(agent_dir),
        ("add", Some(name)) => {
            let (Some(cron), Some(prompt)) = (flags.cron.clone(), flags.prompt.clone()) else {
                return usage("add needs --cron and --prompt");
            };
            let delivery = if flags.only_if_found {
                Delivery::OnlyIfFound
            } else {
                Delivery::Always
            };
            add(agent_dir, cwd, name, &cron, &prompt, &flags, delivery)
        }
        ("brief", _) => brief(agent_dir, cwd, &flags),
        ("checkin" | "check-in", _) => checkin(agent_dir, cwd, &flags),
        ("quiet-hours", value) => quiet_hours(agent_dir, value),
        ("pause", Some(name)) => update(agent_dir, name, |routine| {
            routine.paused = Some("paused by hand".to_string());
            format!("{} paused", routine.name)
        }),
        ("resume", Some(name)) => update(agent_dir, name, |routine| {
            routine.paused = None;
            routine.next_run_ms = pa_core::cron::tasks::expr::next_fire(
                &routine.cron,
                now_ms(),
                &SystemZone::system(),
            );
            format!(
                "{} resumed; next run {}",
                routine.name,
                when(routine.next_run_ms)
            )
        }),
        ("rm" | "remove", Some(name)) => remove(agent_dir, name),
        ("run", Some(name)) => run_now(agent_dir, name),
        ("run-due", _) => run_due(agent_dir),
        ("log", Some(name)) => log(agent_dir, name, flags.all),
        ("help" | "--help" | "-h", _) => {
            print_help();
            0
        }
        (other, None)
            if ["add", "pause", "resume", "rm", "remove", "run", "log"].contains(&other) =>
        {
            usage(&format!("{other} needs a routine name"))
        }
        (other, _) => usage(&format!("unknown subcommand {other:?}")),
    }
}

fn when(ms: Option<i64>) -> String {
    ms.map_or_else(
        || "never".to_string(),
        |ms| local_stamp(ms, &SystemZone::system()),
    )
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn add(
    agent_dir: &Path,
    cwd: &Path,
    name: &str,
    cron: &str,
    prompt: &str,
    flags: &Flags,
    delivery: Delivery,
) -> i32 {
    if !valid_name(name) {
        return fail(&format!(
            "routine names are lowercase letters, digits and dashes (got {name:?})"
        ));
    }
    let now = now_ms();
    let next = match routines::check_schedule(cron, now) {
        Ok(next) => next,
        Err(message) => return fail(&message),
    };
    let run_dir = flags.cwd.clone().unwrap_or_else(|| cwd.to_path_buf());
    if let Some(teammate) = &flags.teammate {
        let catalog = pa_core::agents::discover_agents(&pa_core::agents::AgentSearch::for_session(
            &run_dir, agent_dir,
        ));
        if catalog.get(teammate).is_none() {
            return fail(&format!(
                "no teammate named {teammate:?} in {} (prime-agent teammates list)",
                run_dir.display()
            ));
        }
    }
    let mut book = RoutineBook::load(agent_dir);
    if book.get(name).is_some() {
        return fail(&format!(
            "a routine named {name:?} exists; remove it first (prime-agent routines rm {name})"
        ));
    }
    book.routines.push(Routine {
        name: name.to_string(),
        prompt: prompt.to_string(),
        cron: cron.to_string(),
        teammate: flags.teammate.clone(),
        cwd: run_dir,
        paused: None,
        delivery,
        notify: flags.notify,
        quiet: flags.quiet,
        created_ms: now,
        next_run_ms: Some(next),
        last_run_ms: None,
        last_exit: None,
        runs: 0,
        unread: Vec::new(),
        last_read_ms: None,
    });
    if let Err(error) = book.save(agent_dir) {
        return fail(&format!("could not save the routine: {error}"));
    }
    println!(
        "{name}: {}; next run {}",
        human_schedule(cron),
        when(Some(next))
    );
    0
}

fn brief(agent_dir: &Path, cwd: &Path, flags: &Flags) -> i32 {
    let book = RoutineBook::load(agent_dir);
    let at = match &flags.at {
        Some(at) => match routines::parse_clock(at) {
            Some(minute) => minute,
            None => return usage("--at takes HH:MM"),
        },
        None => book.quiet_hours.map_or(8 * 60, |quiet| quiet.end),
    };
    let cron = format!("{} {} * * *", at % 60, at / 60);
    let prompt = flags
        .prompt
        .clone()
        .unwrap_or_else(|| BRIEF_PROMPT.to_string());
    let flags = Flags {
        notify: true,
        quiet: false,
        cron: None,
        prompt: None,
        at: None,
        every_hours: None,
        all: false,
        teammate: flags.teammate.clone(),
        cwd: flags.cwd.clone(),
        only_if_found: true,
    };
    add(
        agent_dir,
        cwd,
        "morning-brief",
        &cron,
        &prompt,
        &flags,
        Delivery::OnlyIfFound,
    )
}

fn checkin(agent_dir: &Path, cwd: &Path, flags: &Flags) -> i32 {
    let hours = flags.every_hours.unwrap_or(2);
    let cron = format!("17 */{hours} * * *");
    let prompt = flags
        .prompt
        .clone()
        .unwrap_or_else(|| CHECKIN_PROMPT.to_string());
    let flags = Flags {
        notify: true,
        quiet: true,
        cron: None,
        prompt: None,
        at: None,
        every_hours: None,
        all: false,
        teammate: flags.teammate.clone(),
        cwd: flags.cwd.clone(),
        only_if_found: true,
    };
    add(
        agent_dir,
        cwd,
        "check-in",
        &cron,
        &prompt,
        &flags,
        Delivery::OnlyIfFound,
    )
}

fn quiet_hours(agent_dir: &Path, value: Option<&str>) -> i32 {
    let mut book = RoutineBook::load(agent_dir);
    match value {
        None => {
            println!(
                "quiet hours: {}",
                book.quiet_hours
                    .map_or_else(|| "off".to_string(), QuietHours::label)
            );
            return 0;
        }
        Some("off") => book.quiet_hours = None,
        Some(text) => match QuietHours::parse(text) {
            Some(quiet) => book.quiet_hours = Some(quiet),
            None => return usage("quiet-hours takes HH:MM-HH:MM or off"),
        },
    }
    if let Err(error) = book.save(agent_dir) {
        return fail(&format!("could not save: {error}"));
    }
    println!(
        "quiet hours: {}",
        book.quiet_hours
            .map_or_else(|| "off".to_string(), QuietHours::label)
    );
    0
}

fn list(agent_dir: &Path) -> i32 {
    let book = RoutineBook::load(agent_dir);
    if book.routines.is_empty() {
        println!(
            "no routines (prime-agent routines add NAME --cron ... --prompt ..., or routines brief / checkin)"
        );
        return 0;
    }
    for routine in &book.routines {
        let state = routine.paused.as_deref().map_or_else(
            || format!("next {}", when(routine.next_run_ms)),
            |why| format!("paused: {why}"),
        );
        let unread = if routine.unread.is_empty() {
            String::new()
        } else {
            format!("  {} unread", routine.unread.len())
        };
        let teammate = routine
            .teammate
            .as_deref()
            .map_or(String::new(), |name| format!(" as {name}"));
        println!(
            "{:<20} {}{teammate} · {state}{unread}",
            routine.name,
            human_schedule(&routine.cron)
        );
    }
    if let Some(quiet) = book.quiet_hours {
        println!("\nquiet hours {}", quiet.label());
    }
    0
}

fn update(agent_dir: &Path, name: &str, change: impl FnOnce(&mut Routine) -> String) -> i32 {
    let mut book = RoutineBook::load(agent_dir);
    let Some(routine) = book.get_mut(name) else {
        return fail(&format!("no routine named {name:?}"));
    };
    let message = change(routine);
    if let Err(error) = book.save(agent_dir) {
        return fail(&format!("could not save: {error}"));
    }
    println!("{message}");
    0
}

fn remove(agent_dir: &Path, name: &str) -> i32 {
    let mut book = RoutineBook::load(agent_dir);
    let before = book.routines.len();
    book.routines.retain(|routine| routine.name != name);
    if book.routines.len() == before {
        return fail(&format!("no routine named {name:?}"));
    }
    if let Err(error) = book.save(agent_dir) {
        return fail(&format!("could not save: {error}"));
    }
    println!(
        "{name} removed; its past results stay in {}",
        agent_dir.join(routines::ROUTINES_DIR).join(name).display()
    );
    0
}

fn runtime() -> Option<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()
}

fn run_now(agent_dir: &Path, name: &str) -> i32 {
    let book = RoutineBook::load(agent_dir);
    let Some(routine) = book.get(name).cloned() else {
        return fail(&format!("no routine named {name:?}"));
    };
    let (Ok(exe), Some(runtime)) = (std::env::current_exe(), runtime()) else {
        return fail("could not start the run");
    };
    match runtime.block_on(routines::run(agent_dir, &exe, &routine)) {
        Ok(outcome) => {
            let mut book = RoutineBook::load(agent_dir);
            if let Some(stored) = book.get_mut(name) {
                routines::record(stored, now_ms(), &outcome);
                routines::mark_read(stored, now_ms());
            }
            let _ = book.save(agent_dir);
            match &outcome.output {
                Some(file) => println!("{}\n\n(kept at {})", outcome.text, file.display()),
                None => println!("{name} found nothing that needs you"),
            }
            i32::from(outcome.exit != 0)
        }
        Err(error) => fail(&format!("{name} failed: {error}")),
    }
}

fn run_due(agent_dir: &Path) -> i32 {
    let (Ok(exe), Some(runtime)) = (std::env::current_exe(), runtime()) else {
        return fail("could not start the runs");
    };
    match runtime.block_on(routines::run_due(agent_dir, &exe)) {
        Ok(pass) => {
            for (name, outcome) in &pass.ran {
                let what = if outcome.output.is_some() {
                    "delivered"
                } else {
                    "found nothing"
                };
                println!("{name}: ran (exit {}), {what}", outcome.exit);
            }
            for name in &pass.paused {
                println!("{name}: paused itself (results unread for a week)");
            }
            for name in &pass.quiet {
                println!("{name}: skipped (quiet hours)");
            }
            for (name, error) in &pass.failed {
                eprintln!("{name}: failed: {error}");
            }
            i32::from(!pass.failed.is_empty())
        }
        Err(error) => fail(&format!("run-due failed: {error}")),
    }
}

fn log(agent_dir: &Path, name: &str, all: bool) -> i32 {
    let mut book = RoutineBook::load(agent_dir);
    let Some(routine) = book.get_mut(name) else {
        return fail(&format!("no routine named {name:?}"));
    };
    let files: Vec<PathBuf> = if all || routine.unread.is_empty() {
        let mut files: Vec<PathBuf> =
            std::fs::read_dir(agent_dir.join(routines::ROUTINES_DIR).join(name))
                .into_iter()
                .flatten()
                .filter_map(|entry| Some(entry.ok()?.path()))
                .collect();
        files.sort();
        if all {
            files
        } else {
            files.into_iter().last().into_iter().collect()
        }
    } else {
        routine.unread.clone()
    };
    if files.is_empty() {
        println!("{name} has no results yet");
    }
    for file in &files {
        match std::fs::read_to_string(file) {
            Ok(text) => println!("{text}"),
            Err(error) => eprintln!("{}: {error}", file.display()),
        }
    }
    routines::mark_read(routine, now_ms());
    let _ = book.save(agent_dir);
    0
}

fn fail(message: &str) -> i32 {
    eprintln!("{message}");
    1
}

fn usage(message: &str) -> i32 {
    eprintln!("{message}\n");
    print_help();
    2
}

fn print_help() {
    println!(
        "usage: prime-agent routines <command> [args]

  list                        the routines, their next run and unread results
  add NAME --cron EXPR --prompt TEXT
                              a prompt that runs on a schedule (local time)
      [--teammate NAME]       run it as a teammate
      [--cwd DIR]             where it runs (default: here)
      [--only-if-found]       keep a result only when it found something
      [--notify]              raise a desktop notification with the result
      [--quiet-hours]         skip runs during the quiet hours
  brief [--at HH:MM]          the morning brief: what needs you today, sent
                              when the quiet hours end (default 08:00)
  checkin [--every-hours N]   check-ins: only what cannot wait (default every
                              2 hours, never during the quiet hours)
  quiet-hours [HH:MM-HH:MM|off]  show or set the quiet hours
  pause NAME / resume NAME / rm NAME
  run NAME                    run it now and print the result
  log NAME [--all]            read its unread results (or the latest)
  run-due                     run what is due (the daemon does this every
                              minute; use it from a system timer otherwise)

Each run is a fresh `prime-agent -p` session; results are kept in
<agent dir>/routines/NAME. A schedule may not run more often than every 5
minutes, a missed run fires once, and a routine whose results nobody reads
for a week pauses itself."
    );
}
