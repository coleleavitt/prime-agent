use super::*;

const MAIN: Option<RequestOrigin> = Some(RequestOrigin::MainThread);

fn config() -> Config {
    Config::from_lookup(&|_| None)
}

fn armed_at(touch: &CacheTouch, now_ms: i64) {
    touch.sent(MAIN, true, now_ms);
    assert!(touch.responded(
        "acct",
        "https://api/",
        Some("active"),
        Some("req_1"),
        now_ms
    ));
}

#[test]
fn the_defaults_are_claude_code_s() {
    assert_eq!(
        config(),
        Config {
            enabled: true,
            interval_ms: 30_000,
            window_ms: 60 * 60_000
        }
    );
    let tuned = Config::from_lookup(&|name| match name {
        ENABLE_ENV => Some("0".to_string()),
        INTERVAL_ENV => Some("5".to_string()),
        WINDOW_ENV => Some("5000".to_string()),
        _ => None,
    });
    assert_eq!(
        tuned,
        Config {
            enabled: false,
            interval_ms: 10_000,
            window_ms: 1_440 * 60_000
        }
    );
}

/// Only a subscriber's hour-cached main conversation asks for the beta,
/// and never again once the server turned it down.
#[test]
fn only_the_hour_cached_main_conversation_asks() {
    let touch = CacheTouch::default();
    let config = config();
    assert!(touch.wants_beta(MAIN, CacheRetention::Long, &config, 0));
    assert!(!touch.wants_beta(MAIN, CacheRetention::Short, &config, 0));
    for origin in [
        Some(RequestOrigin::Subagent),
        Some(RequestOrigin::Helper),
        None,
    ] {
        assert!(!touch.wants_beta(origin, CacheRetention::Long, &config, 0));
    }
    let off = Config {
        enabled: false,
        ..config
    };
    assert!(!touch.wants_beta(MAIN, CacheRetention::Long, &off, 0));
    touch.refuse_beta();
    assert!(!touch.wants_beta(MAIN, CacheRetention::Long, &config, 0));
}

/// `active` with a request id arms the entry; any other answer drops it,
/// and a response without the header (a helper's) changes nothing.
#[test]
fn the_response_header_arms_and_disarms() {
    let touch = CacheTouch::default();
    armed_at(&touch, 0);
    assert_eq!(
        touch
            .armed()
            .map(|armed| (armed.request_id, armed.base_url)),
        Some(("req_1".to_string(), "https://api".to_string()))
    );
    assert!(!touch.responded("acct", "https://api", None, Some("req_2"), 1));
    assert!(touch.armed().is_some());
    assert!(!touch.responded("acct", "https://api", Some("active"), None, 1));
    assert!(touch.armed().is_none());
    armed_at(&touch, 2);
    assert!(!touch.responded("acct", "https://api", Some("inactive"), Some("req_3"), 3));
    assert!(touch.armed().is_none());
    armed_at(&touch, 4);
    touch.sent(MAIN, false, 5);
    assert!(touch.armed().is_none());
}

/// The entry is touched while the conversation saw a request within the
/// window, waits once it has been idle longer, and lapses when nothing
/// renewed it for five minutes.
#[test]
fn touches_follow_activity_and_lapse() {
    let touch = CacheTouch::default();
    let config = config();
    armed_at(&touch, 0);
    let Plan::Touch(armed) = touch.plan(&config, 30_000) else {
        panic!("a touch is due");
    };
    touch.touched(&armed.request_id, TouchOutcome::Renewed, &config, 30_000);
    // Renewed every interval, the entry outlives its five minutes.
    for step in 2..=20 {
        let now = step * 30_000;
        assert!(matches!(touch.plan(&config, now), Plan::Touch(_)), "{now}");
        touch.touched("req_1", TouchOutcome::Renewed, &config, now);
    }
    // An hour after the last request the user counts as away: no touches,
    // and the entry lapses five minutes after its last renewal.
    let last = 60 * 60_000;
    touch.touched("req_1", TouchOutcome::Renewed, &config, last);
    assert_eq!(touch.plan(&config, last + 1_000), Plan::Wait);
    assert_eq!(touch.plan(&config, last + LAPSE_MS), Plan::Lapsed);
    assert_eq!(touch.plan(&config, last + LAPSE_MS + 1), Plan::Idle);
}

/// Claude Code's outcomes: three not-founds drop the entry, a refusal
/// stops the sender for an hour, a busy server backs off.
#[test]
fn touch_outcomes_follow_claude_code() {
    let config = config();
    let touch = CacheTouch::default();
    armed_at(&touch, 0);
    for _ in 0..2 {
        touch.touched("req_1", TouchOutcome::NotFound, &config, 1);
        assert!(touch.armed().is_some());
    }
    touch.touched("req_1", TouchOutcome::NotFound, &config, 1);
    assert!(touch.armed().is_none());

    armed_at(&touch, 0);
    touch.touched("req_1", TouchOutcome::Busy(None), &config, 1_000);
    assert_eq!(touch.plan(&config, 1_000 + 44_999), Plan::Wait);
    assert!(matches!(
        touch.plan(&config, 1_000 + 45_000),
        Plan::Touch(_)
    ));
    touch.touched("req_1", TouchOutcome::Busy(Some(20_000)), &config, 2_000);
    assert!(matches!(touch.plan(&config, 22_000), Plan::Touch(_)));
    // A stale outcome for another request changes nothing.
    touch.touched("req_old", TouchOutcome::Refused, &config, 2_000);
    assert!(touch.armed().is_some());

    touch.touched("req_1", TouchOutcome::Refused, &config, 3_000);
    assert!(touch.armed().is_none());
    assert!(!touch.wants_beta(MAIN, CacheRetention::Long, &config, 3_000 + REFUSAL_MS - 1));
    assert!(touch.wants_beta(MAIN, CacheRetention::Long, &config, 3_000 + REFUSAL_MS));
}

#[test]
fn statuses_map_to_outcomes() {
    for (status, outcome) in [
        (200, TouchOutcome::Renewed),
        (204, TouchOutcome::Renewed),
        (404, TouchOutcome::NotFound),
        (400, TouchOutcome::Refused),
        (403, TouchOutcome::Refused),
        (429, TouchOutcome::Busy(Some(5))),
        (529, TouchOutcome::Busy(Some(5))),
        (401, TouchOutcome::Failed),
    ] {
        assert_eq!(
            TouchOutcome::of_status(status, Some(5)),
            outcome,
            "{status}"
        );
    }
}
