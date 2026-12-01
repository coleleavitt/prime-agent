//! `prime-agent user-rules`: the user's standing rules — what Claude must
//! not do and when to ask (`<agent dir>/rules/standing-rules.md`, loaded
//! into every session). Claude proposes one with `rlm.propose_rule`; you
//! add, remove and review them here. Every change is versioned.

use std::path::Path;

use pa_core::definitions::{DefinitionKind, rules};

use crate::definitions_cli;

pub(crate) fn run(args: &[String], agent_dir: &Path) -> i32 {
    let rest: Vec<&str> = args[1..].iter().map(String::as_str).collect();
    match rest.as_slice() {
        [] | ["list"] => list(agent_dir),
        ["add", words @ ..] if !words.is_empty() => add(agent_dir, &words.join(" ")),
        ["rm" | "remove", number] => remove(agent_dir, number),
        ["history"] => {
            definitions_cli::print_history(agent_dir, DefinitionKind::Rule, rules::RULES_NAME, None)
        }
        ["history", "--show", number] => match number.parse() {
            Ok(number) => definitions_cli::print_history(
                agent_dir,
                DefinitionKind::Rule,
                rules::RULES_NAME,
                Some(number),
            ),
            Err(_) => usage("--show takes a version number"),
        },
        ["rollback"] => rollback(agent_dir, None),
        ["rollback", version] => match version.parse() {
            Ok(version) => rollback(agent_dir, Some(version)),
            Err(_) => usage("rollback takes a version number"),
        },
        ["help" | "--help" | "-h"] => {
            print_help();
            0
        }
        _ => usage("unknown user-rules command"),
    }
}

fn list(agent_dir: &Path) -> i32 {
    let list = rules::list(agent_dir);
    if list.is_empty() {
        println!("no standing rules (prime-agent user-rules add TEXT)");
    }
    for (index, rule) in list.iter().enumerate() {
        println!("{:>3}. {rule}", index + 1);
    }
    definitions_cli::print_pending_footer(agent_dir);
    0
}

fn save(agent_dir: &Path, list: &[String], source: &str, reason: Option<&str>) -> i32 {
    definitions_cli::save_and_report(
        agent_dir,
        DefinitionKind::Rule,
        rules::RULES_NAME,
        &rules::path(agent_dir),
        &rules::render(list),
        source,
        reason,
    )
}

fn add(agent_dir: &Path, rule: &str) -> i32 {
    if let Some(why) = rules::refusal(rule) {
        eprintln!("{why}");
        return 1;
    }
    let mut list = rules::list(agent_dir);
    if list
        .iter()
        .any(|existing| existing.eq_ignore_ascii_case(rule.trim()))
    {
        eprintln!("you already have that rule");
        return 1;
    }
    list.push(rule.trim().to_string());
    save(agent_dir, &list, "edit", None)
}

fn remove(agent_dir: &Path, number: &str) -> i32 {
    let mut list = rules::list(agent_dir);
    let Some(index) = number
        .parse::<usize>()
        .ok()
        .filter(|n| (1..=list.len()).contains(n))
    else {
        eprintln!("no rule {number} (prime-agent user-rules lists them)");
        return 1;
    };
    let removed = list.remove(index - 1);
    let status = save(
        agent_dir,
        &list,
        "edit",
        Some(&format!("removed: {removed}")),
    );
    if status == 0 {
        println!("removed rule {index}: {removed}");
    }
    status
}

fn rollback(agent_dir: &Path, version: Option<u32>) -> i32 {
    definitions_cli::rollback(
        agent_dir,
        DefinitionKind::Rule,
        rules::RULES_NAME,
        Some(&rules::path(agent_dir)),
        version,
    )
}

fn usage(message: &str) -> i32 {
    eprintln!("{message}\n");
    print_help();
    2
}

fn print_help() {
    println!(
        "usage: prime-agent user-rules [list | add TEXT | rm N | history [--show N] | rollback [VERSION]]

Your standing rules: what Claude must not do and when to ask, loaded into
every session from <agent dir>/{}. Claude proposes rules with
rlm.propose_rule (you approve each one); safety checks come first, and no
rule lets Claude pay, delete, sign or agree without asking.",
        rules::RULES_FILE
    );
}
