//! `SubagentStart`/`SubagentStop` for the kernel's RLM child agents: a
//! child starts when an `rlm.run` reply hands back its spawn handle, and
//! stops the first time the session learns it settled, from whichever comes
//! first: an `rlm.collect` result marked settled, an `rlm.list_subagents`
//! row no longer running, or the parent's terminal-notice row (a child that
//! ended without replying, failed, or was cancelled). Each child stops once.

use std::sync::{Mutex, PoisonError};

use serde_json::Value;

/// The most children tracked per session; the oldest is forgotten first
/// (a later settle then fires as an unknown child's).
const MAX_TRACKED_CHILDREN: usize = 256;

/// One child agent, as the hooks present it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Child {
    /// `agent_id`: the child's RLM id.
    pub id: String,
    /// `agent_type`: the child's session name (children have names, not
    /// roles).
    pub name: String,
    /// The child's session directory, when the host reported it.
    pub session_dir: Option<String>,
}

/// A child that settled, with its last words when known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettledChild {
    pub child: Child,
    /// The child's final answer, or its error.
    pub last_message: Option<String>,
}

#[derive(Debug, Clone)]
struct Tracked {
    child: Child,
    stopped: bool,
}

/// One session's child agents.
#[derive(Debug, Default)]
pub struct Children {
    known: Mutex<Vec<Tracked>>,
}

fn string(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

impl Children {
    /// The children still running, oldest first.
    #[must_use]
    pub fn running(&self) -> Vec<Child> {
        self.known
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|tracked| !tracked.stopped)
            .map(|tracked| tracked.child.clone())
            .collect()
    }

    /// Read an `rlm.run` reply (the spawn handle): `Some` for the child it
    /// started.
    pub fn started(&self, reply: &Value) -> Option<Child> {
        let child = Child {
            id: string(reply, "rlm_child_id")?,
            name: string(reply, "name").unwrap_or_default(),
            session_dir: string(reply, "session_dir"),
        };
        let mut known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        if known.iter().any(|tracked| tracked.child.id == child.id) {
            return None;
        }
        if known.len() >= MAX_TRACKED_CHILDREN {
            known.remove(0);
        }
        known.push(Tracked {
            child: child.clone(),
            stopped: false,
        });
        Some(child)
    }

    /// Mark child `id` stopped: `Some` the first time (an unknown child is
    /// tracked as stopped), `None` once it already stopped.
    fn settle(
        &self,
        id: String,
        name: Option<String>,
        session_dir: Option<String>,
        last_message: Option<String>,
    ) -> Option<SettledChild> {
        let mut known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        let child = match known.iter_mut().find(|tracked| tracked.child.id == id) {
            Some(tracked) if tracked.stopped => return None,
            Some(tracked) => {
                tracked.stopped = true;
                if tracked.child.session_dir.is_none() {
                    tracked.child.session_dir = session_dir;
                }
                tracked.child.clone()
            }
            None => {
                let child = Child {
                    id,
                    name: name.unwrap_or_default(),
                    session_dir,
                };
                if known.len() >= MAX_TRACKED_CHILDREN {
                    known.remove(0);
                }
                known.push(Tracked {
                    child: child.clone(),
                    stopped: true,
                });
                child
            }
        };
        Some(SettledChild {
            child,
            last_message,
        })
    }

    /// The children a host request's reply reports settled for the first
    /// time: `rlm.collect` results marked `settled`, `rlm.list_subagents`
    /// rows no longer `running`.
    pub fn settled_in_reply(&self, request_type: &str, reply: &Value) -> Vec<SettledChild> {
        let (rows, key) = match request_type {
            "rlm.collect" => (reply.get("results"), "results"),
            "rlm.list_subagents" => (reply.get("subagents"), "subagents"),
            _ => return Vec::new(),
        };
        let Some(rows) = rows.and_then(Value::as_array) else {
            return Vec::new();
        };
        rows.iter()
            .filter(|row| {
                if key == "results" {
                    row.get("settled").and_then(Value::as_bool) == Some(true)
                } else {
                    row.get("status")
                        .and_then(Value::as_str)
                        .is_some_and(|status| status != "running")
                }
            })
            .filter_map(|row| {
                self.settle(
                    string(row, "rlm_child_id")?,
                    string(row, "session_name"),
                    string(row, "session_dir"),
                    string(row, "answer_text")
                        .or_else(|| string(row, "answer_preview"))
                        .or_else(|| string(row, "error")),
                )
            })
            .collect()
    }

    /// The child a terminal-notice row (`rlm_child_terminal_notice`,
    /// `rlm_child_failure`, by its `details`) reports settled for the
    /// first time.
    pub fn settled_by_notice(&self, details: &Value) -> Option<SettledChild> {
        self.settle(
            string(details, "childId")?,
            string(details, "sessionName"),
            None,
            string(details, "lastAssistantTextPreview").or_else(|| string(details, "error")),
        )
    }
}
