//! The parsers against real output (from the 2026-12-01 session-error
//! mining) and the false positives they must skip.

use serde_json::json;

use super::*;

fn keys(errors: &[KeyedError]) -> Vec<&str> {
    errors.iter().map(|error| error.key.as_str()).collect()
}

const E0433_CHRONO: &str = "    Checking pa-cli v0.10.3 (/home/cole/RustProjects/forks/prime-agent/crates/pa-cli)
error[E0433]: failed to resolve: use of unresolved module or unlinked crate `chrono`
   --> crates/pa-cli/src/routines_command.rs:214:21
    |
214 |         let today = chrono::Local::now();
    |                     ^^^^^^ use of unresolved module or unlinked crate `chrono`
    |
    = help: if you wanted to use a crate named `chrono`, use `cargo add chrono` to add it to your `Cargo.toml`

For more information about this error, try `rustc --explain E0433`.
error: could not compile `pa-cli` (lib) due to 1 previous error
";

const E0308_PA_CORE: &str = "    Checking pa-core v0.10.3 (/home/cole/RustProjects/forks/prime-agent/crates/pa-core)
error[E0308]: mismatched types
   --> crates/pa-core/src/recipe.rs:132:9
    |
126 |     pub fn run_build(&self, project: &Path) -> io::Result<()> {
    |                                                -------------- expected `std::result::Result<(), std::io::Error>` because of return type
...
132 |         run_script(script, project, \"build\")
    |         ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^ expected `Result<(), Error>`, found `Result<bool, Error>`
    |
    = note: expected enum `Result<(), _>`
               found enum `Result<bool, _>`

For more information about this error, try `rustc --explain E0308`.
error: could not compile `pa-core` (lib) due to 1 previous error
";

const E0599_SINGLE_CRATE: &str = "error[E0599]: no method named `alloc_identifier_name` found for struct `AstBuilder<'a>` in the current scope
  --> src/transform/rename.rs:88:30
   |
88 |         let ident = self.ast.alloc_identifier_name(SPAN, name);
   |                              ^^^^^^^^^^^^^^^^^^^^^
   |
error: could not compile `js-beautify-rs` (lib) due to 1 previous error
";

const CLIPPY_ERS: &str = "error: binding's name is too similar to existing binding
    --> crates/ers-core/src/matcher.rs:1247:17
     |
1247 |             let year_only_vouches = evidence.agrees_on_dob
     |                 ^^^^^^^^^^^^^^^^^
     |
note: existing binding defined here
    --> crates/ers-core/src/matcher.rs:1195:13
     |
1195 |         let year_only_vouched = |&(idx_a, idx_b, m): &(usize, usize, &MatchResult)| {
     |             ^^^^^^^^^^^^^^^^^
     = help: for further information visit https://rust-lang.github.io/rust-clippy/rust-1.98.0/index.html#similar_names
     = note: `-D clippy::similar-names` implied by `-D warnings`

error: this could be a `const fn`
    --> crates/ers-core/src/comparison.rs:1042:1
     |
1042 | / fn has_place(r: &PreparedRecord) -> bool {
1043 | |     r.zip.is_some() || r.raw.city.is_some() || r.phone.is_some() || r.email.is_some()
1044 | | }
     | |_^
     |
     = help: for further information visit https://rust-lang.github.io/rust-clippy/rust-1.98.0/index.html#missing_const_for_fn
     = note: `-D clippy::missing-const-for-fn` implied by `-D warnings`
     = help: to override `-D warnings` add `#[allow(clippy::missing_const_for_fn)]`

error: could not compile `ers-core` (lib) due to 2 previous errors
";

const CLIPPY_LEVEL_ONLY: &str = "error: item in documentation is missing backticks
  --> crates/pa-ledger/src/episode.rs:12:9
   |
12 | /// The PreparedRecord row.
   |         ^^^^^^^^^^^^^^
   |
   = note: `-D clippy::doc-markdown` implied by `-D clippy::pedantic`

error: could not compile `pa-ledger` (lib) due to 1 previous error
";

const CLIPPY_WARNING: &str = "warning: this could be a `const fn`
  --> src/lib.rs:3:1
   |
   = help: for further information visit https://rust-lang.github.io/rust-clippy/master/index.html#missing_const_for_fn
warning: `demo` (lib) generated 1 warning
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.31s
";

const RUSTFMT: &str =
    "Diff in /home/cole/RustProjects/active/anthropic/anthropic-napi/src/lib.rs:27:
 use anthropic::access::{AccessErrorKind, AccessRequest};
 use anthropic::keepalive::{
-    KeepAliveLeaseOutcome,
-    KeepAliveOptions,
+    KeepAliveLeaseOutcome, KeepAliveOptions,
 };
Diff in /home/cole/RustProjects/active/anthropic/anthropic-napi/src/lib.rs:37:
 use anthropic::{
";

const CARGO_TEST: &str = "     Running unittests src/lib.rs (/home/cole/RustProjects/forks/target/debug/deps/pa_core-6d1b0bd1a9fcbd0e)

running 3 tests
test skills::registry::tests::a_global_disable_hides_the_skill ... ok
test skills::registry::tests::a_fully_enabled_entry_is_removed ... FAILED
test skills::registry::tests::a_project_override_shows_it ... FAILED

failures:

---- skills::registry::tests::a_fully_enabled_entry_is_removed stdout ----

thread 'skills::registry::tests::a_fully_enabled_entry_is_removed' (3277254) panicked at crates/pa-core/src/skills/registry.rs:207:9:
a clean entry is removed
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace

---- skills::registry::tests::a_project_override_shows_it stdout ----

thread 'skills::registry::tests::a_project_override_shows_it' (3277255) panicked at crates/pa-core/src/skills/registry.rs:230:9:
assertion `left == right` failed

failures:
    skills::registry::tests::a_fully_enabled_entry_is_removed
    skills::registry::tests::a_project_override_shows_it

test result: FAILED. 1 passed; 2 failed; 0 ignored; 0 measured; 4 filtered out; finished in 0.16s

error: test failed, to rerun pass `-p pa-core --lib`
";

const PUSH_FETCH_FIRST: &str = "pre-push: running cargo check...
pre-push: cargo check passed
To github.com:coleleavitt/unlace.git
 ! [rejected]              master -> master (fetch first)
error: failed to push some refs to 'github.com:coleleavitt/unlace.git'
hint: Updates were rejected because the remote contains work that you do not
";

const PUSH_NON_FF: &str = "To /home/cole/RustProjects/active/ckl-wt-pr
 ! [rejected]        publish -> main (non-fast-forward)
error: failed to push some refs to '/home/cole/RustProjects/active/ckl-wt-pr'
";

const UNKNOWN_REVISION: &str =
    "fatal: ambiguous argument '48169e0c': unknown revision or path not in the working tree.
Use '--' to separate paths from revisions, like this:
'git <command> [<revision>...] -- [<file>...]'
";

const CONFLICT: &str = "Auto-merging CHANGELOG.md
CONFLICT (content): Merge conflict in CHANGELOG.md
Recorded preimage for 'CHANGELOG.md'
Automatic merge failed; fix conflicts and then commit the result.
";

#[test]
fn rustc_keeps_code_subject_and_crate() {
    let errors = command_errors(
        "cd ~/RustProjects/forks/prime-agent && CARGO_TARGET_DIR=/tmp/t cargo check --locked -p pa-cli",
        101,
        E0433_CHRONO,
    );
    assert_eq!(keys(&errors), ["rustc:E0433:unlinked-crate:chrono@pa-cli"]);
    assert_eq!(errors[0].kind, kinds::CARGO_COMPILE);
    assert_eq!(
        errors[0].path.as_deref(),
        Some("crates/pa-cli/src/routines_command.rs")
    );
    assert!(errors[0].excerpt.contains("chrono::Local::now()"));

    let errors = command_errors("cargo build", 101, E0308_PA_CORE);
    assert_eq!(keys(&errors), ["rustc:E0308@pa-core"]);

    // Outside a workspace the package comes from the summary line; the
    // generics and lifetimes of a type are not part of the key.
    let errors = command_errors("cargo test --no-run", 101, E0599_SINGLE_CRATE);
    assert_eq!(
        keys(&errors),
        ["rustc:E0599:no-method:alloc_identifier_name:AstBuilder@js-beautify-rs"]
    );
}

#[test]
fn rustc_needs_the_location_line() {
    // A message about an error code, without its location, is not a compile.
    let output = "error[E0308]: mismatched types\nsee the error index for details\n";
    assert!(command_errors("cargo check", 101, output).is_empty());
}

#[test]
fn keys_are_stable_across_runs_of_one_bug() {
    // The same error at another line, another column and another checkout.
    let moved = E0433_CHRONO
        .replace("routines_command.rs:214:21", "routines_command.rs:231:17")
        .replace("214 |", "231 |");
    let first = command_errors("cargo check", 101, E0433_CHRONO);
    let second = command_errors("cargo clippy --all-targets 2>&1 | tail -40", 0, &moved);
    assert_eq!(keys(&first), keys(&second));
    // Another subject is another key.
    let other = command_errors("cargo check", 101, &E0433_CHRONO.replace("chrono", "uuid"));
    assert_ne!(keys(&first), keys(&other));
}

#[test]
fn clippy_lint_names_from_url_or_level_note() {
    let errors = command_errors(
        "cargo clippy --locked -p ers-core --all-targets -- -D warnings",
        101,
        CLIPPY_ERS,
    );
    assert_eq!(
        keys(&errors),
        ["clippy:similar_names", "clippy:missing_const_for_fn"]
    );
    assert_eq!(
        errors[0].path.as_deref(),
        Some("crates/ers-core/src/matcher.rs")
    );
    let errors = command_errors(
        "cargo clippy -p pa-ledger -- -D warnings",
        101,
        CLIPPY_LEVEL_ONLY,
    );
    assert_eq!(keys(&errors), ["clippy:doc_markdown"]);
}

#[test]
fn clippy_warnings_that_did_not_fail_are_skipped() {
    assert!(command_errors("cargo clippy", 0, CLIPPY_WARNING).is_empty());
    // Through a pipe the status says nothing; a warning still does not count.
    assert!(command_errors("cargo clippy 2>&1 | tail -20", 0, CLIPPY_WARNING).is_empty());
}

#[test]
fn clippy_text_in_another_tool_is_not_a_lint() {
    // A fetched clippy page (prose with the lint URL) in a curl's output.
    let page = "error: this lint is about\n = help: for further information visit https://rust-lang.github.io/rust-clippy/master/index.html#large_unopt_stack_frames\n";
    assert!(command_errors("curl -s https://example.com/lints | head -50", 0, page).is_empty());
}

#[test]
fn rustfmt_diff_is_one_key_per_run() {
    let errors = command_errors("cargo fmt --all -- --check", 1, RUSTFMT);
    assert_eq!(keys(&errors), ["rustfmt:diff"]);
    assert_eq!(errors[0].kind, kinds::RUSTFMT);
    assert!(errors[0].excerpt.contains("KeepAliveLeaseOutcome"));
    assert!(!errors[0].excerpt.contains(":37:"));
}

#[test]
fn cargo_test_failures_are_keyed_per_test() {
    let errors = command_errors(
        "cargo test --locked -p pa-core skills::registry",
        101,
        CARGO_TEST,
    );
    assert_eq!(
        keys(&errors),
        [
            "cargo-test:pa-core:skills::registry::tests::a_fully_enabled_entry_is_removed",
            "cargo-test:pa-core:skills::registry::tests::a_project_override_shows_it",
        ]
    );
    assert_eq!(
        errors[0].path.as_deref(),
        Some("crates/pa-core/src/skills/registry.rs")
    );
    assert!(errors[0].excerpt.contains("a clean entry is removed"));
    // Without the rerun hint the binary names the package, wherever cargo
    // put it.
    let cut = CARGO_TEST.replace("error: test failed, to rerun pass `-p pa-core --lib`", "");
    let errors = command_errors("cargo test 2>&1 | tail -60", 0, &cut);
    assert!(errors[0].key.starts_with("cargo-test:pa-core:"));
    let moved = cut.replace(
        "/home/cole/RustProjects/forks/target/debug/deps/pa_core-6d1b0bd1a9fcbd0e",
        "/home/u/.cargo-targets/x/debug/build/pa-core/2e07462efdc4052e/out/pa_core-2e07462efdc4052e",
    );
    let errors = command_errors("cargo test 2>&1 | tail -60", 0, &moved);
    assert!(errors[0].key.starts_with("cargo-test:pa-core:"));
}

#[test]
fn git_push_revision_and_conflicts() {
    assert_eq!(
        keys(&command_errors(
            "git push origin master",
            1,
            PUSH_FETCH_FIRST
        )),
        ["git:push-rejected:fetch-first"]
    );
    assert_eq!(
        keys(&command_errors(
            "git push fork publish:main",
            1,
            PUSH_NON_FF
        )),
        ["git:push-rejected:non-fast-forward"]
    );
    // A hash is not part of the key; a branch name is.
    assert_eq!(
        keys(&command_errors(
            "git log --oneline 48169e0c -3",
            128,
            UNKNOWN_REVISION
        )),
        ["git:unknown-revision"]
    );
    let named = UNKNOWN_REVISION.replace("48169e0c", "fork/coleleavitt");
    assert_eq!(
        keys(&command_errors("git diff fork/coleleavitt", 128, &named)),
        ["git:unknown-revision:fork/coleleavitt"]
    );
    assert_eq!(
        keys(&command_errors("git merge upstream/main", 1, CONFLICT)),
        ["git:merge-conflict:CHANGELOG.md"]
    );
    // git's messages in another program's output are not git's failures.
    assert!(command_errors("cat notes.txt; false", 1, CONFLICT).is_empty());
}

#[test]
fn command_not_found_only_for_a_program_the_command_runs() {
    let output = "/bin/bash: line 4: dpkg-deb: command not found\n---contents\n";
    let errors = command_errors(
        "dpkg-deb -x grok.deb /tmp/x && ls /tmp/x; echo ---contents",
        127,
        output,
    );
    assert_eq!(keys(&errors), ["shell:command-not-found:dpkg-deb"]);
    assert_eq!(errors[0].kind, "exec:dpkg-deb");
    // The phrase inside a file a search printed.
    let matches = "notes.md:12:bash: foo: command not found\n";
    assert!(command_errors("rg 'command not found' notes.md | head", 0, matches).is_empty());
    assert!(command_errors("grep -n foo notes.md", 1, "").is_empty());
}

#[test]
fn unknown_flag_names_the_program_and_the_flag() {
    let output = "error: unexpected argument '--raw-image' found\n\n  tip: to pass '--raw-image' as a value, use '-- --raw-image'\n\nUsage: unlace disassemble [OPTIONS] <INPUT>\n";
    let errors = command_errors(
        "~/.cargo/bin/unlace disassemble --raw-image fw.bin | head -40",
        0,
        output,
    );
    assert_eq!(keys(&errors), ["cli:unlace:unknown-flag:--raw-image"]);
}

#[test]
fn a_panicking_workspace_binary_names_its_crate() {
    let output = "thread 'main' panicked at crates/pa-core/src/session_engine/mod.rs:812:14:\ncalled `Option::unwrap()` on a `None` value\n";
    let errors = command_errors("./target/debug/prime-agent -p hi", 101, output);
    assert_eq!(keys(&errors), ["panic:pa-core:session_engine/mod.rs"]);
    // A registry crate names itself; otherwise the program that ran, not
    // the `git` before it or the filter after it.
    let registry = "thread 'main' (7) panicked at /home/u/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/oxc_ast-0.158.0/src/generated/get_id.rs:82:33:\nindex out of bounds\n";
    let errors = command_errors("jsbeautify x.js | tail -20", 0, registry);
    assert_eq!(keys(&errors), ["panic:oxc_ast:generated/get_id.rs"]);
    let local = "thread 'main' (710645) panicked at src/slop_guard.rs:1066:40:\nend byte index 21 is not a char boundary\n";
    let errors = command_errors("git stash list && slopguard check src | head", 0, local);
    assert_eq!(keys(&errors), ["panic:slopguard:slop_guard.rs"]);
    let windows = "thread 'main' (7280) panicked at crates\\ipatool-appstore\\src\\download_macos\\mod.rs:405:5:\nboom\n";
    let errors = command_errors("ipatool download", 101, windows);
    assert_eq!(
        keys(&errors),
        ["panic:ipatool-appstore:download_macos/mod.rs"]
    );
}

#[test]
fn a_clean_reliable_run_reports_nothing() {
    assert!(command_errors("cargo test -p pa-core", 0, CARGO_TEST).is_empty());
}

#[test]
fn shell_lines_split_into_commands() {
    let line = parse_shell_line(
        "cd /x && RUST_LOG=debug timeout 600 cargo +nightly test -p a 2>&1 | tail -50",
    );
    let programs: Vec<&str> = line.segments.iter().map(|s| s.program.as_str()).collect();
    assert_eq!(programs, ["cargo", "tail"]);
    assert!(!line.exit_is_reliable);
    assert!(parse_shell_line("cd /x && cargo fmt && cargo clippy -- -D warnings").exit_is_reliable);
    assert!(parse_shell_line("cd /x; cargo test\n").exit_is_reliable);
    assert!(!parse_shell_line("cargo test || true").exit_is_reliable);
    assert!(!parse_shell_line("cargo test; echo done").exit_is_reliable);
    assert_eq!(
        command_kinds("git -C ../repo push origin HEAD && cargo clippy"),
        [
            "exec:git",
            "git-push",
            "exec:cargo",
            "cargo-compile",
            "cargo-clippy"
        ]
    );
    assert!(runs_formatter(
        "cd crates/pa-ledger && cargo fmt -p pa-ledger"
    ));
    assert!(!runs_formatter("cargo fmt --all -- --check"));
    assert!(runs_formatter("ruff format src"));
}

fn cell<'a>(code: &'a str, details: &'a serde_json::Value) -> CellFacts<'a> {
    CellFacts {
        code,
        details,
        text: "",
        is_error: true,
        after_formatter: false,
        ran_bash: false,
    }
}

#[test]
fn kernel_refusals_are_keyed_from_the_raised_exception() {
    let stale = json!({"status": "error", "error": {"ename": "ValueError", "evalue": "File has been modified since read, either by the user or by a linter. Read it again before attempting to write it.", "traceback": []}});
    let code = "await edit.run('crates/a.rs', old, new)";
    let facts = cell(code, &stale);
    assert_eq!(keys(&kernel_cell_errors(&facts)), ["kernel:edit-stale"]);
    let after = CellFacts {
        after_formatter: true,
        ..facts
    };
    let errors = kernel_cell_errors(&after);
    assert_eq!(keys(&errors), ["kernel:edit-stale:after-formatter"]);
    assert_eq!(errors[0].kind, kinds::KERNEL_EDIT);
    assert_eq!(
        kernel_cell_kinds(&facts),
        [kinds::KERNEL_CELL, kinds::KERNEL_EDIT]
    );

    let sleep = json!({"status": "error", "error": {"ename": "SleepRefusalError", "evalue": "Refused: this cell waits in the foreground (a 25s sleep), which holds the turn open."}});
    assert_eq!(
        keys(&kernel_cell_errors(&cell(
            "await asyncio.sleep(25)",
            &sleep
        ))),
        ["kernel:refused:sleep"]
    );
    let sudo = json!({"status": "error", "error": {"ename": "PrivilegeEscalationRefusalError", "evalue": "Refused: sudo"}});
    let errors = kernel_cell_errors(&cell("await bash('sudo ls')", &sudo));
    assert_eq!(keys(&errors), ["kernel:refused:privilege-escalation"]);
    assert_eq!(errors[0].kind, kinds::KERNEL_BASH);
}

#[test]
fn rule_refusals_name_each_rule() {
    let text = "Refused by the project's rules:\n- <cell>:3:1 no-rebind-ctx-helper Do not rebind the ctx helper\nFix the code (`rlm.rules.show(\"<id>\")` explains a rule with examples).";
    let refused = json!(null);
    let facts = CellFacts {
        text,
        ..cell("ctx = 1", &refused)
    };
    assert_eq!(
        keys(&kernel_cell_errors(&facts)),
        ["kernel:rule:no-rebind-ctx-helper"]
    );
    // The same text printed by a cell that ran is not a refusal.
    let ran = json!({"status": "ok"});
    let printed = CellFacts {
        text,
        is_error: false,
        ..cell("print(doc)", &ran)
    };
    assert!(kernel_cell_errors(&printed).is_empty());
}

#[test]
fn misused_runtime_apis() {
    let observe = json!({"status": "error", "error": {"ename": "AttributeError", "evalue": "module 'agent_observe' has no attribute 'observe'"}});
    assert_eq!(
        keys(&kernel_cell_errors(&cell(
            "await agent_observe.observe('x')",
            &observe
        ))),
        ["kernel:api:agent_observe.observe"]
    );
    let awaited = json!({"status": "error", "error": {"ename": "TypeError", "evalue": "object BashResult can't be used in 'await' expression"}});
    assert_eq!(
        keys(&kernel_cell_errors(&cell(
            "r = await bash('ls')\nawait r",
            &awaited
        ))),
        ["kernel:api:await:BashResult"]
    );
    let keyword = json!({"status": "error", "error": {"ename": "TypeError", "evalue": "recent_messages() got an unexpected keyword argument 'agent_name'"}});
    assert_eq!(
        keys(&kernel_cell_errors(&cell(
            "await agent_observe.recent_messages(agent_name='w')",
            &keyword
        ))),
        ["kernel:api:agent_observe.recent_messages:unexpected-keyword:agent_name"]
    );
    let positional = json!({"status": "error", "error": {"ename": "TypeError", "evalue": "bash() takes 1 positional argument but 2 were given"}});
    assert_eq!(
        keys(&kernel_cell_errors(&cell(
            "r = await bash('ls', 30)",
            &positional
        ))),
        ["kernel:api:bash:arguments"]
    );
    let called = json!({"status": "error", "error": {"ename": "TypeError", "evalue": "'str' object is not callable"}});
    assert_eq!(
        keys(&kernel_cell_errors(&cell(
            "r = await bash('ls')\nprint(r.output())",
            &called
        ))),
        ["kernel:api:BashResult.output:called"]
    );
    // A user's own module or a plain data error is not the runtime's.
    let own = json!({"status": "error", "error": {"ename": "AttributeError", "evalue": "module 'json' has no attribute 'loadz'"}});
    assert!(kernel_cell_errors(&cell("json.loadz(x)", &own)).is_empty());
    let data = json!({"status": "error", "error": {"ename": "KeyError", "evalue": "'name'"}});
    assert!(kernel_cell_errors(&cell("row['name']", &data)).is_empty());
}

#[test]
fn a_bug_inside_the_runtime_names_its_file() {
    let raised = json!({"status": "error", "error": {
        "ename": "KeyError",
        "evalue": "'exitCode'",
        "traceback": [
            "Traceback (most recent call last):",
            "  File \"<cell-12>\", line 1, in <module>",
            "    r = await bash('ls')",
            "  File \"/home/u/.prime/agent/runtime/9b61b6652af9de9cce3b/prime-agent-runtime/src/rlm/bash.py\", line 412, in _finish",
            "    code = reply['exitCode']",
            "KeyError: 'exitCode'"
        ]
    }});
    assert_eq!(
        keys(&kernel_cell_errors(&cell("r = await bash('ls')", &raised))),
        ["kernel:raised:KeyError@rlm/bash.py"]
    );
    // The same class raised by the cell's own code is the cell's bug.
    let own = json!({"status": "error", "error": {
        "ename": "KeyError",
        "evalue": "'name'",
        "traceback": ["  File \"<cell-3>\", line 2, in <module>", "KeyError: 'name'"]
    }});
    assert!(kernel_cell_errors(&cell("row['name']", &own)).is_empty());
}
