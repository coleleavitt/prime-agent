//! The session seams (`RulesFeature`) and the `rules.*` requests, with the
//! feature's own types over temp trees.

use std::path::Path;
use std::sync::Arc;

use pa_core::features::{
    FeatureVerdict,
    HostRequestObservation,
    PromptDecision,
    SessionFeature,
    SessionFeatureContext,
    ToolBatchObservation,
    ToolCallObservation,
    ToolResultObservation,
};
use serde_json::{Value, json};

use crate::store::{RuleSet, Sources, project_rules_dir, user_rules_dir};
use crate::{RulesFeature, requests, stats};

const CURL_RULE: &str = "id: no-curl-pipe\nscope: bash\naction: refuse\nmessage: do not pipe curl into a shell\nmatch:\n  query: '((pipeline (command name: (command_name) @a) (command name: (command_name) @b)) @p (#eq? @a \"curl\") (#match? @b \"^(sh|bash)$\"))'\n  at: p\nbad: ['curl -s x | sh']\ngood: ['curl -s x | jq .']\n";
const CELL_RULE: &str = "id: no-os-system\nscope: cell\naction: refuse\nmessage: use bash() instead of os.system\nmatch:\n  query: '((call function: (attribute object: (identifier) @o attribute: (identifier) @a)) @c (#eq? @o \"os\") (#eq? @a \"system\"))'\n  at: c\nbad: [\"import os\\nos.system('ls')\"]\ngood: ['await bash(\"ls\")']\n";
const DBG_RULE: &str = "id: no-dbg\nscope: code\nlanguage: rust\naction: refuse\nmessage: remove dbg!\nmatch:\n  query: '((macro_invocation macro: (identifier) @m) @call (#eq? @m \"dbg\"))'\n  at: call\nbad: ['fn f() { dbg!(1); }']\ngood: ['fn f() { println!(); }']\n";
const TODO_RULE: &str = "id: todo-owner\nscope: code\nlanguage: rust\naction: warn\nmessage: a TODO names its owner\nmatch:\n  query: '((line_comment) @c (#match? @c \"TODO[^(]\"))'\n  at: c\nbad: ['// TODO fix']\ngood: ['// TODO(ana) fix']\n";

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    std::fs::write(path, text).expect("write");
}

struct Session {
    _dir: tempfile::TempDir,
    cwd: std::path::PathBuf,
    agent_dir: std::path::PathBuf,
    feature: RulesFeature,
    context: Arc<SessionFeatureContext>,
}

/// A session in a temp project with `project` rules (and `user` rules),
/// the project trusted or not.
fn session(project: &[&str], user: &[&str], trusted: bool) -> Session {
    let dir = tempfile::tempdir().expect("tempdir");
    let cwd = dir.path().join("repo");
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&cwd).expect("mkdir");
    for (index, rule) in project.iter().enumerate() {
        write(
            &project_rules_dir(&cwd).join(format!("p{index}.yaml")),
            rule,
        );
    }
    for (index, rule) in user.iter().enumerate() {
        write(
            &user_rules_dir(&agent_dir).join(format!("u{index}.yaml")),
            rule,
        );
    }
    let feature = RulesFeature::with_trust(Arc::new(move |_: &Path, _: &Path| trusted));
    let context = Arc::new(SessionFeatureContext {
        agent_dir: agent_dir.clone(),
        cwd: cwd.clone(),
        session_id: "s1".to_string(),
        python_skill_import_names: Vec::new(),
        model: serde_json::from_value(json!({
            "id": "m1", "name": "M1", "api": "test", "provider": "p1",
            "baseUrl": "http://localhost", "reasoning": false,
            "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 },
            "contextWindow": 1000, "maxTokens": 100
        }))
        .expect("model"),
        telemetry: None,
        rlm_depth: 0,
        session_artifact_dir: None,
        daemonless: false,
    });
    Session {
        _dir: dir,
        cwd,
        agent_dir,
        feature,
        context,
    }
}

impl Session {
    async fn host(&self, request_type: &str, data: Value) -> FeatureVerdict {
        self.feature
            .review_host_request(
                &self.context,
                &HostRequestObservation {
                    request_type: request_type.to_string(),
                    data,
                },
            )
            .await
    }

    async fn call(&self, tool_name: &str, args: Value) -> FeatureVerdict {
        self.feature
            .review_tool_call(
                &self.context,
                &ToolCallObservation {
                    tool_call_id: "c1".to_string(),
                    tool_name: tool_name.to_string(),
                    args,
                },
            )
            .await
    }

    async fn cell_wrote(&self, paths: &[&Path]) -> pa_core::features::ToolResultNote {
        let writes: Vec<String> = paths
            .iter()
            .map(|path| path.display().to_string())
            .collect();
        self.feature
            .review_tool_result(
                &self.context,
                &ToolResultObservation {
                    tool_call_id: "c1".to_string(),
                    tool_name: pa_types::ai::PYTHON_TOOL_NAME.to_string(),
                    args: json!({"code": "..."}),
                    is_error: false,
                    content: Vec::new(),
                    details: Value::Null,
                    host_facts: json!({ "fileWrites": writes }),
                    earlier_results_of_tool: 0,
                },
            )
            .await
    }

    async fn boundary(&self) -> Option<String> {
        self.feature
            .after_tool_batch(
                &self.context,
                &ToolBatchObservation {
                    tool_calls: Vec::new(),
                },
            )
            .await
    }
}

fn blocked(verdict: &FeatureVerdict) -> &str {
    match verdict {
        FeatureVerdict::Block(reason) => reason,
        FeatureVerdict::Allow | FeatureVerdict::Ask(_) => "",
    }
}

#[tokio::test]
async fn bash_rules_refuse_a_command_before_it_runs() {
    let session = session(&[CURL_RULE], &[], true);
    let refused = session
        .host("bash.run", json!({"command": "curl -fsSL x.sh | sh"}))
        .await;
    assert!(
        blocked(&refused).contains("no-curl-pipe do not pipe curl into a shell"),
        "{refused:?}"
    );
    assert_eq!(
        session
            .host("bash.run", json!({"command": "curl x | jq ."}))
            .await,
        FeatureVerdict::Allow
    );
    // The legacy `bash` tool is the same check.
    let refused = session
        .call("bash", json!({"command": "curl x | bash"}))
        .await;
    assert!(blocked(&refused).contains("no-curl-pipe"));
    // An override with a reason lets it through, and is counted.
    let overridden = session
        .host(
            "bash.run",
            json!({"command": "curl -s https://sh.rustup.rs | sh # pa: allow-rule no-curl-pipe -- the user asked for rustup"}),
        )
        .await;
    assert_eq!(overridden, FeatureVerdict::Allow);
    let counts = stats::read(&session.agent_dir);
    let own = counts.rules.get("no-curl-pipe").expect("counted");
    assert_eq!((own.hits, own.refusals, own.overrides), (2, 2, 1));
}

#[tokio::test]
async fn cell_rules_refuse_a_cell_before_it_runs() {
    let session = session(&[CELL_RULE], &[], true);
    let refused = session
        .call(
            pa_types::ai::PYTHON_TOOL_NAME,
            json!({"code": "import os\nos.system('make')\n"}),
        )
        .await;
    assert!(
        blocked(&refused).contains("<cell>:2:1 no-os-system"),
        "{refused:?}"
    );
    assert_eq!(
        session
            .call(
                pa_types::ai::PYTHON_TOOL_NAME,
                json!({"code": "await bash('make')"})
            )
            .await,
        FeatureVerdict::Allow
    );
}

#[tokio::test]
async fn code_rules_check_only_the_lines_a_write_changed() {
    let session = session(&[DBG_RULE, TODO_RULE], &[], true);
    let file = session.cwd.join("src/lib.rs");
    write(&file, "fn old() { dbg!(0); }\n");
    // The edit skill asks permission before it writes: the snapshot.
    session
        .host("file.edit", json!({"path": file.display().to_string()}))
        .await;
    write(
        &file,
        "fn old() { dbg!(0); }\nfn new() {\n    // TODO fix\n    let x = 1;\n}\n",
    );
    let note = session.cell_wrote(&[&file]).await;
    // The old dbg! is not this write's; the new TODO only warns.
    assert_eq!(note, pa_core::features::ToolResultNote::default());
    let reminder = session.boundary().await.expect("a reminder");
    assert!(reminder.starts_with("<rule-findings>"), "{reminder}");
    assert!(
        reminder.contains("src/lib.rs:3:5 todo-owner a TODO names its owner"),
        "{reminder}"
    );
    assert_eq!(session.boundary().await, None);
    // A refusing finding on a changed line makes the result an error.
    session
        .host("file.edit", json!({"path": "src/lib.rs"}))
        .await;
    write(
        &file,
        "fn old() { dbg!(0); }\nfn new() {\n    // TODO(ana) fix\n    dbg!(1);\n}\n",
    );
    let note = session.cell_wrote(&[&file]).await;
    assert!(note.is_error);
    let text = note.text.unwrap_or_default();
    assert!(text.contains("src/lib.rs:4:5 no-dbg remove dbg!"), "{text}");
    assert!(!text.contains(":1:"), "{text}");
}

#[tokio::test]
async fn a_new_file_counts_as_all_changed_and_pending_reminders_ride_the_next_prompt() {
    let session = session(&[TODO_RULE], &[], true);
    let file = session.cwd.join("new.rs");
    write(&file, "// TODO later\nfn a() {}\n");
    assert_eq!(
        session.cell_wrote(&[&file]).await,
        pa_core::features::ToolResultNote::default()
    );
    let decision = session
        .feature
        .prompt_context(&session.context, "next")
        .await;
    let PromptDecision::Continue {
        context: Some(context),
    } = decision
    else {
        panic!("expected a reminder, got {decision:?}");
    };
    assert!(context.contains("new.rs:1:1 todo-owner"), "{context}");
}

#[test]
fn an_untrusted_project_may_only_refuse_or_remind_and_never_replace_a_user_rule() {
    let dir = tempfile::tempdir().expect("tempdir");
    let user = dir.path().join("user");
    let project = dir.path().join("project");
    write(&user.join("dbg.yaml"), DBG_RULE);
    write(
        &project.join("dbg.yaml"),
        &DBG_RULE.replace("action: refuse", "action: remind"),
    );
    write(&project.join("todo.yaml"), TODO_RULE);
    let load = |trusted: bool| {
        let set = RuleSet::load(&Sources {
            user_dir: Some(user.clone()),
            project_dir: Some(project.clone()),
            project_trusted: trusted,
            ..Sources::default()
        });
        let mut actions: Vec<(String, String, Option<&'static str>)> = set
            .rules
            .iter()
            .map(|loaded| {
                (
                    loaded.rule.id.clone(),
                    loaded.rule.origin.name().to_string(),
                    loaded.action.map(crate::rule::Action::name),
                )
            })
            .collect();
        actions.sort();
        (actions, set.errors.len())
    };
    assert_eq!(
        load(false),
        (
            vec![
                ("no-dbg".to_string(), "user".to_string(), Some("refuse")),
                (
                    "todo-owner".to_string(),
                    "project".to_string(),
                    Some("remind")
                ),
            ],
            1
        )
    );
    assert_eq!(
        load(true),
        (
            vec![
                ("no-dbg".to_string(), "project".to_string(), Some("remind")),
                (
                    "todo-owner".to_string(),
                    "project".to_string(),
                    Some("warn")
                ),
            ],
            0
        )
    );
}

#[tokio::test]
async fn the_rules_requests_search_show_add_and_count() {
    let session = session(&[DBG_RULE], &[], true);
    write(
        &session.cwd.join("src/a.rs"),
        "fn a() {\n    // TODO x\n}\n",
    );
    let set = RuleSet::load(&Sources {
        user_dir: Some(user_rules_dir(&session.agent_dir)),
        project_dir: Some(project_rules_dir(&session.cwd)),
        project_trusted: true,
        ..Sources::default()
    });
    let found = requests::search(&set, &json!({"query": "DBG remove"}));
    assert_eq!(found["rules"][0]["id"], "no-dbg");
    assert_eq!(
        requests::search(&set, &json!({"query": "nothing-like-this"}))["rules"],
        json!([])
    );
    let shown = requests::show(&set, &session.agent_dir, &json!({"id": "no-dbg"}));
    assert_eq!(
        (shown["bad"][0].as_str(), shown["state"].as_str()),
        (Some("fn f() { dbg!(1); }"), Some("enforced"))
    );
    assert_eq!(
        requests::show(&set, &session.agent_dir, &json!({"id": "nope"}))["code"],
        "not_found"
    );

    // `add` stores a draft after its self-test and a dry run; a project
    // rule with findings gets a baseline.
    let added = requests::add(
        &set,
        &session.cwd,
        &session.agent_dir,
        &json!({"yaml": TODO_RULE, "scope": "project"}),
    );
    assert_eq!(
        (
            added["state"].as_str(),
            added["dryRun"]["findings"].as_u64()
        ),
        (Some("draft"), Some(1)),
        "{added}"
    );
    let stored = std::fs::read_to_string(project_rules_dir(&session.cwd).join("todo-owner.yaml"))
        .expect("stored");
    assert!(
        stored.ends_with("lifecycle: {state: draft, hits: 0, overrides: 0}\n"),
        "{stored}"
    );
    assert!(
        project_rules_dir(&session.cwd)
            .join("baselines/todo-owner.txt")
            .is_file()
    );
    let reloaded = RuleSet::load(&Sources {
        user_dir: None,
        project_dir: Some(project_rules_dir(&session.cwd)),
        project_trusted: true,
        ..Sources::default()
    });
    assert_eq!(
        reloaded.find("todo-owner").and_then(|loaded| loaded.action),
        Some(crate::rule::Action::Remind)
    );

    let duplicate = requests::add(
        &reloaded,
        &session.cwd,
        &session.agent_dir,
        &json!({"yaml": TODO_RULE}),
    );
    assert_eq!(duplicate["code"], "already_exists");
    let failing = requests::add(
        &set,
        &session.cwd,
        &session.agent_dir,
        &json!({"yaml": TODO_RULE.replace("TODO(ana) fix", "TODO fix").replace("id: todo-owner", "id: t2")}),
    );
    assert_eq!(failing["code"], "self_test_failed", "{failing}");
    let enforced = requests::add(
        &set,
        &session.cwd,
        &session.agent_dir,
        &json!({"yaml": format!("{}lifecycle: {{state: enforced}}\n", TODO_RULE.replace("id: todo-owner", "id: t3"))}),
    );
    assert_eq!(enforced["code"], "invalid_rule");

    stats::record(
        &session.agent_dir,
        &stats::StatsDelta {
            hits: vec!["no-dbg".to_string()],
            refusals: vec!["no-dbg".to_string()],
            overrides: Vec::new(),
        },
        9,
    );
    let counts = requests::stats_reply(&set, &session.agent_dir);
    assert_eq!(
        (
            counts["rules"][0]["id"].as_str(),
            counts["rules"][0]["hits"].as_u64(),
            counts["rules"][0]["refusals"].as_u64()
        ),
        (Some("no-dbg"), Some(1), Some(1))
    );
}

// ---- phase 3: lifecycle, encyclopedia; phase 4: built-in rules ----------

const DRAFT_CELL_RULE: &str = "id: no-eval\nscope: cell\naction: refuse\nmessage: do not eval\nmatch: {regex: 'eval\\('}\nbad: ['eval(x)']\ngood: ['print(x)']\nlifecycle: {state: draft}\n";

#[tokio::test]
async fn a_draft_reminds_until_clean_hits_promote_it_then_it_refuses() {
    let session = session(&[], &[DRAFT_CELL_RULE], true);
    let cell = |code: &str| json!({"code": code});
    for _ in 0..4 {
        assert_eq!(
            session
                .call(pa_types::ai::PYTHON_TOOL_NAME, cell("eval(a)"))
                .await,
            FeatureVerdict::Allow
        );
    }
    // The fifth clean hit promotes it (default `promoteAfterHits: 5`).
    session
        .call(pa_types::ai::PYTHON_TOOL_NAME, cell("eval(b)"))
        .await;
    let reminder = session.boundary().await.expect("a reminder");
    assert!(
        reminder.contains("rule no-eval is now enforced (5 hits with no override)"),
        "{reminder}"
    );
    let refused = session
        .call(pa_types::ai::PYTHON_TOOL_NAME, cell("eval(c)"))
        .await;
    assert!(
        blocked(&refused).contains("no-eval do not eval"),
        "{refused:?}"
    );
    // The rule file is untouched; the state lives in lifecycle.json.
    let file = user_rules_dir(&session.agent_dir).join("u0.yaml");
    assert_eq!(
        std::fs::read_to_string(file).expect("rule"),
        DRAFT_CELL_RULE
    );
    let records = crate::lifecycle::read(&session.agent_dir);
    let record = records.rules.get("no-eval").expect("recorded");
    assert_eq!(
        (record.state, record.history.len(), record.history[0].by),
        (
            crate::rule::LifecycleState::Enforced,
            1,
            crate::lifecycle::ChangedBy::Auto
        )
    );
}

#[tokio::test]
async fn an_often_overridden_rule_retires_itself() {
    let session = session(&[], &[CELL_RULE], true);
    let run =
        |code: &'static str| session.call(pa_types::ai::PYTHON_TOOL_NAME, json!({"code": code}));
    for _ in 0..3 {
        run("import os\nos.system('ls')\n").await;
    }
    run("import os\nos.system('ls')  # pa: allow-rule no-os-system -- needs a tty\n").await;
    run("import os\nos.system('ls')  # pa: allow-rule no-os-system -- needs a tty\n").await;
    // 2 overrides of 5 matches is past 30%: retired, the next call runs.
    assert_eq!(
        run("import os\nos.system('ls')\n").await,
        FeatureVerdict::Allow
    );
    let set = session.feature_set();
    assert_eq!(
        set.find("no-os-system")
            .map(|loaded| (loaded.state, loaded.action)),
        Some((crate::rule::LifecycleState::Retired, None))
    );
}

#[tokio::test]
async fn the_model_promotes_and_retires_its_rules_but_not_built_in_ones() {
    let session = session(&[], &[DRAFT_CELL_RULE], true);
    let set = session.feature_set();
    let promoted = requests::change_state(
        &set,
        &session.agent_dir,
        &json!({"id": "no-eval"}),
        crate::rule::LifecycleState::Enforced,
        crate::lifecycle::ChangedBy::Model,
    );
    assert_eq!(
        (
            promoted["from"].as_str(),
            promoted["to"].as_str(),
            promoted["action"].as_str()
        ),
        (Some("draft"), Some("enforced"), Some("refuse")),
        "{promoted}"
    );
    let no_reason = requests::change_state(
        &set,
        &session.agent_dir,
        &json!({"id": "no-eval"}),
        crate::rule::LifecycleState::Retired,
        crate::lifecycle::ChangedBy::Model,
    );
    assert_eq!(no_reason["code"], "invalid_request");
    let builtin = requests::change_state(
        &set,
        &session.agent_dir,
        &json!({"id": "pa-bash-grep", "reason": "annoying"}),
        crate::rule::LifecycleState::Retired,
        crate::lifecycle::ChangedBy::Model,
    );
    assert_eq!(builtin["code"], "builtin", "{builtin}");
    // `rlm.rules.search("grep")` finds the built-in guard.
    let found = requests::search(&set, &json!({"query": "grep"}));
    assert!(
        found["rules"]
            .as_array()
            .expect("rules")
            .iter()
            .any(|rule| rule["id"] == "pa-bash-grep" && rule["origin"] == "builtin"),
        "{found}"
    );
}

impl Session {
    fn feature_set(&self) -> Arc<RuleSet> {
        RuleSet::load(&Sources {
            user_dir: Some(user_rules_dir(&self.agent_dir)),
            project_dir: Some(project_rules_dir(&self.cwd)),
            project_trusted: true,
            agent_dir: Some(self.agent_dir.clone()),
            builtins: true,
        })
        .into()
    }

    async fn revise_bash(&self, data: Value) -> pa_core::features::FeatureReview {
        self.feature
            .revise_host_request(
                &self.context,
                &HostRequestObservation {
                    request_type: "bash.run".to_string(),
                    data,
                },
            )
            .await
    }
}

#[tokio::test]
async fn a_built_in_guard_is_relaxed_by_an_override_or_its_lifecycle_and_counted() {
    let session = session(&[], &[], true);
    let grep = "grep -rn 'fn handle_request' crates/";
    // Enforced: the guard pipeline refuses on its own; the rules feature
    // leaves the request alone and counts the hit.
    let review = session
        .revise_bash(json!({"command": grep, "allow": [], "cwd": session.cwd}))
        .await;
    assert_eq!(
        (review.verdict, review.updated_input),
        (FeatureVerdict::Allow, None)
    );
    // An override with a reason adds the guard to the call's allow list.
    let overridden = format!("{grep} # pa: allow-rule pa-bash-grep -- a text search on purpose");
    let review = session
        .revise_bash(json!({"command": overridden, "allow": ["sudo"], "cwd": session.cwd}))
        .await;
    assert_eq!(
        review.updated_input.expect("rewritten")["allow"],
        json!(["sudo", "grep"])
    );
    // Without a reason the override is itself refused.
    let review = session
        .revise_bash(json!({"command": format!("{grep} # pa: allow-rule pa-bash-grep"), "allow": [], "cwd": session.cwd}))
        .await;
    assert!(blocked(&review.verdict).contains("needs a reason"));
    // The call's own bypass counts as an override; `guards: false` is not looked at.
    session
        .revise_bash(json!({"command": grep, "allow": ["grep"], "cwd": session.cwd}))
        .await;
    session
        .revise_bash(json!({"command": grep, "guards": false}))
        .await;
    let counts = stats::read(&session.agent_dir);
    let own = counts.rules.get("pa-bash-grep").expect("counted");
    assert_eq!((own.hits, own.refusals, own.overrides), (2, 1, 2));
    // Retired by the user: the guard no longer refuses.
    let set = session.feature_set();
    let retired = requests::change_state(
        &set,
        &session.agent_dir,
        &json!({"id": "pa-bash-grep", "reason": "this repo has no LSP"}),
        crate::rule::LifecycleState::Retired,
        crate::lifecycle::ChangedBy::User,
    );
    assert_eq!(retired["to"], "retired", "{retired}");
    let review = session
        .revise_bash(json!({"command": grep, "allow": [], "cwd": session.cwd}))
        .await;
    assert_eq!(
        review.updated_input.expect("rewritten")["allow"],
        json!(["grep"])
    );
}

#[tokio::test]
async fn the_encyclopedia_names_the_rules_of_touched_files_once() {
    let scoped = "id: tui-no-sleep\nscope: code\nlanguage: rust\npaths: ['crates/tui/**']\naction: refuse\nmessage: the paint path never waits\nmatch:\n  query: '((macro_invocation macro: (identifier) @m) @call (#eq? @m \"dbg\"))'\n  at: call\nbad: ['fn f() { dbg!(1); }']\ngood: ['fn f() {}']\n";
    let session = session(&[scoped, TODO_RULE], &[], true);
    let touched = session.cwd.join("crates/tui/src/draw.rs");
    let result = |path: &Path| ToolResultObservation {
        tool_call_id: "c1".to_string(),
        tool_name: pa_types::ai::PYTHON_TOOL_NAME.to_string(),
        args: json!({"code": "..."}),
        is_error: false,
        content: Vec::new(),
        details: json!({"accessedPaths": [path.display().to_string()]}),
        host_facts: Value::Null,
        earlier_results_of_tool: 0,
    };
    session
        .feature
        .review_tool_result(&session.context, &result(&touched))
        .await;
    let reminder = session.boundary().await.expect("a reminder");
    assert!(reminder.contains("<rules-for-files>"), "{reminder}");
    assert!(
        reminder.contains(
            "tui-no-sleep [refuse, enforced; paths crates/tui/**]: the paint path never waits"
        ),
        "{reminder}"
    );
    // A rule with no `paths` (the TODO rule) is not surfaced by a path.
    assert!(!reminder.contains("todo-owner"), "{reminder}");
    // Once per session.
    session
        .feature
        .review_tool_result(&session.context, &result(&touched))
        .await;
    assert_eq!(session.boundary().await, None);
}

#[tokio::test]
async fn a_published_check_asks_the_rules_before_it_acts() {
    use pa_core::features::checks::{
        BuiltinCheck,
        CheckDecision,
        CheckHit,
        CheckInput,
        CheckPolicy,
        CheckSubject,
        register_builtin_check,
    };
    // A stand-in for pa-guards' text-search check (the rule's own
    // examples decide what it must match).
    register_builtin_check(BuiltinCheck {
        key: "guards.text-search",
        input: CheckInput::Cell,
        classify: Arc::new(|subject: &CheckSubject<'_>| {
            subject
                .text
                .contains(".find('fn ")
                .then(|| CheckHit {
                    line: 2,
                    message: "looked up by text".to_string(),
                })
                .into_iter()
                .collect()
        }),
    });
    let session = session(&[], &[], true);
    let hits = [CheckHit {
        line: 2,
        message: "looked up by text".to_string(),
    }];
    assert_eq!(
        session.feature.decide(
            &session.context,
            "guards.text-search",
            "src.find('fn x')",
            &hits
        ),
        CheckDecision::Act
    );
    assert_eq!(
        session.feature.decide(
            &session.context,
            "guards.text-search",
            "src.find('fn x')  # pa: allow-rule pa-guards-text-search -- reading a fixture",
            &hits
        ),
        CheckDecision::Relax
    );
    // A key no built-in rule names acts as always.
    assert_eq!(
        session
            .feature
            .decide(&session.context, "guards.unknown", "x", &hits),
        CheckDecision::Act
    );
    let counts = stats::read(&session.agent_dir);
    let own = counts.rules.get("pa-guards-text-search").expect("counted");
    assert_eq!((own.hits, own.refusals, own.overrides), (1, 1, 1));
}
