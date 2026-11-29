//! The usage math: the model registry resolution the create path shares, the TS
//! `Usage` wire shape (`empty_usage`), the add/subtract folds, and the own/total +
//! by-model attribution computations.
use super::{ModelRegistry, Value, json};

/// The worker's model registry (auth storage + `models.json`).
pub(crate) fn worker_model_registry(agent_dir: &std::path::Path) -> ModelRegistry {
    let auth = pa_core::auth::AuthStorage::create(agent_dir);
    ModelRegistry::create(auth, agent_dir.join("models.json"))
}

/// The TS `Usage` wire shape (the TS `emptyUsage`).
pub(crate) fn empty_usage() -> Value {
    json!({
        "input": 0,
        "output": 0,
        "cacheRead": 0,
        "cacheWrite": 0,
        "totalTokens": 0,
        "cost": {
            "input": 0,
            "output": 0,
            "cacheRead": 0,
            "cacheWrite": 0,
            "total": 0,
        },
    })
}

/// A typed usage block in the wire shape the folds below add.
fn usage_value(usage: &pa_types::ai::Usage) -> Value {
    serde_json::to_value(usage).unwrap_or_else(|_| empty_usage())
}

/// TS `addAssistantUsage`: fold one usage block into a running total.
fn add_usage(total: &mut Value, usage: &Value) {
    let add_field = |total: &mut Value, field: &str, usage: &Value| {
        let current = total.get(field).and_then(Value::as_u64).unwrap_or(0);
        let add = usage.get(field).and_then(Value::as_u64).unwrap_or(0);
        total[field] = json!(current + add);
    };
    for field in ["input", "output", "cacheRead", "cacheWrite", "totalTokens"] {
        add_field(total, field, usage);
    }
    for field in ["input", "output", "cacheRead", "cacheWrite", "total"] {
        let cost = total
            .get_mut("cost")
            .and_then(Value::as_object_mut)
            .expect("usage totals always carry the cost block");
        // The running total is a float after the first add (TS costs are
        // floats); reading it as u64 dropped everything already banked.
        let current = cost.get(field).and_then(Value::as_f64).unwrap_or(0.0);
        let add = usage
            .get("cost")
            .and_then(|cost| cost.get(field))
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        cost.insert(field.to_string(), json!(current + add));
    }
}

/// TS `subtractAssistantUsage`: remove one usage block, clamping at zero.
fn subtract_usage(total: &mut Value, usage: &Value) {
    let sub_field = |total: &mut Value, field: &str, usage: &Value| {
        let current = total.get(field).and_then(Value::as_u64).unwrap_or(0);
        let sub = usage.get(field).and_then(Value::as_u64).unwrap_or(0);
        total[field] = json!(current.saturating_sub(sub));
    };
    for field in ["input", "output", "cacheRead", "cacheWrite", "totalTokens"] {
        sub_field(total, field, usage);
    }
    for field in ["input", "output", "cacheRead", "cacheWrite", "total"] {
        let cost = total
            .get_mut("cost")
            .and_then(Value::as_object_mut)
            .expect("usage totals always carry the cost block");
        let current = cost.get(field).and_then(Value::as_f64).unwrap_or(0.0);
        let sub = usage
            .get("cost")
            .and_then(|cost| cost.get(field))
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        cost.insert(field.to_string(), json!((current - sub).max(0.0)));
    }
}

/// The attribution rows own usage counts, each id once: a retried durable
/// append can land the same id twice (bytes written, fsync errored), and the
/// second row must not subtract its batch again. First occurrence wins; a row
/// without an id carries no identity to dedupe by.
fn unique_attribution_rows(
    all_entries: &[crate::session_store::SessionEntry],
) -> impl Iterator<Item = &crate::session_store::SessionEntry> + '_ {
    let mut seen = std::collections::HashSet::new();
    all_entries.iter().filter(move |entry| {
        entry.type_ == "child_usage_attributed"
            && (entry.id.is_empty() || seen.insert(entry.id.clone()))
    })
}

/// The branch's cumulative assistant usage (`totalUsage`) minus the child
/// usage attributions targeting those assistants (`ownUsage`). Totals stay
/// cumulative across compactions — compaction shrinks the context, not the spend.
pub(crate) fn compute_own_and_total_usage(
    branch: &[&crate::session_store::SessionEntry],
    all_entries: &[crate::session_store::SessionEntry],
) -> (Value, Value) {
    let mut total = empty_usage();
    let mut branch_assistant_ids = std::collections::HashSet::new();
    for entry in branch {
        if entry.type_ == "message" {
            let Some(message) = entry.fields.get("message") else {
                continue;
            };
            if message.get("role").and_then(Value::as_str) == Some("assistant") {
                branch_assistant_ids.insert(entry.id.clone());
                if let Some(usage) = message.get("usage") {
                    add_usage(&mut total, usage);
                }
            }
        } else if let Some(row) = crate::session_usage::billed_store_row(entry) {
            add_usage(&mut total, &usage_value(&row.usage));
        }
    }
    let mut own = total.clone();
    for entry in unique_attribution_rows(all_entries) {
        let Some(target_id) = entry.fields.get("targetId").and_then(Value::as_str) else {
            continue;
        };
        if branch_assistant_ids.contains(target_id)
            && let Some(child_usage) = entry.fields.get("childUsage")
        {
            subtract_usage(&mut own, child_usage);
        }
    }
    (own, total)
}

/// The branch's own usage broken down by serving model. Assistant rows fold on
/// the model on their envelope; summary rows fold on the model their entry
/// records (TS #2411's auxiliary routing), else the `model_change` timeline
/// (seeded on a windowed load with the boundary model). `None` when any
/// usage-carrying row resolves to no model or the buckets cannot reconcile
/// with `own_usage` (a partial breakdown would not add up).
pub(crate) fn compute_own_usage_by_model(
    branch: &[&crate::session_store::SessionEntry],
    all_entries: &[crate::session_store::SessionEntry],
    own_usage: &Value,
    initial_model: Option<&(String, String)>,
) -> Option<Vec<Value>> {
    // The buckets in first-seen order: JSON arrays keep the fold order,
    // so the display renders the model the session started on first.
    let mut order: Vec<(String, String)> = Vec::new();
    let mut position: std::collections::HashMap<(String, String), usize> =
        std::collections::HashMap::new();
    let mut buckets: Vec<Value> = Vec::new();
    // The branch's model timeline seeded with the retained-window boundary's
    // model on a windowed load (a full history keeps `None` so a foreign file
    // omits the breakdown), plus the assistant id -> bucket map.
    let mut current: Option<(String, String)> = initial_model.cloned();
    let mut assistant_buckets: std::collections::HashMap<&str, usize> =
        std::collections::HashMap::new();
    let mut unresolved = false;
    let mut bucket_for =
        |key: Option<(String, String)>, buckets: &mut Vec<Value>| -> Option<usize> {
            let key = key?;
            let at = *position.entry(key.clone()).or_insert_with(|| {
                order.push(key);
                buckets.push(empty_usage());
                buckets.len() - 1
            });
            Some(at)
        };
    for entry in branch {
        match entry.type_.as_str() {
            "model_change" => {
                let provider = entry
                    .fields
                    .get("provider")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let model_id = entry
                    .fields
                    .get("modelId")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                current = (!provider.is_empty() && !model_id.is_empty())
                    .then(|| (provider.to_string(), model_id.to_string()));
            }
            "message" => {
                let Some(message) = entry.fields.get("message") else {
                    continue;
                };
                if message.get("role").and_then(Value::as_str) != Some("assistant") {
                    continue;
                }
                let usage = message.get("usage");
                if usage.is_none() {
                    // An assistant row without usage bills nothing; an attribution
                    // targeting it subtracts from a zero base.
                    continue;
                }
                // The serving model on the envelope outranks the timeline
                // (the row is the request's own record).
                let provider = message
                    .get("provider")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let model_id = message
                    .get("model")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let key = (!provider.is_empty() && !model_id.is_empty())
                    .then(|| (provider.to_string(), model_id.to_string()))
                    .or(current.clone());
                match bucket_for(key, &mut buckets) {
                    Some(at) => {
                        add_usage(&mut buckets[at], usage.expect("checked"));
                        assistant_buckets.insert(entry.id.as_str(), at);
                    }
                    None => unresolved = true,
                }
            }
            _ => {
                let Some(row) = crate::session_usage::billed_store_row(entry) else {
                    continue;
                };
                // A billed row's recorded serving model (TS #2411's auxiliary routing)
                // outranks the timeline: the timeline names the current model, not the one billed.
                match bucket_for(row.model.or_else(|| current.clone()), &mut buckets) {
                    Some(at) => add_usage(&mut buckets[at], &usage_value(&row.usage)),
                    None => unresolved = true,
                }
            }
        }
    }
    if unresolved {
        return None;
    }
    for entry in unique_attribution_rows(all_entries) {
        let Some(target_id) = entry.fields.get("targetId").and_then(Value::as_str) else {
            continue;
        };
        let (Some(at), Some(child_usage)) = (
            assistant_buckets.get(target_id).copied(),
            entry.fields.get("childUsage"),
        ) else {
            continue;
        };
        subtract_usage(&mut buckets[at], child_usage);
    }
    // Reconciliation: the buckets must sum to the node's own usage (tokens
    // exactly, costs last-ulp drift). An attribution larger than its target
    // row's bucket would overstate the buckets — omit the breakdown then.
    let mut summed = empty_usage();
    for bucket in &buckets {
        add_usage(&mut summed, bucket);
    }
    for field in ["input", "output", "cacheRead", "cacheWrite", "totalTokens"] {
        if summed[field] != own_usage[field] {
            return None;
        }
    }
    for field in ["input", "output", "cacheRead", "cacheWrite", "total"] {
        let summed_cost = summed["cost"][field].as_f64().unwrap_or_default();
        let own_cost = own_usage["cost"][field].as_f64().unwrap_or_default();
        if (summed_cost - own_cost).abs() > 1e-9 * (1.0 + summed_cost.max(own_cost)) {
            return None;
        }
    }
    Some(
        order
            .into_iter()
            .zip(buckets)
            .map(|((provider, model_id), own_usage)| {
                json!({ "provider": provider, "id": model_id, "ownUsage": own_usage })
            })
            .collect(),
    )
}

/// A transcript's own usage split by model: the same branch fold `/context`
/// renders for a live child, kept only when it reconciles with `summary`
/// (the whole-file snapshot a delete bills), so a deleted child's buckets
/// always add up to its billed spend. `None` when the file is unreadable,
/// a usage row resolves to no model, or the two folds disagree (a
/// branched transcript).
pub(crate) fn own_usage_by_model_of(
    path: &std::path::Path,
    summary: &crate::session_usage::SessionUsageSummary,
) -> Option<Vec<crate::session_usage::ModelUsageSummary>> {
    let store = crate::session_store::SessionFile::open(path).ok()?;
    let branch = store.branch_bridged();
    let (own_usage, _) = compute_own_and_total_usage(&branch, store.entries());
    let buckets = compute_own_usage_by_model(
        &branch,
        store.entries(),
        &own_usage,
        store.window_boundary_model().as_ref(),
    )?;
    let tokens = |usage: &Value, field: &str| usage[field].as_u64().unwrap_or_default();
    let by_model: Vec<crate::session_usage::ModelUsageSummary> = buckets
        .iter()
        .map(|bucket| {
            let usage = &bucket["ownUsage"];
            crate::session_usage::ModelUsageSummary {
                provider: bucket["provider"].as_str().unwrap_or_default().to_string(),
                id: bucket["id"].as_str().unwrap_or_default().to_string(),
                input: tokens(usage, "input"),
                output: tokens(usage, "output"),
                cache_read: tokens(usage, "cacheRead"),
                cache_write: tokens(usage, "cacheWrite"),
                cost: usage["cost"]["total"].as_f64().unwrap_or_default(),
            }
        })
        .collect();
    let input: u64 = by_model
        .iter()
        .map(|model| model.input + model.cache_read + model.cache_write)
        .sum();
    let output: u64 = by_model.iter().map(|model| model.output).sum();
    let cost: f64 = by_model.iter().map(|model| model.cost).sum();
    let reconciles = input == summary.input_tokens
        && output == summary.output_tokens
        && (cost - summary.cost).abs() <= 1e-9 * (1.0 + cost.max(summary.cost));
    reconciles.then_some(by_model)
}
