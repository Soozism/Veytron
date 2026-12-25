//! Built-in pure transform capabilities (ADR 0007): in-process, allowlist
//! only, no IO, no network, no filesystem. They execute through the same
//! executor, policy and journal as any other capability.

use semver::Version;
use serde_json::{Value, json};
use veytron_core::{
    CapabilityDescriptor, CapabilityId, DataClassification, ErrorKind, Health, Idempotency,
    Lifecycle, ProviderId, SideEffect, Streaming, TrustTier,
};

use crate::policy::canonical_json;
use crate::registry::ProviderOffer;

/// Provider id of the built-in transform provider.
pub const BUILTIN_PROVIDER_ID: &str = "veytron-builtin";

#[allow(clippy::expect_used)] // compile-time constant ids, covered by tests
fn descriptor(
    id: &str,
    title: &str,
    description: &str,
    input_schema: Value,
    output_schema: Value,
) -> CapabilityDescriptor {
    CapabilityDescriptor {
        // Allowlist ids are compile-time constants validated by tests.
        id: CapabilityId::parse(id).unwrap_or_else(|_| {
            CapabilityId::parse("text.trim.generate").expect("constant id is valid")
        }),
        version: Version::new(1, 0, 0),
        title: title.to_owned(),
        description: description.to_owned(),
        input_schema,
        output_schema,
        side_effect: SideEffect::None,
        idempotency: Idempotency::Idempotent,
        streaming: Streaming::None,
        errors: vec![ErrorKind::InvalidInput],
        timeout_ms: 5_000,
        data_classification: DataClassification::Personal,
        deprecated: false,
        replaced_by: None,
    }
}

#[allow(clippy::expect_used, clippy::missing_panics_doc)] // constant ids, tested
/// The complete built-in allowlist as registry offers (trust T0, ready).
#[must_use]
pub fn builtin_offers() -> Vec<ProviderOffer> {
    let text_in = json!({
        "type": "object",
        "properties": {"text": {"type": "string", "maxLength": 100_000}},
        "required": ["text"],
        "additionalProperties": false
    });
    let text_out = json!({
        "type": "object",
        "properties": {"text": {"type": "string"}},
        "required": ["text"],
        "additionalProperties": false
    });
    let descriptors = vec![
        descriptor(
            "text.trim.generate",
            "Trim text",
            "Removes leading and trailing whitespace from text.",
            text_in.clone(),
            text_out.clone(),
        ),
        descriptor(
            "text.case.generate",
            "Change text case",
            "Converts text to upper or lower case.",
            json!({
                "type": "object",
                "properties": {
                    "text": {"type": "string", "maxLength": 100_000},
                    "mode": {"type": "string", "enum": ["upper", "lower"]}
                },
                "required": ["text", "mode"],
                "additionalProperties": false
            }),
            text_out,
        ),
        descriptor(
            "json.canonical.generate",
            "Canonicalize JSON",
            "Returns the canonical JSON text (sorted keys) of any JSON value.",
            json!({
                "type": "object",
                "properties": {"value": {}},
                "required": ["value"],
                "additionalProperties": false
            }),
            json!({
                "type": "object",
                "properties": {"canonical": {"type": "string"}},
                "required": ["canonical"],
                "additionalProperties": false
            }),
        ),
    ];
    descriptors
        .into_iter()
        .map(|descriptor| ProviderOffer {
            provider_id: ProviderId::new(BUILTIN_PROVIDER_ID).expect("constant id is valid"),
            descriptor,
            trust_tier: TrustTier::T0,
            lifecycle: Lifecycle::Ready,
            health: Health::Healthy,
        })
        .collect()
}

/// True when the capability is on the built-in allowlist.
#[must_use]
pub fn is_builtin(capability_id: &CapabilityId) -> bool {
    builtin_offers()
        .iter()
        .any(|offer| &offer.descriptor.id == capability_id)
}

/// Executes one built-in transform. Pure: same input, same output, no IO.
///
/// # Errors
/// [`ErrorKind::InvalidInput`] for malformed input, [`ErrorKind::Unavailable`]
/// for a capability not on the allowlist.
pub fn invoke_builtin(capability_id: &CapabilityId, input: &Value) -> Result<Value, ErrorKind> {
    let text = |input: &Value| {
        input
            .get("text")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or(ErrorKind::InvalidInput)
    };
    match capability_id.as_str() {
        "text.trim.generate" => Ok(json!({"text": text(input)?.trim()})),
        "text.case.generate" => {
            let value = text(input)?;
            match input.get("mode").and_then(Value::as_str) {
                Some("upper") => Ok(json!({"text": value.to_uppercase()})),
                Some("lower") => Ok(json!({"text": value.to_lowercase()})),
                _ => Err(ErrorKind::InvalidInput),
            }
        }
        "json.canonical.generate" => {
            let value = input.get("value").ok_or(ErrorKind::InvalidInput)?;
            Ok(json!({"canonical": canonical_json(value)}))
        }
        _ => Err(ErrorKind::Unavailable),
    }
}
