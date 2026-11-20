//! Property tests for the daemon wire's outbound side (`pa_types::daemon`, protocol 7):
//! supervisor -> client frames, their event envelope, and the typed refusal codes.
//!
//! The documented contract, checked over generated frames:
//! - every `DaemonOutbound` variant keeps unknown fields in its catch-all, so a newer
//!   daemon's additions survive a round trip (serialize keeps every input field;
//!   parsing the output gives the same value);
//! - a `response` and the event envelope have no catch-all: unknown fields are
//!   tolerated (the frame still parses) and dropped;
//! - capability strings are open on the wire ("closed TS unions, open on the wire, so
//!   raw strings"): a capability this build does not know round-trips untouched;
//! - an `errorInfo.code` this build does not know degrades to `Unknown` instead of
//!   failing the response.

use pa_types::daemon::{DaemonErrorInfo, DaemonEventEnvelope, DaemonOutbound};
use proptest::prelude::*;
use serde_json::{Value, json};

/// Minimal wire fixture per `DaemonOutbound` variant (the fields the variant
/// requires; everything else is optional or rides the catch-all).
const OUTBOUND_FIXTURES: &[(&str, &str)] = &[
    (
        "session_list_progress",
        r#"{"type":"session_list_progress","command":"list_saved_sessions","loaded":1,"total":2}"#,
    ),
    (
        "session_list_item",
        r#"{"type":"session_list_item","command":"list_saved_sessions","session":{"path":"/s.jsonl","id":"s","cwd":"/w","created":"c","modified":"m","messageCount":0,"firstMessage":"","allMessagesText":""}}"#,
    ),
    (
        "daemon_hello",
        r#"{"type":"daemon_hello","protocol":{"name":"prime-agent.daemon","version":7},"clientId":"c","serverCapabilities":["attach_snapshot"]}"#,
    ),
    (
        "daemon_closing",
        r#"{"type":"daemon_closing","reason":"shutdown"}"#,
    ),
    ("heartbeats_changed", r#"{"type":"heartbeats_changed"}"#),
    (
        "model_catalog_changed",
        r#"{"type":"model_catalog_changed"}"#,
    ),
    ("roster_update", r#"{"type":"roster_update","changed":[]}"#),
    (
        "session_event",
        r#"{"type":"session_event","activeSessionId":"a","event":{"type":"agent_start"}}"#,
    ),
    (
        "side_question_event",
        r#"{"type":"side_question_event","activeSessionId":"a","event":{}}"#,
    ),
    (
        "session_replaced",
        r#"{"type":"session_replaced","activeSessionId":"a","state":{},"messages":[]}"#,
    ),
    (
        "session_resynced",
        r#"{"type":"session_resynced","activeSessionId":"a","snapshot":{"activeSessionId":"a","summary":{},"state":{},"messages":[],"lastEventSequence":3}}"#,
    ),
    (
        "session_attached",
        r#"{"type":"session_attached","activeSessionId":"a","state":{},"messages":[{"role":"user","content":"hi","timestamp":1}]}"#,
    ),
    (
        "session_snapshot_begin",
        r#"{"type":"session_snapshot_begin","activeSessionId":"a","snapshotId":"sn","messageCount":0,"targetChunkBytes":65536}"#,
    ),
    (
        "session_snapshot_chunk",
        r#"{"type":"session_snapshot_chunk","activeSessionId":"a","snapshotId":"sn","index":0,"messages":[]}"#,
    ),
    (
        "session_snapshot_end",
        r#"{"type":"session_snapshot_end","activeSessionId":"a","snapshotId":"sn","chunkCount":1,"lastEventSequence":3}"#,
    ),
    (
        "session_snapshot_failed",
        r#"{"type":"session_snapshot_failed","activeSessionId":"a","snapshotId":"sn","error":"e"}"#,
    ),
    (
        "session_detached",
        r#"{"type":"session_detached","activeSessionId":"a"}"#,
    ),
    (
        "session_binding",
        r#"{"type":"session_binding","previousActiveSessionId":"old","activeSessionId":"a"}"#,
    ),
    (
        "session_closed",
        r#"{"type":"session_closed","activeSessionId":"a","reason":"killed"}"#,
    ),
];

/// Every typed refusal code this build knows, with its fields.
const ERROR_INFOS: &[&str] = &[
    r#"{"code":"missing_session_cwd","issue":{}}"#,
    r#"{"code":"session_import_file_not_found","filePath":"/x"}"#,
    r#"{"code":"session_already_active","sessionPath":"/s.jsonl","activeSessionId":"a"}"#,
    r#"{"code":"session_recovering","activeSessionId":"a"}"#,
    r#"{"code":"update_restarting"}"#,
    r#"{"code":"command_result_uncertain","clientId":"c","commandId":"k"}"#,
    r#"{"code":"tcp_auth_failed"}"#,
    r#"{"code":"update_prepare_refused","activeUpdateId":"u"}"#,
    r#"{"code":"model_provider_unauthenticated","provider":"p"}"#,
    r#"{"code":"worker_overloaded"}"#,
];

const KNOWN_CODES: &[&str] = &[
    "missing_session_cwd",
    "session_import_file_not_found",
    "session_already_active",
    "session_recovering",
    "update_restarting",
    "command_result_uncertain",
    "tcp_auth_failed",
    "update_prepare_refused",
    "model_provider_unauthenticated",
    "worker_overloaded",
];

fn config() -> ProptestConfig {
    ProptestConfig {
        cases: 256,
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

/// A small JSON value for an unknown field: scalars, and shallow arrays/objects.
fn json_value() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        any::<i32>().prop_map(|n| json!(n)),
        "[a-zA-Z0-9 ]{0,8}".prop_map(Value::String),
    ];
    leaf.prop_recursive(2, 8, 3, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..3).prop_map(Value::Array),
            prop::collection::btree_map("[a-z]{1,5}", inner, 0..3)
                .prop_map(|map| Value::Object(map.into_iter().collect())),
        ]
    })
}

/// Fields no frame defines (`zz` + an uppercase letter keeps them clear of every real key).
fn unknown_fields() -> impl Strategy<Value = Vec<(String, Value)>> {
    prop::collection::btree_map("zz[A-Z][a-z]{1,5}", json_value(), 0..4)
        .prop_map(|map| map.into_iter().collect())
}

fn widen(mut frame: Value, extras: &[(String, Value)]) -> Value {
    for (key, value) in extras {
        frame[key] = value.clone();
    }
    frame
}

fn response_frame() -> impl Strategy<Value = Value> {
    (
        prop::option::of("[a-z0-9]{1,8}"),
        "[a-z_]{1,12}",
        any::<bool>(),
        prop::option::of(json_value()),
        prop::option::of(prop::sample::select(ERROR_INFOS)),
    )
        .prop_map(|(id, command, success, data, error_info)| {
            let mut frame = json!({"type": "response", "command": command, "success": success});
            if let Some(id) = id {
                frame["id"] = json!(id);
            }
            // `data: null` reads back as an absent field (`Option<Value>`), so draw only
            // present payloads.
            if let Some(data) = data.filter(|data| !data.is_null()) {
                frame["data"] = data;
            }
            if let Some(error_info) = error_info {
                frame["error"] = json!("refused");
                frame["errorInfo"] = serde_json::from_str(error_info).unwrap();
            }
            frame
        })
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn outbound_frames_keep_unknown_fields_through_a_round_trip(
        fixture in prop::sample::select(OUTBOUND_FIXTURES),
        extras in unknown_fields(),
    ) {
        let (type_name, wire) = fixture;
        let frame = widen(serde_json::from_str(wire).unwrap(), &extras);
        let parsed: DaemonOutbound = serde_json::from_value(frame.clone())
            .unwrap_or_else(|e| panic!("{type_name} with unknown fields must parse: {e}"));
        let written = serde_json::to_value(&parsed).unwrap();
        for (key, value) in frame.as_object().unwrap() {
            prop_assert_eq!(&written[key], value, "{}: field {} did not survive", type_name, key);
        }
        let reparsed: DaemonOutbound = serde_json::from_value(written).unwrap();
        prop_assert_eq!(reparsed, parsed);
    }

    #[test]
    fn responses_round_trip_and_tolerate_unknown_fields(
        frame in response_frame(),
        extras in unknown_fields(),
    ) {
        let parsed: DaemonOutbound = serde_json::from_value(frame.clone()).unwrap();
        prop_assert_eq!(serde_json::to_value(&parsed).unwrap(), frame.clone());
        let widened: DaemonOutbound = serde_json::from_value(widen(frame, &extras)).unwrap();
        prop_assert_eq!(widened, parsed);
    }

    #[test]
    fn event_envelopes_round_trip_and_tolerate_unknown_fields(
        fixture in prop::sample::select(OUTBOUND_FIXTURES),
        id in "[a-z0-9]{1,8}",
        active_session_id in prop::option::of("[a-z0-9]{1,8}"),
        sequence in prop::option::of(any::<u32>()),
        extras in unknown_fields(),
    ) {
        let mut envelope = json!({
            "id": id,
            "protocol": {"name": "prime-agent.daemon", "version": 7},
            "emittedAt": "2026-11-20T00:00:00.000Z",
            "event": serde_json::from_str::<Value>(fixture.1).unwrap(),
        });
        if let Some(active_session_id) = active_session_id {
            envelope["activeSessionId"] = json!(active_session_id);
        }
        if let Some(sequence) = sequence {
            envelope["sequence"] = json!(sequence);
            envelope["cursor"] = json!({"generation": "g", "sequence": sequence});
        }
        let parsed: DaemonEventEnvelope = serde_json::from_value(envelope.clone()).unwrap();
        let reparsed: DaemonEventEnvelope =
            serde_json::from_value(serde_json::to_value(&parsed).unwrap()).unwrap();
        prop_assert_eq!(&reparsed, &parsed);
        let widened: DaemonEventEnvelope = serde_json::from_value(widen(envelope, &extras)).unwrap();
        prop_assert_eq!(widened, parsed);
    }

    #[test]
    fn unknown_capabilities_round_trip_untouched(
        capabilities in prop::collection::vec("[a-z_]{1,16}", 0..5),
    ) {
        let frame = json!({
            "type": "daemon_hello",
            "protocol": {"name": "prime-agent.daemon", "version": 7},
            "clientId": "c",
            "serverCapabilities": capabilities,
        });
        let parsed: DaemonOutbound = serde_json::from_value(frame.clone()).unwrap();
        prop_assert_eq!(serde_json::to_value(&parsed).unwrap(), frame);
    }

    #[test]
    fn an_unknown_refusal_code_degrades_to_unknown(
        code in "[a-z_]{1,20}".prop_filter("a code this build knows", |code| !KNOWN_CODES.contains(&code.as_str())),
        extras in unknown_fields(),
    ) {
        let info = widen(json!({"code": code}), &extras);
        prop_assert_eq!(serde_json::from_value::<DaemonErrorInfo>(info).unwrap(), DaemonErrorInfo::Unknown);
    }
}

/// `KNOWN_CODES` mirrors `ERROR_INFOS`, and every known code parses to a typed refusal,
/// so the unknown-code property draws only codes this build does not know.
#[test]
fn every_known_refusal_code_is_typed() {
    for (info, code) in ERROR_INFOS.iter().zip(KNOWN_CODES) {
        let parsed: DaemonErrorInfo = serde_json::from_str(info).unwrap();
        assert_ne!(
            parsed,
            DaemonErrorInfo::Unknown,
            "{code} must parse to its typed variant"
        );
        assert_eq!(serde_json::to_value(&parsed).unwrap()["code"], *code);
    }
    assert_eq!(ERROR_INFOS.len(), KNOWN_CODES.len());
}
