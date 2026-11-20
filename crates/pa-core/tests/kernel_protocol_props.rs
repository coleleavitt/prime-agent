//! Property tests for the kernel JSONL protocol: the host side
//! (`pa_core::kernel::protocol`) against the frame shapes documented in
//! `prime-agent-runtime/src/rlm/repl.md` and spoken by `rlm/repl.py`.
//!
//! - every event the runtime may send parses back to the event it encodes;
//! - fields a frame does not define are ignored (the doc's additive rule: an
//!   older host ignores a newer runtime's extra fields);
//! - every request the host writes uses only the fields its `repl.md` row
//!   documents, carries all the required ones, and decodes back to itself;
//! - no input line makes the parser panic;
//! - the protocol number agrees across the Rust constant, `repl.py` and
//!   `repl.md` (the ready probe's copy is pinned by a unit test in
//!   `kernel/bootstrap/venv/probe.rs`).

use std::collections::{BTreeMap, BTreeSet};

use pa_core::kernel::protocol::{Event, REPL_PROTOCOL_VERSION, Request, parse_event};
use proptest::prelude::*;
use serde_json::{Map, Value, json};

const REPL_MD: &str = include_str!("../../../prime-agent-runtime/src/rlm/repl.md");
const REPL_PY: &str = include_str!("../../../prime-agent-runtime/src/rlm/repl.py");

fn config() -> ProptestConfig {
    ProptestConfig {
        cases: 256,
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

fn id() -> impl Strategy<Value = String> {
    "[a-z0-9-]{1,12}"
}

fn text() -> impl Strategy<Value = String> {
    any::<String>().prop_map(|s| s.chars().take(24).collect())
}

/// A small JSON value: scalars, and arrays/objects up to depth 2.
fn json_value() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        any::<i32>().prop_map(|n| json!(n)),
        "[a-zA-Z0-9 ]{0,8}".prop_map(Value::String),
    ];
    leaf.prop_recursive(2, 12, 3, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..3).prop_map(Value::Array),
            prop::collection::btree_map("[a-z]{1,6}", inner, 0..3)
                .prop_map(|map| Value::Object(map.into_iter().collect())),
        ]
    })
}

fn json_object() -> impl Strategy<Value = Map<String, Value>> {
    prop::collection::btree_map("[a-z]{1,6}", json_value(), 0..3)
        .prop_map(|map| map.into_iter().collect())
}

/// Extra fields no frame defines (`x_` keeps them clear of every real key).
fn extras() -> impl Strategy<Value = BTreeMap<String, Value>> {
    prop::collection::btree_map("x_[a-z]{1,6}", json_value(), 0..3)
}

/// An event plus the frame the runtime writes for it, per `repl.md` "Events".
fn event_frame() -> impl Strategy<Value = (Event, Value)> {
    prop_oneof![
        any::<i64>().prop_map(|protocol| (
            Event::Ready { protocol },
            json!({"event": "ready", "protocol": protocol, "python": "3.13.11"})
        )),
        (prop::option::of(id()), text(), any::<bool>()).prop_map(|(id, text, stdout)| {
            let kind = if stdout { "stdout" } else { "stderr" };
            let frame = json!({"event": kind, "id": id, "text": text});
            let event = if stdout {
                Event::Stdout { id, text }
            } else {
                Event::Stderr { id, text }
            };
            (event, frame)
        }),
        (id(), text()).prop_map(|(id, text)| (
            Event::Result {
                id: id.clone(),
                text: text.clone()
            },
            json!({"event": "result", "id": id, "text": text})
        )),
        (prop::option::of(id()), json_object()).prop_map(|(id, data)| (
            Event::Display {
                id: id.clone(),
                data: Value::Object(data.clone())
            },
            json!({"event": "display", "id": id, "data": data})
        )),
        (id(), json_object(), prop::option::of("00-[0-9a-f]{32}-[0-9a-f]{16}-01")).prop_map(
            |(id, data, traceparent)| {
                let mut frame = json!({"event": "host_request", "id": id, "data": data});
                if let Some(traceparent) = &traceparent {
                    frame["traceparent"] = json!(traceparent);
                }
                (
                    Event::HostRequest {
                        id,
                        data: Value::Object(data),
                        traceparent,
                    },
                    frame,
                )
            }
        ),
        (prop::option::of(id()), "[A-Za-z]{1,12}", text(), prop::collection::vec(text(), 0..3)).prop_map(
            |(id, ename, evalue, traceback)| (
                Event::Error {
                    id: id.clone(),
                    ename: ename.clone(),
                    evalue: evalue.clone(),
                    traceback: traceback.clone(),
                },
                json!({"event": "error", "id": id, "ename": ename, "evalue": evalue, "traceback": traceback})
            )
        ),
        (id(), prop_oneof![Just("ok"), Just("error")], json_object()).prop_map(|(id, status, more)| {
            let mut frame = json!({"event": "done", "id": id, "status": status});
            for (key, value) in more {
                if !matches!(key.as_str(), "event" | "id" | "status") {
                    frame[key] = value;
                }
            }
            (
                Event::Done {
                    id,
                    fields: frame.clone(),
                },
                frame,
            )
        }),
        (prop::option::of(id()), prop_oneof![Just("span_start"), Just("span_end")], "[a-z.]{1,12}").prop_map(
            |(id, msg, name)| {
                let frame = json!({
                    "event": "trace", "id": id, "msg": msg, "name": name,
                    "traceId": "4bf92f3577b34da6a3ce929d0e0e4736", "spanId": "00f067aa0ba902b7", "attrs": {},
                });
                (Event::Trace { fields: frame.clone() }, frame)
            }
        ),
        id().prop_map(|id| (
            Event::HostCancel { id: id.clone() },
            json!({"event": "host_cancel", "id": id})
        )),
    ]
}

/// Every request the host can write.
fn request() -> impl Strategy<Value = Request> {
    let path = "/[a-z]{1,8}/[a-z]{1,8}";
    prop_oneof![
        text().prop_map(|code| Request::Execute { code }),
        Just(Request::Interrupt),
        Just(Request::Detach),
        json_object().prop_map(|data| Request::HostReply {
            data: json!({"status": "ok", "result": data})
        }),
        (
            path,
            path,
            any::<u32>(),
            any::<u32>(),
            any::<bool>(),
            prop::option::of(any::<u32>())
        )
            .prop_map(
                |(
                    path,
                    manifest_path,
                    max_bytes,
                    max_variable_bytes,
                    prune_oversized,
                    budget_ms,
                )| Request::Snapshot {
                    path,
                    manifest_path,
                    max_bytes: max_bytes.into(),
                    max_variable_bytes: max_variable_bytes.into(),
                    prune_oversized,
                    budget_ms: budget_ms.map(u64::from),
                }
            ),
        (path, any::<u32>(), any::<u32>()).prop_map(|(path, max_bytes, max_variable_bytes)| {
            Request::Restore {
                path,
                max_bytes: max_bytes.into(),
                max_variable_bytes: max_variable_bytes.into(),
            }
        }),
        Just(Request::ListNames),
        (prop::collection::vec("[a-z]{1,8}", 0..4), any::<u32>()).prop_map(
            |(servers, timeout_ms)| {
                Request::McpStatus {
                    servers,
                    timeout_ms: timeout_ms.into(),
                }
            }
        ),
        Just(Request::Shutdown),
    ]
}

/// The runtime's reading of a request frame, written from `repl.md`'s request
/// table (the frame's own `id` is the manager's envelope, not the request's).
fn decode_request(frame: &Value) -> Option<Request> {
    let field = |key: &str| frame.get(key);
    let string = |key: &str| field(key).and_then(Value::as_str).map(str::to_owned);
    let number = |key: &str| field(key).and_then(Value::as_u64);
    Some(match frame.get("type")?.as_str()? {
        "execute" => Request::Execute {
            code: string("code")?,
        },
        "interrupt" => Request::Interrupt,
        "detach" => Request::Detach,
        "host_reply" => Request::HostReply {
            data: field("data")?.clone(),
        },
        "snapshot" => Request::Snapshot {
            path: string("path")?,
            manifest_path: string("manifest_path")?,
            max_bytes: number("max_bytes")?,
            max_variable_bytes: number("max_variable_bytes")?,
            prune_oversized: field("prune_oversized")?.as_bool()?,
            budget_ms: number("budget_ms"),
        },
        "restore" => Request::Restore {
            path: string("path")?,
            max_bytes: number("max_bytes")?,
            max_variable_bytes: number("max_variable_bytes")?,
        },
        "list_names" => Request::ListNames,
        "mcp_status" => Request::McpStatus {
            servers: field("servers")?
                .as_array()?
                .iter()
                .map(|server| server.as_str().map(str::to_owned))
                .collect::<Option<_>>()?,
            timeout_ms: number("timeout_ms")?,
        },
        "shutdown" => Request::Shutdown,
        _ => return None,
    })
}

/// `repl.md`'s request table: request type -> (documented keys, required keys).
fn documented_requests() -> BTreeMap<String, (BTreeSet<String>, BTreeSet<String>)> {
    let mut table = BTreeMap::new();
    for line in REPL_MD.lines() {
        let Some(row) = line.strip_prefix("| `") else {
            continue;
        };
        let Some((name, rest)) = row.split_once('`') else {
            continue;
        };
        let Some(shape_start) = rest.find("`{") else {
            continue;
        };
        let shape = &rest[shape_start + 1..];
        let shape = &shape[..shape.find("}`").map_or(shape.len(), |end| end + 1)];
        let mut keys = BTreeSet::new();
        let mut required = BTreeSet::new();
        // Top-level keys only: a quoted name at brace depth 1 followed by `:`
        // (required) or `?:` (optional); nested payload keys belong to the payload.
        let mut depth = 0usize;
        let mut chars = shape.char_indices();
        while let Some((index, ch)) = chars.next() {
            match ch {
                '{' | '[' => depth += 1,
                '}' | ']' => depth = depth.saturating_sub(1),
                '"' => {
                    let rest = &shape[index + 1..];
                    let Some(end) = rest.find('"') else { break };
                    let key = &rest[..end];
                    let tail = &rest[end + 1..];
                    if depth == 1 && tail.starts_with("?:") {
                        keys.insert(key.to_owned());
                    } else if depth == 1 && tail.starts_with(':') {
                        keys.insert(key.to_owned());
                        required.insert(key.to_owned());
                    }
                    chars.nth(end);
                }
                _ => {}
            }
        }
        table.insert(name.to_owned(), (keys, required));
    }
    table
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn every_event_frame_parses_to_the_event_it_encodes((event, frame) in event_frame()) {
        let line = serde_json::to_string(&frame).unwrap();
        prop_assert_eq!(parse_event(&line), Ok(event));
    }

    #[test]
    fn fields_a_frame_does_not_define_are_ignored((event, frame) in event_frame(), extra in extras()) {
        let mut widened = frame;
        for (key, value) in extra {
            widened[key] = value;
        }
        // `done` and `trace` keep the whole frame as their fields, so the extra
        // fields ride along there; every other event drops them.
        let expected = match event {
            Event::Done { id, .. } => Event::Done { id, fields: widened.clone() },
            Event::Trace { .. } => Event::Trace { fields: widened.clone() },
            other => other,
        };
        prop_assert_eq!(parse_event(&serde_json::to_string(&widened).unwrap()), Ok(expected));
    }

    #[test]
    fn requests_use_their_documented_fields_and_decode_to_themselves(request in request()) {
        let table = documented_requests();
        let frame = request.to_json();
        let name = request.type_name();
        prop_assert_eq!(frame["type"].as_str(), Some(name));
        let (documented, required) = table
            .get(name)
            .unwrap_or_else(|| panic!("repl.md documents no `{name}` request"));
        let written: BTreeSet<String> = frame.as_object().unwrap().keys().cloned().collect();
        let undocumented: Vec<&String> = written.difference(documented).collect();
        prop_assert!(undocumented.is_empty(), "`{}` writes fields repl.md does not document: {:?}", name, undocumented);
        let missing: Vec<&String> = required.iter().filter(|key| *key != "id" && !written.contains(*key)).collect();
        prop_assert!(missing.is_empty(), "`{}` omits fields repl.md requires: {:?}", name, missing);
        let decoded = decode_request(&frame);
        prop_assert_eq!(format!("{decoded:?}"), format!("{:?}", Some(request)));
    }

    #[test]
    fn no_line_makes_the_parser_panic(line in any::<String>()) {
        let _ = parse_event(&line);
    }

    #[test]
    fn no_object_makes_the_parser_panic(kind in prop_oneof![
        Just("ready"), Just("stdout"), Just("stderr"), Just("result"), Just("display"),
        Just("host_request"), Just("error"), Just("done"), Just("trace"), Just("host_cancel"),
    ], fields in prop::collection::btree_map(
        prop_oneof![Just("id"), Just("text"), Just("data"), Just("protocol"), Just("traceback"), Just("ename")],
        json_value(),
        0..4,
    )) {
        let mut frame = json!({"event": kind});
        for (key, value) in fields {
            frame[key] = value;
        }
        let _ = parse_event(&serde_json::to_string(&frame).unwrap());
    }
}

/// The handshake's number is written in three places outside the Rust
/// constant: the ready probe (pinned by `ready_check_pins_the_manager_protocol_version`),
/// the runtime's `PROTOCOL_VERSION`, and the protocol document.
#[test]
fn runtime_and_document_announce_the_manager_protocol() {
    assert!(
        REPL_PY
            .lines()
            .any(|line| line.trim() == format!("PROTOCOL_VERSION = {REPL_PROTOCOL_VERSION}")),
        "rlm/repl.py's PROTOCOL_VERSION is not {REPL_PROTOCOL_VERSION}; bump both sides together"
    );
    assert!(
        REPL_MD.contains(&format!(
            "The current protocol version is `{REPL_PROTOCOL_VERSION}`"
        )),
        "repl.md does not state protocol version {REPL_PROTOCOL_VERSION}"
    );
    assert!(
        REPL_MD.contains(&format!(
            r#"{{"event":"ready","protocol":{REPL_PROTOCOL_VERSION},"#
        )),
        "repl.md's ready example does not announce protocol {REPL_PROTOCOL_VERSION}"
    );
}
