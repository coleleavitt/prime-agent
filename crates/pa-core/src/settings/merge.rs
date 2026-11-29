//! Deep-merge and migration.

use serde_json::Value;

use super::types::Settings;

/// Deep merge: overrides win; nested objects merge recursively; arrays and scalars replace.
pub fn deep_merge(base: &Settings, overrides: &Settings) -> Settings {
    let mut base_value = serde_json::to_value(base).unwrap_or_default();
    let overrides_value = serde_json::to_value(overrides).unwrap_or_default();
    merge_values(&mut base_value, &overrides_value);
    serde_json::from_value(base_value).unwrap_or_default()
}

fn merge_values(base: &mut Value, overrides: &Value) {
    match (base, overrides) {
        (Value::Object(base_obj), Value::Object(overrides_obj)) => {
            for (key, value) in overrides_obj {
                // `null` means the key is unset (TS documents omit undefined
                // keys); it must never override a real value.
                if value.is_null() {
                    continue;
                }
                match base_obj.get_mut(key) {
                    Some(existing) if existing.is_object() && value.is_object() => {
                        merge_values(existing, value);
                    }
                    _ => {
                        base_obj.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        (base_slot, value) => {
            if !value.is_null() {
                *base_slot = value.clone();
            }
        }
    }
}

/// Migrate legacy settings shapes (queueMode, websockets, skills object,
/// retry.maxDelayMs, telemetry bool, bad markdown).
pub fn migrate(document: &mut serde_json::Map<String, Value>) {
    if let Some(queue_mode) = document.remove("queueMode") {
        document.entry("steeringMode").or_insert(queue_mode);
    }
    if !document.contains_key("transport")
        && let Some(websockets) = document.remove("websockets")
        && websockets.is_boolean()
    {
        let transport = if websockets == Value::Bool(true) {
            "websocket"
        } else {
            "sse"
        };
        document.insert("transport".into(), Value::String(transport.into()));
    }
    if let Some(skills) = document.remove("skills") {
        if let Value::Object(mut skills_obj) = skills {
            if let Some(flag) = skills_obj.remove("enableSkillCommands")
                && document.get("enableSkillCommands").is_none()
            {
                document.insert("enableSkillCommands".into(), flag);
            }
            match skills_obj.remove("customDirectories") {
                Some(Value::Array(dirs)) if !dirs.is_empty() => {
                    document.insert("skills".into(), Value::Array(dirs));
                }
                _ => {}
            }
        } else {
            document.insert("skills".into(), skills);
        }
    }
    if let Some(Value::Object(retry)) = document.get_mut("retry") {
        let max_delay = retry.remove("maxDelayMs");
        if let Some(Value::Number(delay)) = max_delay {
            let provider = retry
                .entry("provider")
                .or_insert_with(|| Value::Object(serde_json::Map::new()));
            if let Some(provider_obj) = provider.as_object_mut() {
                provider_obj
                    .entry("maxRetryDelayMs")
                    .or_insert(Value::Number(delay));
            }
        }
    }
    match document.get_mut("telemetry") {
        Some(Value::Bool(enabled)) => {
            let mut map = serde_json::Map::new();
            map.insert("enabled".into(), Value::Bool(*enabled));
            document.insert("telemetry".into(), Value::Object(map));
        }
        Some(other) if !other.is_object() => {
            document.remove("telemetry");
        }
        _ => {}
    }
    if let Some(markdown) = document.get("markdown")
        && !markdown.is_object()
    {
        document.remove("markdown");
    }
}
