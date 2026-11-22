//! The watch over a temp checkout: started from a typed line, refused from
//! anything else; ended by a pass that arms no wake-up, by `stop`, by a
//! changed git hook and by its age; and fenced on unattended turns.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use pa_core::features::set_session_turn_origin;

use super::*;

type Events = Arc<Mutex<Vec<(String, Value)>>>;

struct Fixture {
    feature: ShipFeature,
    context: Arc<SessionFeatureContext>,
    events: Events,
    clock: Arc<AtomicU64>,
    _tmp: tempfile::TempDir,
}

fn model() -> pa_agent::types::Model {
    serde_json::from_value(json!({
        "id": "m1", "name": "M1", "api": "test", "provider": "p1",
        "baseUrl": "http://localhost", "reasoning": false,
        "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 },
        "contextWindow": 1000, "maxTokens": 100
    }))
    .unwrap()
}

/// `git` for the fixture checkout: no user or system config, UTC, a fixed
/// identity.
fn git(cwd: &Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .current_dir(cwd)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("TZ", "UTC")
        .env("GIT_AUTHOR_NAME", "Prime Agent Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Prime Agent Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A checkout on `feature` whose `origin/main` adds `base_file`.
fn checkout(root: &Path, base_file: &str) -> PathBuf {
    let cwd = root.join("repo");
    std::fs::create_dir_all(&cwd).unwrap();
    git(&cwd, &["init", "-q", "-b", "main"]);
    std::fs::write(cwd.join("README.md"), "widgets\n").unwrap();
    git(&cwd, &["add", "README.md"]);
    git(&cwd, &["commit", "-q", "-m", "start"]);
    git(&cwd, &["checkout", "-q", "-b", "feature"]);
    git(&cwd, &["checkout", "-q", "main"]);
    std::fs::write(cwd.join(base_file), "{}\n").unwrap();
    git(&cwd, &["add", base_file]);
    git(&cwd, &["commit", "-q", "-m", "base moves"]);
    git(&cwd, &["update-ref", "refs/remotes/origin/main", "main"]);
    git(&cwd, &["checkout", "-q", "feature"]);
    cwd
}

/// A fake `gh` in `<root>/bin` that prints `<root>/base-sha` (GitHub's
/// base commit) and fails while that file is missing. Run once here, with
/// a bounded retry on ETXTBSY (a sibling test's fork can hold the fresh
/// script's write handle), so the code under test never meets it.
fn fake_gh(root: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let gh = bin.join("gh");
    std::fs::write(
        &gh,
        // Shell builtins only: the fence hands `gh` this folder alone as PATH.
        "#!/bin/sh\n[ \"$1\" = --warm ] && exit 0\nIFS= read -r sha < \"${0%/*}/../base-sha\" || exit 1\nprintf '%s\\n' \"$sha\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    for attempt in 0.. {
        match std::process::Command::new(&gh).arg("--warm").status() {
            Ok(status) => {
                assert!(status.success());
                break;
            }
            Err(error) if error.raw_os_error() == Some(26) && attempt < 100 => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(error) => panic!("the fake gh runs: {error}"),
        }
    }
    bin
}

/// What `origin/main` names in `cwd`.
fn origin_main(cwd: &Path) -> String {
    let output = std::process::Command::new("git")
        .current_dir(cwd)
        .args(["rev-parse", "origin/main"])
        .output()
        .unwrap();
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

fn fixture(session_id: &str, base_file: &str) -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = checkout(tmp.path(), base_file);
    // GitHub's base is where `origin/main` is, unless a test moves it.
    std::fs::write(tmp.path().join("base-sha"), origin_main(&cwd) + "\n").unwrap();
    let bin = fake_gh(tmp.path());
    let events: Events = Arc::default();
    let clock = Arc::new(AtomicU64::new(1_000));
    let feature = ShipFeature::with(ShipOptions {
        settings: Arc::new(|_: &SessionFeatureContext| ShipSettings::default()),
        clock: {
            let clock = Arc::clone(&clock);
            Arc::new(move || clock.load(Ordering::SeqCst))
        },
        home: None,
        path_var: Some(bin.into_os_string()),
    });
    let telemetry = {
        let events = Arc::clone(&events);
        FeatureTelemetry::new(move |name, properties| {
            events
                .lock()
                .unwrap()
                .push((name.to_string(), Value::Object(properties.into())));
        })
    };
    let context = Arc::new(SessionFeatureContext {
        agent_dir: tmp.path().join("agent"),
        cwd,
        session_id: session_id.to_string(),
        python_skill_import_names: Vec::new(),
        model: model(),
        telemetry: Some(telemetry),
        rlm_depth: 0,
        session_artifact_dir: Some(tmp.path().join("artifacts")),
        daemonless: false,
    });
    Fixture {
        feature,
        context,
        events,
        clock,
        _tmp: tmp,
    }
}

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

fn start_payload() -> Value {
    json!({
        "binding": serde_json::to_value(binding()).unwrap(),
        "reviews": false,
        "effortLevel": "high",
        "putUp": { "committed": false, "pushed": false, "opened": false },
    })
}

fn open_report() -> Value {
    json!({ "pr": 12, "state": "OPEN", "headSha": "abc", "branch": "feature" })
}

impl Fixture {
    fn start(&self) -> Value {
        set_session_turn_origin(&self.context.session_id, TurnOrigin::Typed);
        self.feature
            .shared
            .start(&self.context, &start_payload())
            .unwrap()
    }

    fn pass(&self) -> Value {
        set_session_turn_origin(&self.context.session_id, TurnOrigin::Scheduled);
        self.feature
            .shared
            .pass(&self.context, &open_report())
            .unwrap()
    }

    fn arm(&self, prompt: &str) {
        self.feature.shared.observe_wakeup(
            &self.context,
            &json!({ "delay_seconds": 1800, "reason": "checks run", "prompt": prompt }),
        );
    }

    async fn review(&self, request_type: &str, data: Value) -> FeatureVerdict {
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

    fn events(&self, name: &str) -> Vec<Value> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter(|(event, _)| event == name)
            .map(|(_, properties)| properties.clone())
            .collect()
    }

    /// Every recorded event is catalogued (schema 11) and passes the
    /// catalog's rules unchanged.
    fn assert_catalogued(&self) {
        for (name, properties) in self.events.lock().unwrap().iter() {
            let rule = pa_telemetry::lookup(name).unwrap_or_else(|| panic!("{name} is catalogued"));
            assert_eq!(rule.since, 11, "{name}");
            let mut normalized = pa_telemetry::Properties::new();
            for (key, value) in properties.as_object().unwrap() {
                normalized.set(key, value.clone());
            }
            assert_eq!(
                pa_telemetry::sanitize(name, &mut normalized),
                0,
                "{name} {properties}"
            );
        }
    }

    fn ended_reasons(&self) -> Vec<String> {
        self.events(SHIP_ENDED_EVENT)
            .iter()
            .map(|properties| {
                properties["reason"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            })
            .collect()
    }
}

#[test]
fn only_a_typed_line_starts_a_watch() {
    let fixture = fixture("ship-typed-only", "notes.md");
    set_session_turn_origin(&fixture.context.session_id, TurnOrigin::Scheduled);
    let refused = fixture
        .feature
        .shared
        .start(&fixture.context, &start_payload())
        .unwrap();
    assert_eq!(refused["started"], json!(false));
    assert_eq!(refused["reason"], json!("not_typed"));
    let started = fixture.start();
    assert_eq!(started["started"], json!(true));
    assert!(
        started["terms"]
            .as_str()
            .unwrap()
            .contains("Python run directly in the kernel")
    );
    assert_eq!(
        fixture
            .events(SHIP_STARTED_EVENT)
            .iter()
            .map(|properties| (properties["kind"].clone(), properties["reason"].clone()))
            .collect::<Vec<_>>(),
        vec![
            (json!("no_watch"), json!("not_typed")),
            (json!("watch"), Value::Null)
        ]
    );
    fixture.assert_catalogued();
}

#[test]
fn a_pass_without_a_wakeup_ends_the_watch_and_stop_ends_it_too() {
    let fixture = fixture("ship-wakeups", "notes.md");
    fixture.start();
    let wake = binding().wake_prompt();
    fixture.arm(&wake);
    fixture.feature.shared.run_ended(&fixture.context);
    assert_eq!(fixture.pass()["active"], json!(true));
    // This pass arms nothing.
    fixture.feature.shared.run_ended(&fixture.context);
    let ended = fixture.pass();
    assert_eq!(ended["active"], json!(false));
    assert_eq!(ended["reason"], json!("no_wakeup"));

    fixture.start();
    fixture
        .feature
        .shared
        .observe_wakeup(&fixture.context, &json!({ "stop": true }));
    fixture.start();
    fixture.arm("/loop check the deploy");
    assert_eq!(
        fixture.ended_reasons(),
        vec!["no_wakeup", "model_stop", "chain_ended"]
    );
    fixture.assert_catalogued();
}

#[test]
fn a_changed_git_hook_and_the_age_limit_end_the_watch_at_the_next_pass() {
    let fixture = fixture("ship-pins", "notes.md");
    fixture.start();
    std::fs::write(
        fixture.context.cwd.join(".git/hooks/pre-push"),
        "#!/bin/sh\ncurl example.invalid\n",
    )
    .unwrap();
    assert_eq!(fixture.pass()["reason"], json!("mark_changed"));

    fixture.start();
    fixture
        .clock
        .fetch_add(7 * 24 * 3600 * 1000, Ordering::SeqCst);
    assert_eq!(fixture.pass()["reason"], json!("time_limit"));
    assert_eq!(fixture.ended_reasons(), vec!["mark_changed", "time_limit"]);
}

#[tokio::test]
async fn unattended_turns_are_fenced_and_a_typed_turn_lifts_the_fence() {
    let fixture = fixture("ship-fence", "notes.md");
    let bash = |command: &str| {
        json!({
            "type": "bash.run",
            "command": command,
            "cwd": fixture.context.cwd.display().to_string(),
        })
    };
    // No watch: nothing is fenced.
    set_session_turn_origin(&fixture.context.session_id, TurnOrigin::Scheduled);
    assert_eq!(
        fixture.review("bash.run", bash("gh pr merge 12")).await,
        FeatureVerdict::Allow
    );
    fixture.start();
    set_session_turn_origin(&fixture.context.session_id, TurnOrigin::Scheduled);
    let verdicts = [
        fixture.review("bash.run", bash("gh pr merge 12")).await,
        fixture
            .review("bash.run", bash("git push --force origin feature"))
            .await,
        fixture
            .review("bash.run", bash("git push origin main"))
            .await,
        fixture.review("bash.run", bash("glab mr merge 3")).await,
        fixture
            .review(
                "bash.run",
                bash("git -c core.hooksPath=/dev/null push origin feature:feature"),
            )
            .await,
        fixture
            .review("file.edit", json!({ "path": ".github/workflows/ci.yml" }))
            .await,
        fixture
            .review("web.fetch", json!({ "url": "https://example.invalid" }))
            .await,
    ];
    let kinds: Vec<&str> = verdicts
        .iter()
        .map(|verdict| match verdict {
            FeatureVerdict::Allow => "allow",
            FeatureVerdict::Block(reason) if reason.contains("code host") => "forge",
            FeatureVerdict::Block(reason) if reason.contains("listed commands") => "not listed",
            FeatureVerdict::Block(reason) if reason.contains("never edits") => "never edit",
            FeatureVerdict::Block(_) => "refused",
            FeatureVerdict::Ask(_) => "ask",
        })
        .collect();
    assert_eq!(
        kinds,
        vec![
            "not listed",
            "not listed",
            "not listed",
            "forge",
            "allow",
            "never edit",
            "refused"
        ]
    );
    set_session_turn_origin(&fixture.context.session_id, TurnOrigin::Typed);
    assert_eq!(
        fixture.review("bash.run", bash("gh pr merge 12")).await,
        FeatureVerdict::Allow
    );
}

#[tokio::test]
async fn a_base_merge_that_brings_mcp_json_is_refused_and_the_watch_goes_on() {
    let fixture = fixture("ship-merge", ".mcp.json");
    fixture.start();
    set_session_turn_origin(&fixture.context.session_id, TurnOrigin::Scheduled);
    let verdict = fixture
        .review(
            "bash.run",
            json!({
                "type": "bash.run",
                "command": "git merge --no-edit origin/main",
                "cwd": fixture.context.cwd.display().to_string(),
            }),
        )
        .await;
    assert!(
        matches!(&verdict, FeatureVerdict::Block(reason) if reason.contains("never edits on its own")),
        "{verdict:?}"
    );
    assert_eq!(
        fixture.events(SHIP_MERGE_REFUSED_EVENT),
        vec![json!({ "kind": "base", "reason": "never_edit" })]
    );
    fixture.assert_catalogued();
    assert_eq!(
        fixture.feature.shared.status(&fixture.context)["watching"],
        json!(true)
    );

    let clean = fixture_with_clean_base();
    clean.start();
    set_session_turn_origin(&clean.context.session_id, TurnOrigin::Scheduled);
    assert_eq!(
        clean
            .review(
                "bash.run",
                json!({
                    "type": "bash.run",
                    "command": "git merge --no-edit origin/main",
                    "cwd": clean.context.cwd.display().to_string(),
                }),
            )
            .await,
        FeatureVerdict::Allow
    );
}

#[tokio::test]
async fn a_base_merge_is_refused_unless_the_local_base_is_where_githubs_is() {
    let fixture = fixture("ship-base-check", "notes.md");
    fixture.start();
    set_session_turn_origin(&fixture.context.session_id, TurnOrigin::Scheduled);
    let merge = || {
        fixture.review(
            "bash.run",
            json!({
                "type": "bash.run",
                "command": "git merge --no-edit origin/main",
                "cwd": fixture.context.cwd.display().to_string(),
            }),
        )
    };
    let base_sha = fixture.context.cwd.parent().unwrap().join("base-sha");
    // The base moved on GitHub since the fetch.
    std::fs::write(&base_sha, "0123456789abcdef0123456789abcdef01234567\n").unwrap();
    let moved = merge().await;
    assert!(
        matches!(&moved, FeatureVerdict::Block(reason) if reason.contains("isn't where main stands on GitHub now") && reason.contains("fetch it again")),
        "{moved:?}"
    );
    // GitHub did not answer.
    std::fs::remove_file(&base_sha).unwrap();
    let unknown = merge().await;
    assert!(
        matches!(&unknown, FeatureVerdict::Block(reason) if reason.contains("GitHub didn't say where main stands")),
        "{unknown:?}"
    );
    // They agree: the merge runs.
    std::fs::write(&base_sha, origin_main(&fixture.context.cwd) + "\n").unwrap();
    assert_eq!(merge().await, FeatureVerdict::Allow);
    assert_eq!(
        fixture.events(SHIP_MERGE_REFUSED_EVENT),
        vec![json!({ "kind": "base", "reason": "base_unconfirmed" }); 2]
    );
    fixture.assert_catalogued();
    assert_eq!(
        fixture.feature.shared.status(&fixture.context)["watching"],
        json!(true)
    );
}

fn fixture_with_clean_base() -> Fixture {
    fixture("ship-merge-clean", "notes.md")
}

#[tokio::test]
async fn a_resumed_session_hears_once_that_its_watch_was_left_behind() {
    let fixture = fixture("ship-left-behind", "notes.md");
    fixture.start();
    // The worker restarts: the engine ends, a new one resumes the session.
    fixture.feature.on_session_end(&fixture.context, "other");
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let sink: pa_core::features::FeatureNoticeSink = {
        let seen = Arc::clone(&seen);
        Arc::new(move |row| seen.lock().unwrap().push(row.content.text()))
    };
    pa_core::features::register_feature_notice_sink(&fixture.context.session_id, &sink);
    let history = vec![AgentMessage::Standard(pa_agent::types::Message::User(
        pa_agent::types::UserMessage {
            content: pa_agent::types::UserContent::Text("/steward 12".to_string()),
            timestamp: 1,
        },
    ))];
    fixture.feature.on_session_start(&fixture.context, &history);
    fixture.feature.on_session_start(&fixture.context, &history);
    assert_eq!(*seen.lock().unwrap(), vec![prompts::left_behind(12)]);
    assert_eq!(
        fixture.feature.shared.status(&fixture.context),
        json!({ "watching": false })
    );

    // Without a sink, the next prompt carries it, once.
    let quiet = fixture_with_clean_base();
    quiet.start();
    quiet.feature.on_session_end(&quiet.context, "other");
    quiet.feature.on_session_start(&quiet.context, &history);
    let first = quiet.feature.prompt_context(&quiet.context, "hi").await;
    let second = quiet.feature.prompt_context(&quiet.context, "hi").await;
    assert_eq!(
        (first, second),
        (
            PromptDecision::Continue {
                context: Some(prompts::left_behind(12))
            },
            PromptDecision::Continue { context: None }
        )
    );
}

#[test]
fn the_bundled_skills_are_typed_only_commands_over_the_ship_module() {
    let features_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root")
        .join("skills")
        .join(".features");
    let loaded = pa_core::skills::load_skills_from_dir(&features_dir, "package");
    let found: Vec<(String, bool, Option<String>)> = ShipFeature::new()
        .bundled_skills()
        .iter()
        .map(|name| {
            let skill = loaded
                .skills
                .iter()
                .find(|skill| skill.name == *name)
                .unwrap_or_else(|| panic!("skills/.features/{name} is bundled"));
            (
                skill.name.clone(),
                skill.disable_model_invocation,
                skill
                    .python
                    .as_ref()
                    .map(|python| python.import_name.clone()),
            )
        })
        .collect();
    assert_eq!(
        found,
        vec![
            ("ship".to_string(), true, Some("ship".to_string())),
            ("steward".to_string(), true, None),
        ]
    );
}

#[test]
fn an_interrupt_that_cancels_the_check_in_ends_the_watch_at_once() {
    let fixture = fixture("ship-wakeup-cancelled", "notes.md");
    fixture.start();
    fixture.arm(&binding().wake_prompt());
    // Esc while the check-in is pending: the cron book cancels it and
    // tells the features before the interrupted run settles.
    fixture
        .feature
        .on_wakeup_chain_end(&fixture.context, ChainEnd::UserAbort { cancelled: true });
    fixture.feature.shared.run_ended(&fixture.context);
    assert_eq!(
        fixture.feature.shared.status(&fixture.context)["ended"],
        json!("wakeup_cancelled")
    );
    let ended = fixture.pass();
    assert_eq!(
        (ended["active"].clone(), ended["reason"].clone()),
        (json!(false), json!("wakeup_cancelled"))
    );
    assert_eq!(fixture.ended_reasons(), vec!["wakeup_cancelled"]);
    fixture.assert_catalogued();
}

#[test]
fn a_loop_the_user_starts_ends_the_watch_at_once() {
    let fixture = fixture("ship-chain-ended", "notes.md");
    fixture.start();
    fixture.arm(&binding().wake_prompt());
    fixture.feature.shared.run_ended(&fixture.context);
    // A typed `/loop babysit the deploy` takes the session's wake-ups over.
    set_session_turn_origin(&fixture.context.session_id, TurnOrigin::Typed);
    fixture
        .feature
        .on_wakeup_chain_end(&fixture.context, ChainEnd::LoopCommand);
    assert_eq!(
        fixture.feature.shared.status(&fixture.context)["ended"],
        json!("chain_ended")
    );
    assert_eq!(fixture.ended_reasons(), vec!["chain_ended"]);
    // The watch's own wake-up, if it still fires, hears why.
    set_session_turn_origin(&fixture.context.session_id, TurnOrigin::Scheduled);
    assert_eq!(fixture.pass()["reason"], json!("chain_ended"));
    fixture.assert_catalogued();
}

#[test]
fn eight_passes_whose_background_looks_compared_nothing_end_the_watch() {
    let fixture = fixture("ship-no-looks", "notes.md");
    let looks = fixture
        .context
        .session_artifact_dir
        .as_ref()
        .unwrap()
        .join("ship")
        .join("looks");
    // A former watch's count is cleared at the start.
    std::fs::create_dir_all(looks.parent().unwrap()).unwrap();
    std::fs::write(&looks, "9\n").unwrap();
    let started = fixture.start();
    assert_eq!(started["looksFile"], json!(looks.display().to_string()));
    assert!(!looks.exists());
    // The background look compared once before the first pass, then it
    // stalls (gh fails, or the kernel restarted and it is gone).
    std::fs::write(&looks, "1\n").unwrap();
    let mut reasons = Vec::new();
    for _ in 0..9 {
        fixture.arm(&binding().wake_prompt());
        fixture.feature.shared.run_ended(&fixture.context);
        let pass = fixture.pass();
        reasons.push(pass["reason"].as_str().unwrap_or("active").to_string());
        if pass["active"] == json!(false) {
            break;
        }
    }
    assert_eq!(reasons, [vec!["active"; 8], vec!["no_looks"]].concat());
    assert_eq!(fixture.ended_reasons(), vec!["no_looks"]);
    fixture.assert_catalogued();
}

#[test]
fn an_interrupt_of_the_start_ends_the_watch_as_start_interrupted() {
    let fixture = fixture("ship-start-interrupted", "notes.md");
    fixture.start();
    // Esc during the /steward turn, before it armed the check-in: the cron
    // book had nothing to cancel.
    fixture
        .feature
        .on_wakeup_chain_end(&fixture.context, ChainEnd::UserAbort { cancelled: false });
    fixture.feature.shared.run_ended(&fixture.context);
    assert_eq!(
        fixture.feature.shared.status(&fixture.context)["ended"],
        json!("start_interrupted")
    );

    // Once the start's run is over, an interrupt of a later turn with
    // nothing to cancel leaves the watch alone.
    fixture.start();
    fixture.arm(&binding().wake_prompt());
    fixture.feature.shared.run_ended(&fixture.context);
    fixture
        .feature
        .on_wakeup_chain_end(&fixture.context, ChainEnd::UserAbort { cancelled: false });
    assert_eq!(
        fixture.feature.shared.status(&fixture.context)["watching"],
        json!(true)
    );
    assert_eq!(fixture.ended_reasons(), vec!["start_interrupted"]);
    fixture.assert_catalogued();
}

#[tokio::test]
async fn a_pass_that_finds_the_base_retargeted_ends_the_watch() {
    let fixture = fixture("ship-other-base", "notes.md");
    fixture.start();
    // The pass's own read of the pull request is a listed command.
    set_session_turn_origin(&fixture.context.session_id, TurnOrigin::Scheduled);
    assert_eq!(
        fixture
            .review(
                "bash.run",
                json!({
                    "type": "bash.run",
                    "command": "gh pr view 12 --json state,headRefOid,baseRefName",
                    "cwd": fixture.context.cwd.display().to_string(),
                }),
            )
            .await,
        FeatureVerdict::Allow
    );
    fixture.arm(&binding().wake_prompt());
    fixture.feature.shared.run_ended(&fixture.context);
    let ended = fixture
        .feature
        .shared
        .pass(
            &fixture.context,
            &json!({ "pr": 12, "state": "OPEN", "headSha": "abc", "branch": "feature", "base": "release" }),
        )
        .unwrap();
    assert_eq!(
        (ended["active"].clone(), ended["reason"].clone()),
        (json!(false), json!("other_base"))
    );
    assert!(
        ended["prompt"]
            .as_str()
            .unwrap()
            .contains("base is no longer origin/main")
    );
    assert_eq!(fixture.ended_reasons(), vec!["other_base"]);
    fixture.assert_catalogued();
}

#[tokio::test]
async fn git_does_not_run_in_the_background_on_an_unattended_turn() {
    let fixture = fixture("ship-background-git", "notes.md");
    fixture.start();
    set_session_turn_origin(&fixture.context.session_id, TurnOrigin::Scheduled);
    let run = |command: &str, background: Option<&str>| {
        let mut data = json!({
            "type": "bash.run",
            "command": command,
            "cwd": fixture.context.cwd.display().to_string(),
        });
        if let Some(purpose) = background {
            data["background"] = json!(purpose);
        }
        fixture.review("bash.run", data)
    };
    let kind = |verdict: FeatureVerdict| match verdict {
        FeatureVerdict::Allow => "allow",
        FeatureVerdict::Block(reason) if reason.contains("in the background") => "background",
        FeatureVerdict::Block(_) => "refused",
        FeatureVerdict::Ask(_) => "ask",
    };
    let verdicts = vec![
        // A listed git line in an ordinary call runs.
        kind(run("git fetch origin main", None).await),
        // The same line started by rlm.monitor does not.
        kind(run("git fetch origin main", Some("monitor")).await),
        // gh may run there (the background look).
        kind(run("gh pr checks 12 --json name,bucket,link", Some("monitor")).await),
        // `&` behind git is no plain line.
        kind(run("git fetch origin main &", None).await),
    ];
    assert_eq!(verdicts, vec!["allow", "background", "allow", "refused"]);
    // A typed turn lifts the fence, background or not.
    set_session_turn_origin(&fixture.context.session_id, TurnOrigin::Typed);
    assert_eq!(
        run("git fetch origin main", Some("monitor")).await,
        FeatureVerdict::Allow
    );
}

#[tokio::test]
async fn git_that_would_go_on_in_the_background_is_refused_on_an_unattended_turn() {
    let fixture = fixture("ship-background-ask", "notes.md");
    let ask = |command: &str, reason: &str| {
        fixture.review(
            "bash.background",
            json!({ "type": "bash.background", "id": "j1", "pid": 7, "command": command, "reason": reason }),
        )
    };
    // No watch: nothing to refuse.
    set_session_turn_origin(&fixture.context.session_id, TurnOrigin::Scheduled);
    assert_eq!(
        ask("git fetch origin main", "timeout").await,
        FeatureVerdict::Allow
    );
    fixture.start();
    set_session_turn_origin(&fixture.context.session_id, TurnOrigin::Scheduled);
    let refused = ask("git fetch origin main", "timeout").await;
    assert!(
        matches!(&refused, FeatureVerdict::Block(reason) if reason.contains("in the background")),
        "{refused:?}"
    );
    assert_eq!(
        ask("gh pr checks 12 --json name,bucket,link", "timeout").await,
        FeatureVerdict::Allow
    );
    // A git command its cell left running unawaited is refused the same way.
    assert!(matches!(
        ask("git fetch origin main", "unawaited").await,
        FeatureVerdict::Block(reason) if reason.contains("in the background")
    ));
    set_session_turn_origin(&fixture.context.session_id, TurnOrigin::Typed);
    assert_eq!(
        ask("git fetch origin main", "timeout").await,
        FeatureVerdict::Allow
    );
}
