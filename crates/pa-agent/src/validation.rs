//! Tool-argument validation, the TS `validateToolArguments` contract: the
//! JSON Schema subset the product's tool schemas use, with the same
//! primitive coercion behavior. The error message format matches the TS
//! reference exactly so surfaced text is identical.

use serde_json::Value;

/// Validates tool call arguments against the tool's JSON Schema, returning
/// the validated (and potentially coerced) arguments.
///
/// # Errors
///
/// Returns the preformatted validation error message (TS throws
/// `Error(message)`; the caller wraps it into an error tool result).
pub fn validate_tool_arguments(
    tool_name: &str,
    schema: &Value,
    arguments: &Value,
) -> Result<Value, String> {
    let mut args = arguments.clone();
    coerce(schema, &mut args);
    let mut errors = Vec::new();
    check(schema, &args, "", &mut errors);
    if errors.is_empty() {
        return Ok(args);
    }
    let error_lines = errors
        .iter()
        .map(|(path, message)| format!("  - {path}: {message}"))
        .collect::<Vec<_>>()
        .join("\n");
    let error_lines = if error_lines.is_empty() {
        "Unknown validation error".to_string()
    } else {
        error_lines
    };
    let received =
        serde_json::to_string_pretty(arguments).unwrap_or_else(|_| arguments.to_string());
    Err(format!(
        "Validation failed for tool \"{tool_name}\":\n{error_lines}\n\nReceived arguments:\n{received}"
    ))
}

fn schema_type(schema: &Value) -> Vec<&str> {
    match schema.get("type") {
        Some(Value::String(s)) => vec![s.as_str()],
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    }
}

/// Primitive coercion mirroring TS's plain-JSON-schema path
/// (`coercePrimitiveByType`; Rust schemas carry no `TypeBox` metadata, so
/// `Value.Convert`'s looser rules never apply): strings parse into
/// number/boolean when the schema requests it (numbers as JS `Number(text)`),
/// and numbers/booleans stringify (as JS `String(x)`) when it requests a string.
fn coerce(schema: &Value, value: &mut Value) {
    let types = schema_type(schema);
    // TS `matchesUnionMember`: under a multi-type `type`, a value that
    // already is one of the members is kept as it is (unknown type names
    // match nothing here, unlike in `check`).
    let matches_union_member = types.len() > 1
        && types.iter().any(|ty| {
            matches!(
                *ty,
                "number" | "integer" | "boolean" | "string" | "null" | "array" | "object"
            ) && type_matches(ty, value)
        });
    if types.is_empty() || matches_union_member {
        coerce_children(schema, value);
        return;
    }
    for ty in types {
        match (ty, &*value) {
            // TS converts a non-blank string through JS `Number(text)` and
            // keeps it only when finite (an integer, for `integer`).
            ("number" | "integer", Value::String(s)) if !pa_types::js::js_trim(s).is_empty() => {
                let n = pa_types::js::js_number(s);
                if n.is_finite() && (ty == "number" || n.fract() == 0.0) {
                    *value = number_value(n);
                    return coerce_children(schema, value);
                }
            }
            // A whole double under `integer` (`9.3e18`, `-2^63`) becomes the
            // JSON integer `JSON.stringify` writes for it when one holds it.
            ("integer", Value::Number(n)) if !n.is_i64() && !n.is_u64() => {
                if let Some(whole) = n.as_f64().filter(|n| n.fract() == 0.0) {
                    *value = number_value(whole);
                    return coerce_children(schema, value);
                }
            }
            // TS's plain-JSON-schema `coercePrimitiveByType`: exactly
            // "true"/"false", the numbers 1/0 and `null`; no trim, no case
            // folding ("TRUE" and "1" convert only under `TypeBox`
            // `Value.Convert`, which Rust schemas, carrying no `TypeBox`
            // metadata, never take).
            ("boolean", Value::String(s)) if s == "true" || s == "false" => {
                *value = Value::Bool(s == "true");
                return coerce_children(schema, value);
            }
            ("boolean", Value::Number(n)) => {
                if let Some(flag) = n.as_f64().and_then(js_bool_of_number) {
                    *value = Value::Bool(flag);
                    return coerce_children(schema, value);
                }
            }
            ("boolean", Value::Null) => {
                *value = Value::Bool(false);
                return coerce_children(schema, value);
            }
            // JS `String(n)` of the double TS parsed.
            ("string", Value::Number(n)) => {
                let text = n
                    .as_f64()
                    .map_or_else(|| n.to_string(), pa_types::js::js_number_to_string);
                *value = Value::String(text);
                return coerce_children(schema, value);
            }
            ("string", Value::Bool(b)) => {
                *value = Value::String(b.to_string());
                return coerce_children(schema, value);
            }
            _ => {}
        }
    }
    coerce_children(schema, value);
}

fn coerce_children(schema: &Value, value: &mut Value) {
    let properties = match schema.get("properties") {
        Some(Value::Object(p)) => p.clone(),
        _ => return,
    };
    match value {
        Value::Object(map) => {
            for (key, sub_schema) in &properties {
                if let Some(v) = map.get_mut(key) {
                    coerce(sub_schema, v);
                }
            }
            // Coerce entries under `additionalProperties: { ... }` schemas too.
            if let Some(additional_schema) = schema.get("additionalProperties")
                && additional_schema.is_object()
            {
                for (key, v) in map.iter_mut() {
                    if !properties.contains_key(key) {
                        coerce(additional_schema, v);
                    }
                }
            }
        }
        Value::Array(items) => {
            if let Some(Value::Array(item_schemas)) = schema.get("items") {
                // Positional tuple validation; coerce each pair.
                for (i, item) in items.iter_mut().enumerate() {
                    if let Some(s) = item_schemas.get(i) {
                        coerce(s, item);
                    }
                }
            } else if let Some(item_schema) = schema.get("items") {
                for item in items.iter_mut() {
                    coerce(item_schema, item);
                }
            }
        }
        _ => {}
    }
}

/// A coerced double as a JSON number: a whole value that `i64` or `u64`
/// holds exactly becomes a JSON integer (the number `JSON.stringify` writes);
/// any other finite double (a fraction, or a whole value past `u64`) stays a
/// JSON double, which `integer` still accepts when it has no fraction.
fn number_value(n: f64) -> Value {
    const TWO_63: f64 = 9_223_372_036_854_775_808.0;
    const TWO_64: f64 = 18_446_744_073_709_551_616.0;
    if n.fract() == 0.0 && (-TWO_63..TWO_63).contains(&n) {
        #[expect(
            clippy::cast_possible_truncation,
            reason = "whole and inside [-2^63, 2^63): the conversion is exact"
        )]
        let whole = n as i64;
        Value::from(whole)
    } else if n.fract() == 0.0 && (TWO_63..TWO_64).contains(&n) {
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "whole and inside [2^63, 2^64): the conversion is exact"
        )]
        let whole = n as u64;
        Value::from(whole)
    } else {
        serde_json::Number::from_f64(n).map_or(Value::Null, Value::Number)
    }
}

/// TS's `value === 1` / `value === 0` (so `1.0` and `-0` count).
#[expect(clippy::float_cmp, reason = "JS strict equality against exact 1 and 0")]
fn js_bool_of_number(n: f64) -> Option<bool> {
    if n == 1.0 {
        Some(true)
    } else if n == 0.0 {
        Some(false)
    } else {
        None
    }
}

/// JS `Number.isInteger`: a JSON integer, or a finite double with no
/// fraction (`1e20` is an integer to TS though no Rust integer type holds it).
fn is_js_integer(value: &Value) -> bool {
    match value {
        Value::Number(n) => {
            n.is_i64()
                || n.is_u64()
                || n.as_f64()
                    .is_some_and(|n| n.is_finite() && n.fract() == 0.0)
        }
        _ => false,
    }
}

/// Instance path formatting mirroring TS `formatValidationPath`: the
/// empty path reads as `root`.
fn format_path(path: &str) -> String {
    if path.is_empty() {
        "root".to_string()
    } else {
        path.to_string()
    }
}

/// Check `value` against `schema`, appending `(path, message)` errors.
#[expect(
    clippy::too_many_lines,
    reason = "one arm per JSON Schema keyword, mirroring the TS reference's shape"
)]
fn check(schema: &Value, value: &Value, path: &str, errors: &mut Vec<(String, String)>) {
    let types = schema_type(schema);
    if !types.is_empty() && !types.iter().any(|ty| type_matches(ty, value)) {
        let expected = types.join("/");
        let found = type_name(value);
        let base = format_path(path);
        errors.push((base, format!("Expected {expected}, received {found}")));
        // Type mismatch: deeper checks would only add noise.
        return;
    }

    if let Some(Value::Array(enum_values)) = schema.get("enum")
        && !enum_values.iter().any(|allowed| allowed == value)
    {
        let base = format_path(path);
        errors.push((
            base,
            "Value did not match any of the expected enum values".to_string(),
        ));
    }
    if let Some(expected_const) = schema.get("const")
        && expected_const != value
    {
        let base = format_path(path);
        errors.push((
            base,
            "Value did not match the expected const value".to_string(),
        ));
    }

    match value {
        Value::Object(map) if types.contains(&"object") || schema.get("properties").is_some() => {
            if let Some(Value::Object(properties)) = schema.get("properties") {
                for (key, sub_schema) in properties {
                    let sub_path = if path.is_empty() {
                        key.clone()
                    } else {
                        format!("{path}.{key}")
                    };
                    if let Some(v) = map.get(key) {
                        check(sub_schema, v, &sub_path, errors);
                    } else {
                        // Optional properties are skipped, mirroring
                        // standard JSON Schema.
                    }
                }
            }
            if let Some(Value::Array(required)) = schema.get("required") {
                for req in required.iter().filter_map(Value::as_str) {
                    if !map.contains_key(req) {
                        let base = format_path(path);
                        errors.push((base, format!("Required property '{req}' is missing")));
                    }
                }
            }
            if schema.get("additionalProperties").and_then(Value::as_bool) == Some(false)
                && let Some(Value::Object(properties)) = schema.get("properties")
            {
                for key in map.keys() {
                    if !properties.contains_key(key) {
                        let sub_path = if path.is_empty() {
                            key.clone()
                        } else {
                            format!("{path}.{key}")
                        };
                        errors.push((
                            sub_path,
                            "Property is not allowed by additionalProperties".to_string(),
                        ));
                    }
                }
            }
        }
        Value::Array(items) => {
            if let Some(Value::Array(item_schemas)) = schema.get("items") {
                for (index, item) in items.iter().enumerate() {
                    let sub_path = if path.is_empty() {
                        index.to_string()
                    } else {
                        format!("{path}.{index}")
                    };
                    if let Some(sub_schema) = item_schemas.get(index) {
                        check(sub_schema, item, &sub_path, errors);
                    }
                }
            } else if let Some(item_schema) = schema.get("items") {
                for (index, item) in items.iter().enumerate() {
                    let sub_path = if path.is_empty() {
                        index.to_string()
                    } else {
                        format!("{path}.{index}")
                    };
                    check(item_schema, item, &sub_path, errors);
                }
            }
        }
        Value::Number(n) => {
            if let Some(min) = schema.get("minimum").and_then(Value::as_f64)
                && n.as_f64().unwrap_or(f64::MIN) < min
            {
                let base = format_path(path);
                errors.push((
                    base,
                    format!("Expected value to be greater than or equal to {min}"),
                ));
            }
            if let Some(max) = schema.get("maximum").and_then(Value::as_f64)
                && n.as_f64().unwrap_or(f64::MAX) > max
            {
                let base = format_path(path);
                errors.push((
                    base,
                    format!("Expected value to be less than or equal to {max}"),
                ));
            }
        }
        _ => {}
    }
}

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => {
            if is_js_integer(value) {
                "integer"
            } else {
                "number"
            }
        }
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn type_matches(ty: &str, value: &Value) -> bool {
    match ty {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "integer" => is_js_integer(value),
        "number" => value.is_number(),
        "string" => value.is_string(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        _ => true,
    }
}
