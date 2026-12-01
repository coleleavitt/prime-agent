//! `prime-agent inbox`: everything waiting on you, in one place — the
//! approvals and questions open in live sessions (answerable from here),
//! the changes Claude proposed to your skills, teammates and rules, routine
//! results you have not read, and (with the `learning` feature) prime-agent's
//! own recurring failures and the fixes waiting for your review.

use std::path::Path;

use pa_types::daemon::DaemonCommand;
use serde_json::{Map, Value, json};

use crate::daemon_client::DaemonClient;

/// One open item in a live session.
struct SessionItem {
    session: String,
    label: String,
    id: String,
    /// `confirmation` (allow / deny) or `question` (answer).
    kind: &'static str,
    text: String,
    remember: Option<String>,
    question: Option<String>,
}

fn session_items(client: &mut DaemonClient) -> anyhow::Result<Vec<SessionItem>> {
    let response = client.request(DaemonCommand::List {
        id: None,
        all: Some(false),
        cwd: None,
        session_dir: None,
        include_client_owned: Some(true),
        include_remote_mesh: None,
        rest: Map::new(),
    })?;
    if !response.success {
        anyhow::bail!(response.error.unwrap_or_default());
    }
    let data = response.data.unwrap_or(Value::Null);
    let mut items = Vec::new();
    for session in data["sessions"].as_array().into_iter().flatten() {
        let Some(active) = session["activeSessionId"].as_str() else {
            continue;
        };
        let label = session["sessionName"]
            .as_str()
            .filter(|name| !name.is_empty())
            .or_else(|| session["cwd"].as_str())
            .unwrap_or(active)
            .to_string();
        let status = &session["featureStatus"]["confirmation"]["status"];
        for confirmation in status["confirmations"].as_array().into_iter().flatten() {
            items.push(SessionItem {
                session: active.to_string(),
                label: label.clone(),
                id: confirmation["id"].as_str().unwrap_or_default().to_string(),
                kind: "confirmation",
                text: format!(
                    "{} — {}",
                    confirmation["action"].as_str().unwrap_or_default(),
                    confirmation["reason"].as_str().unwrap_or_default()
                ),
                remember: confirmation["remember"].as_str().map(str::to_string),
                question: None,
            });
        }
        for question in status["questions"].as_array().into_iter().flatten() {
            let first = question["payload"]["questions"][0]["question"]
                .as_str()
                .map(str::to_string);
            let options: Vec<&str> = question["payload"]["questions"][0]["options"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|option| option["label"].as_str())
                .collect();
            let text = match (&first, options.is_empty()) {
                (Some(text), false) => format!("{text} [{}]", options.join(" / ")),
                (Some(text), true) => format!("{text} [type an answer]"),
                (None, _) => question["kind"].as_str().unwrap_or("question").to_string(),
            };
            items.push(SessionItem {
                session: active.to_string(),
                label: label.clone(),
                id: question["id"].as_str().unwrap_or_default().to_string(),
                kind: "question",
                text,
                remember: None,
                question: first,
            });
        }
    }
    Ok(items)
}

fn connect() -> anyhow::Result<DaemonClient> {
    DaemonClient::connect(&crate::config::resolve_daemon_socket_path(None))
}

/// The command's exit code.
pub(crate) fn run(args: &[String], agent_dir: &Path) -> i32 {
    let args = &args[1..];
    let always = args.iter().any(|arg| arg == "--always");
    let positional: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .filter(|arg| *arg != "--always")
        .collect();
    match positional.as_slice() {
        [] | ["list"] => list(agent_dir),
        ["allow", id] => answer(id, true, always, None),
        ["deny", id] => answer(id, false, false, None),
        ["answer", id, text @ ..] if !text.is_empty() => {
            answer(id, true, false, Some(&text.join(" ")))
        }
        ["help" | "--help" | "-h"] => {
            print_help();
            0
        }
        _ => {
            eprintln!("unknown inbox command\n");
            print_help();
            2
        }
    }
}

fn list(agent_dir: &Path) -> i32 {
    let mut waiting = 0;
    #[cfg(feature = "learning")]
    bring_lessons_up_to_date(agent_dir);
    match connect().and_then(|mut client| session_items(&mut client)) {
        Ok(items) if !items.is_empty() => {
            println!("In your sessions:");
            for item in &items {
                let verb = if item.kind == "confirmation" {
                    "allow/deny"
                } else {
                    "answer"
                };
                println!(
                    "  {}  [{}]  {} ({verb})",
                    item.id,
                    item.label,
                    crate::definitions_cli::one_line(&item.text, 110)
                );
                if let Some(rule) = &item.remember {
                    println!("      allow --always remembers: {rule}");
                }
            }
            waiting += items.len();
        }
        Ok(_) => {}
        Err(_) => println!("(the daemon is not running: no live sessions to ask about)"),
    }
    let proposals = pa_core::definitions::proposals::list(agent_dir);
    if !proposals.is_empty() {
        println!("Proposed changes to your skills, teammates and rules:");
        for proposal in &proposals {
            println!(
                "  {}  {} {}  (prime-agent proposals show {})",
                proposal.id,
                proposal.kind.as_str(),
                proposal.name,
                proposal.id
            );
        }
        waiting += proposals.len();
    }
    let book = pa_core::routines::RoutineBook::load(agent_dir);
    let routines: Vec<_> = pa_core::routines::awaiting_user(&book).collect();
    if !routines.is_empty() {
        println!("Routines waiting on you:");
        for routine in &routines {
            match routine.paused.as_deref() {
                Some(why) if routine.unread.is_empty() => {
                    println!("  {}  paused itself: {why}", routine.name);
                }
                _ => println!(
                    "  {}  {} unread  (prime-agent routines log {})",
                    routine.name,
                    routine.unread.len(),
                    routine.name
                ),
            }
        }
        waiting += routines.len();
    }
    #[cfg(feature = "learning")]
    {
        waiting += list_learning_issues(agent_dir);
    }
    if waiting == 0 {
        println!("Nothing is waiting on you.");
    }
    0
}

/// Run the lessons pass, so a proposal it makes to the user's skill is
/// listed below with the others.
#[cfg(feature = "learning")]
fn bring_lessons_up_to_date(agent_dir: &Path) {
    use pa_learning::lessons::{LessonEnv, consolidate_lessons};
    let env = LessonEnv::from_environment(agent_dir, crate::learning_command::PROJECT_MEMORY);
    let now = pa_core::session::manager::format_iso_now();
    match consolidate_lessons(&env, &now) {
        Ok(report) => {
            for error in report.errors {
                println!("(lessons: {error})");
            }
        }
        Err(error) => println!("(the lessons pass could not run: {error})"),
    }
}

/// prime-agent's own recurring failures (pa-learning's issue list), after
/// the consolidation pass brought it up to date: open and escalated issues,
/// and fixes waiting for review. The count listed.
#[cfg(feature = "learning")]
fn list_learning_issues(agent_dir: &Path) -> usize {
    use pa_learning::issues::{GitAncestry, consolidate};
    let now = pa_core::session::manager::format_iso_now();
    if let Err(error) = consolidate(agent_dir, &now, &GitAncestry::default()) {
        println!("(the issue list could not be brought up to date: {error})");
    }
    let issues = pa_learning::issues::command::awaiting_user(agent_dir);
    if !issues.is_empty() {
        println!("prime-agent's own recurring failures:");
        for (id, line) in &issues {
            println!("  {id}  {line}");
        }
    }
    issues.len()
}

fn answer(id: &str, allow: bool, always: bool, text: Option<&str>) -> i32 {
    let mut client = match connect() {
        Ok(client) => client,
        Err(error) => {
            eprintln!(
                "the daemon is not running ({error}); only live sessions have approvals to answer"
            );
            return 1;
        }
    };
    let items = match session_items(&mut client) {
        Ok(items) => items,
        Err(error) => {
            eprintln!("could not read the sessions: {error}");
            return 1;
        }
    };
    let Some(item) = items.iter().find(|item| item.id == id) else {
        eprintln!("nothing open has the id {id} (prime-agent inbox lists them)");
        return 1;
    };
    let mut rest = Map::new();
    match (item.kind, text) {
        ("question", Some(text)) => {
            let Some(question) = &item.question else {
                eprintln!("{id} is not a question this command can answer; open its session");
                return 1;
            };
            rest.insert(
                "answer".to_string(),
                json!({ "answers": { question.clone(): text } }),
            );
        }
        ("question", None) if allow => {
            eprintln!("{id} is a question: prime-agent inbox answer {id} TEXT");
            return 1;
        }
        ("confirmation", Some(_)) => {
            eprintln!("{id} asks for approval: prime-agent inbox allow {id} (or deny)");
            return 1;
        }
        _ => {}
    }
    if always {
        rest.insert("remember".to_string(), json!(true));
    }
    let response = client.request(DaemonCommand::AnswerFeatureConfirmation {
        id: None,
        active_session_id: item.session.clone(),
        confirmation_id: id.to_string(),
        allow,
        rest,
    });
    match response {
        Ok(response) if response.success => {
            let what = match (item.kind, allow) {
                ("question", true) => "answered",
                (_, true) if always => "allowed (remembered)",
                (_, true) => "allowed",
                ("question", false) => "dismissed",
                _ => "denied",
            };
            println!("{id} {what} in {}", item.label);
            0
        }
        Ok(response) => {
            eprintln!("{}", response.error.unwrap_or_default());
            1
        }
        Err(error) => {
            eprintln!("{error}");
            1
        }
    }
}

fn print_help() {
    if let Some(help) = crate::command_registry::format_command_help(&["inbox"]) {
        println!("{help}");
    }
}
