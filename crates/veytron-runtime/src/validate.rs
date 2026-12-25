//! Minimal JSON Schema validation for capability input/output.
//!
//! Supports the subset built-in and manifest schemas use: `type`,
//! `required`, `properties`, `additionalProperties: false`, `items`,
//! `enum`, `minLength`/`maxLength`, `minimum`/`maximum`. Unknown keywords
//! are ignored rather than guessed; full Draft 2020-12 validation arrives
//! with external providers, whose schemas are checked at install time.

use serde_json::Value;

/// Validates `value` against `schema`, returning a path-qualified reason.
///
/// # Errors
/// Human-readable first violation, e.g. `$.text: expected string`.
pub fn validate(schema: &Value, value: &Value) -> Result<(), String> {
    validate_at(schema, value, "$")
}

fn validate_at(schema: &Value, value: &Value, path: &str) -> Result<(), String> {
    let Some(schema) = schema.as_object() else {
        return Ok(());
    };
    if let Some(allowed) = schema.get("enum").and_then(Value::as_array)
        && !allowed.contains(value)
    {
        return Err(format!("{path}: value not in enum"));
    }
    if let Some(kind) = schema.get("type").and_then(Value::as_str) {
        let ok = match kind {
            "object" => value.is_object(),
            "array" => value.is_array(),
            "string" => value.is_string(),
            "boolean" => value.is_boolean(),
            "null" => value.is_null(),
            "number" => value.is_number(),
            "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
            _ => true,
        };
        if !ok {
            return Err(format!("{path}: expected {kind}"));
        }
    }
    if let Some(text) = value.as_str() {
        if let Some(min) = schema.get("minLength").and_then(Value::as_u64)
            && u64::try_from(text.chars().count()).unwrap_or(u64::MAX) < min
        {
            return Err(format!("{path}: shorter than minLength {min}"));
        }
        if let Some(max) = schema.get("maxLength").and_then(Value::as_u64)
            && u64::try_from(text.chars().count()).unwrap_or(u64::MAX) > max
        {
            return Err(format!("{path}: longer than maxLength {max}"));
        }
    }
    if let Some(number) = value.as_f64() {
        if let Some(min) = schema.get("minimum").and_then(Value::as_f64)
            && number < min
        {
            return Err(format!("{path}: below minimum {min}"));
        }
        if let Some(max) = schema.get("maximum").and_then(Value::as_f64)
            && number > max
        {
            return Err(format!("{path}: above maximum {max}"));
        }
    }
    if let Some(object) = value.as_object() {
        if let Some(required) = schema.get("required").and_then(Value::as_array) {
            for key in required.iter().filter_map(Value::as_str) {
                if !object.contains_key(key) {
                    return Err(format!("{path}.{key}: required property missing"));
                }
            }
        }
        let properties = schema.get("properties").and_then(Value::as_object);
        if schema.get("additionalProperties") == Some(&Value::Bool(false))
            && let Some(properties) = properties
        {
            for key in object.keys() {
                if !properties.contains_key(key) {
                    return Err(format!("{path}.{key}: additional property not allowed"));
                }
            }
        }
        if let Some(properties) = properties {
            for (key, subschema) in properties {
                if let Some(child) = object.get(key) {
                    validate_at(subschema, child, &format!("{path}.{key}"))?;
                }
            }
        }
    }
    if let Some(items) = value.as_array()
        && let Some(item_schema) = schema.get("items")
    {
        for (index, item) in items.iter().enumerate() {
            validate_at(item_schema, item, &format!("{path}[{index}]"))?;
        }
    }
    Ok(())
}
