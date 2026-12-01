# Fork feature crates

The fork's features (ported from its TypeScript product) live in **separate, removable crates**. Building
`prime-agent` without them yields upstream's native product, code path for code path. This document is the contract
every feature crate follows. `AGENTS.md` (crate ownership, dependency direction, gates) still applies in full.

## Rules

1. **One feature, one crate.** Name `pa-<feature>` (`pa-trace`, `pa-recall`, `pa-toolforge`, `pa-dream`,
   `pa-workflow`, `pa-ledger`, `pa-ravo`, `pa-learning`, `pa-retrieval`, `pa-memory`, `pa-context`, `pa-refusal`, `pa-anthropic-auth`, `pa-plugins`, `pa-hooks`, `pa-web`, `pa-permissions`, `pa-observer`, `pa-advisor`, `pa-lsp`, `pa-cc-import`, `pa-rules`, `pa-ship`, `pa-skill-learning`). The crate's `README.md` states scope, non-goals, public API,
   the seams it plugs into, the files it owns, and its telemetry events.
2. **Dependencies point down only.** A feature crate may depend on `pa-types`, `pa-telemetry`, `pa-agent`, `pa-ai`,
   `pa-models`, `pa-core`, and on other feature crates listed as its prerequisites. It never depends on `pa-daemon`,
   `pa-tui`, or `pa-cli`. **No native crate depends on a feature crate** — `pa-types`, `pa-core`, `pa-daemon`,
   `pa-tui` stay unaware of them.
3. **Composition happens in `pa-cli` only**, behind one Cargo feature per crate (`feature = "trace"`, `"recall"`, …).
   The fork build enables them through `pa-cli`'s `default` feature set; `cargo build -p pa-cli
   --no-default-features` is the native product and must always build. `#[cfg(feature = …)]`
   appears only in `pa-cli`.
4. **Plug in through generic seams, never feature-specific hooks in native code.** If a seam is missing, add a
   *generic* one to the native crate (a trait or registry that names no feature), in its own commit. Existing seams:
   - kernel host requests: `pa_core::kernel::shared::HostRequestHandlers` via `SessionEngineConfig::extra_host_handlers`;
   - observability: `tracing` spans/events emitted by native code; a feature crate supplies a `tracing_subscriber` Layer
     that `pa-cli` installs; an event under `pa_types::trace_context::SPAN_ATTRIBUTES_TARGET` adds its fields to the
     attributes of the span it happens in (how a feature annotates a native span such as `tool.execute`);
   - CLI commands: `#[cfg(feature)]` entries in `pa-cli`'s command registry dispatching into the feature crate;
   - session lifecycle: `pa_core::features::SessionFeature` default methods `on_session_start` (once, with the
     resumed history), `before_tool_call` / `after_tool_call` (observe a tool call and its result: content, details,
     and the tool's non-persisted `host_facts` such as an `ipython` cell's finished `bash()` commands; returned text is
     appended to the result the model sees; `review_tool_result` is the same hook answering a `ToolResultNote` whose
     `is_error` turns the result into an error the model must address), `on_message_end` (every finalized message, in order, non-blocking),
     `on_agent_end` (every run end, non-blocking), and `flush` (bounded, once at process exit); the context carries the
     session's artifact dir and whether it runs `daemonless` (print mode) or in a daemon worker. Installed only when a
     feature is.
   - policy: `SessionFeature::review_tool_call` (refuse a model tool call after plan mode allowed it; the model sees
     the reason as the tool's error result and the tool never runs), `review_host_request` (refuse a kernel host
     request before its handler is resolved; the session's `HostRequestHandlers::set_gate` gate covers the natively
     served `bash.*` requests too, so a `bash()` call in a cell is reviewed as the command it runs), and
     `prompt_context` (refuse a prompt being admitted, or add a hidden `feature_context` row after it). Every
     installed feature answers; the first `Block` in installation order wins.
   - workspace trust: `pa_core::workspace_trust::register_gated_project_dir(dir, label)` gates
     `.prime/agent/<dir>/` like project skills (its entries need trust and are part of the trusted fingerprint);
     for anything a composition root loads from a project and runs. `register_gated_project_file(path, label)`
     does the same for one file under the workspace root (`.lsp.json`), or a directory there while it has entries
     (`.prime/rules`).
   - named built-in checks: `pa_core::features::checks` (`register_builtin_check`: a check's key, input and
     classifier; `set_check_policy` / `decide`: a check that fired asks the installed policy before it acts; with
     none it acts). pa-guards publishes its checks there and asks `decide`; pa-rules is the policy.
   - refinement extension kinds: `pa_core::refinement::extension::register_refinement_extension` (an edit kind a
     feature owns, beside the harness kinds: the refiner is told about it, its edits pass the extension's
     deterministic validation before any gate, and the extension stores admitted ones; outcomes ride the result's
     `extensionEdits`; `RefinementExtension::guidance_in` lets a kind read what it already stores under the session's
     agent directory when it tells the refiner about itself). pa-rules' `rule` kind and pa-skill-learning's
     `learned-skill` kind.
   - files a cell wrote: the `python_repl` result's `fileWrites` host fact (absolute paths from the kernel's
     `fileAccess` report) reaches `after_tool_call`.
   - refinement gate: `SessionFeature::refinement_gate` hands the session a `pa_core::refinement::gate::RefinementGate`
     that evaluates every planned, non-empty, non-rollback refinement (with one model call), admits or refuses its edit
     set against the store re-read at apply time, records its own keys in the saved harness state and on the
     `RefinementResult` (`extensions`), may hold a guard across the whole refine and lock the store a refine writes
     (`lock_store`); in a session that may auto-refine (with auto-refine on) the gate also gets a
     `pa_core::session_engine::turn_boundary::RefineRequester`, through which its feature queues refines of its own
     (carrying a `RefineTrigger` to the gate) that run at the next serviced turn boundary like the agent's `refine.run`.
     A verdict may also `prepare_application` (update the re-read store before the edits apply), and a requester may
     listen `on_dropped` for a pending refine an aborted turn drops unserviced.
   - harness digest: `SessionFeature::harness_prompt_hook` hands the session a
     `pa_core::refinement::prompt_hook::HarnessPromptHook` that, at every render of the merged harness state into the
     digest, answers a `HarnessPromptAdjustment`: a lead sort key per entry id (ahead of the native relevance/path order),
     entries withheld from the listing (counted per kind on a `- +<n> <label> <kind> entries (<note>)` line), and
     sections rendered after the entries (heading, then sanitized one-line bullets). Every installed feature's hook
     applies (ranks add, groups and sections append); an empty adjustment renders the native digest byte for byte, a
     non-empty one is folded into the digest's state fingerprint.
   - digest rerank: `SessionFeature::harness_rerank_hook` hands the session a
     `pa_core::refinement::ranking::HarnessRerankHook` that, at every digest render with query terms, reorders each
     kind's editable entries (after the native order and the prompt hooks' ranks; package overlays keep their place;
     entries the hook omits follow the ones it ordered). The first installed feature that offers one is the session's.
   - automatic refine: `SessionFeature::auto_refine_policy` hands the session a
     `pa_core::refinement::executor::AutoRefinePolicy` (the review's prompt texts and what an approval runs; the
     review's whole reply is on `AutoRefineReview::reply`);
   - harness entries keep the keys pa-core does not model (`HarnessEntry::extensions`), as the state keeps its own.
   - bundled skills: `SessionFeature::bundled_skills` names directories under `skills/.features/` (hidden from every
     native skill scan, shipped inside `skills/`), loaded as built-in skills only while the feature is installed.
   - per-session skill visibility: `SessionFeature::session_skill_visible(context, skill_name)` (default `true`)
     hides a loaded skill from one session (TS `_modelVisibleSkills`): its system prompt's skill list, the harness
     digest's refine examples and the kernel's bound skills all use the visible set, while `/skill:` expansion keeps
     every loaded skill. A skill is visible only while every installed feature agrees.
   - session slash commands: `SessionFeature::slash_commands` (registered by `features::install` in the shared
     `pa_types::slash_commands` registry as session commands) and `execute_slash_command` (a result row, plus an
     optional completion awaited in the background and appended as a durable row).
   - live status: `pa_core::features::publish_feature_status(session_id, FeatureStatus { feature, line, status })`;
     the daemon worker puts it on the roster summary (`featureStatus.<feature>`) and sends a `feature_status`
     session event; the agents view shows each `line`.
   - provider credentials: `pa_core::auth::install_credential_source(provider_id, Arc<dyn ProviderCredentialSource>)`
     (process-wide, before any session or worker starts) puts a credential store outside `auth.json` in charge of
     one provider id: consulted after the runtime `--api-key` override and before `auth.json`, the environment and
     the fallback resolver, it reports a login cheaply and offline (`status`: a label and a non-secret revision that
     stale marks bind to) and produces the request credential plus any headers it needs (`credential`, refreshing
     under its own lock); `NotConfigured` falls through, any other failure is the provider's OAuth authentication
     failure. The status rows show its label; `AuthSource::CredentialSource` names it. An OAuth login `auth.json`
     still holds for the provider is offered to the source on each lookup (`adopt_stored_login`, a one-time
     migration) under `auth.json`'s lock, on the file as it is then; when the source takes custody, the entry is
     removed under the same lock, so no process offers a login another one already moved. `/logout` lists a provider whose source reports a login (`credential_source_providers`) and asks
     the source to remove it (`remove_login`, with an optional notice) besides any `auth.json` entry.
   - provider requests: `pa_ai::request_hooks::install_request_hooks(provider_id, Arc<dyn ProviderRequestHooks>)`
     (process-wide, before any request) lets the store behind a provider id's credentials take part in every
     request the provider sends with a credential it issued: `admit` (before the request is built, with the size of
     its conversation context: send it as resolved, with another credential — by default `current_credential`'s
     fresher one — or not at all, a `LocalRefusal` reported as the provider error it carries), `prepare` (the built headers and JSON payload, the request as the caller asked for it — its
     `Context` and the caller's options before provider defaults, `RequestSource` — and the exact body bytes to send
     in place of the payload's serialization, `OutgoingRequest::body`), `observe` (each response's status and
     headers), `response_event` (each parsed event of the streamed response, rewritten, dropped or expanded before
     the provider reads it), and `rejected` (with the error body: a credential to re-send with after a 401, at most once, or a
     429 / a stream opening with a rate-limit or overload error, while it names a credential the request has not
     used). Hooks ignore credentials
     they did not issue; the `anthropic-messages` provider consults them; nothing is registered natively.
   - one request's wire shape: `pa_ai::types::StreamOptions::on_payload` rewrites the built payload (a server tool,
     a `tool_choice`) and `on_event` observes every parsed response event after the request hooks, including the
     content blocks the provider does not model (`server_tool_use`, `web_search_tool_result`); the
     `anthropic-messages` provider calls `on_event`, the others ignore it.
   - external sessions: `pa_core::session::external_sessions::install(Arc<dyn ExternalSessionSource>)` (once,
     before any listing) adds another product's sessions: `list` (one directory's or every project's rows, newest
     first), `find` (a resume selector) and `import` (a new session file under a given sessions dir, the original
     untouched). The daemon advertises `external_sessions` and serves `list_external_sessions` /
     `import_external_session` only while a source is installed; the agents view lists the rows in their own
     section and opens one through its import; `pa-cli`'s resume selector tries the sources after the saved
     sessions.
   - turn origin: `pa_core::features::session_turn_origin(session_id)` says what put the session's current run in
     motion (`TurnOrigin`: a typed line, a queued line, a scheduled fire, a background notice, another injected
     row, a program's prompt); whatever folds into a running turn moves it off `Typed`. The engine records it at
     admission; the daemon marks a line typed into an idle session (`PromptOptions::origin`). pa-ship lifts its
     fence for typed turns only.
   Seams to add as features need them: system-prompt layer providers, turn-start observers.
5. **Data ownership.** A crate owns its files under `~/.prime/agent/<feature>/` (or the session artifact dir) and its
   key in `harness_state.json` (`HarnessState::extensions["<feature>"]`). It never rewrites another crate's data.
   Formats stay byte-compatible with the fork's TS files where those already exist on disk.
6. **Off means absent.** With the feature disabled: no files written, no host requests registered (the kernel's
   `rlm.<feature>` calls fail with the standard unregistered-request error), no prompt text, no telemetry, no added
   startup latency. Enabled features keep the paint path free of network and disk sync (`AGENTS.md` → Performance).
7. **Telemetry.** Each user-visible feature ships its adoption event in `pa-telemetry`'s schema in the same change.
8. **Parity reference** is the fork's TS branch `perf/session-catalog-resume` (these features never existed in
   upstream `v0.9.8`); `docs/*.md` from the TS era are the behavioural spec.

## Gates for every feature crate

```sh
cargo +rustc-rdr-main clippy --workspace --all-targets --locked -- -D warnings          # all features (pa-cli default)
cargo +rustc-rdr-main clippy -p pa-cli --all-targets --locked --no-default-features -- -D warnings   # native product
```

plus the windows-gnu clippy lane, `cargo deny` for any new dependency.

## Port order

| phase | crates | depends on |
|---|---|---|
| 0 | native bug fixes (no crate) | — |
| 1 | `pa-trace` (span recorder → `agent.jsonl`, `TRACEPARENT` propagation, `prime-agent trace` / `health`, optional OTLP) | — |
| 2 | `pa-recall`, `pa-toolforge`, `pa-dream` (standalone zero-token runner), `pa-workflow` (v1) | `pa-trace` (spans) |
| 3 | `pa-ledger` (failure ledger, resolution index) → `pa-ravo` (gate, referee, trust, run service) | `pa-trace`, `pa-ledger` |
| 4 | `pa-learning` (learning index, trajectory index, the issue list, lessons from fixed errors) → in-session Dream in `pa-dream` | `pa-trace`, `pa-ravo`, `pa-ledger`, `pa-memory` and `pa-rules` (the lessons pass writes project facts and draft rules through them) |
| 5 | persisted session-catalog index, Mermaid rendering (`pa-mermaid`, since folded into `pa-tui`) | per item |
| 6 | Claude Code's flag-gated features: `pa-observer` (observer agents), `pa-advisor` (`advisor.ask`); both inert unless the `experimental` settings turn them on | `pa-core` (`session_engine::side_model`) |
| 7 | `pa-cc-import` (Claude Code transcripts listed beside the saved sessions, imported into a new session file on open) | `pa-core` (`session::external_sessions`), `pa-daemon` (`external_sessions` capability) |
| 8 | `pa-ship` (Claude Code 2.1.330's `/ship` and `/steward`: put up, review, watch a pull request behind a fence over unattended turns) | `pa-core` (`features::session_turn_origin`), `pa-bash` (`forge`) |
| 9 | `pa-context` (magic-context's context features; its per-session state is a `pa-memory` document, `docs/memory-db-design.md`) | `pa-core` (`SessionFeature::request_context_hook`), `pa-memory` (documents) |

The inventory behind this table (sizes, TS paths, key commits) is kept with the porting work.
