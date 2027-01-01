//! Fail-closed JSON Schema validation for capability input/output.
//!
//! The capability contract names JSON Schema Draft 2020-12 and requires
//! invalid input to be rejected before it reaches a provider. This
//! validator enforces the structural subset of that draft exactly:
//! `type` (single or array), `enum`, `const`, numeric bounds and
//! `multipleOf`, string lengths, array/object size bounds,
//! `properties`, `required`, `additionalProperties` (boolean or schema,
//! with or without `properties`), `propertyNames`,
//! `dependentRequired`/`dependentSchemas` (and legacy `dependencies`),
//! `items`/`prefixItems` (and legacy tuple `items`/`additionalItems`),
//! `contains` with `minContains`/`maxContains`, `uniqueItems`,
//! composition (`allOf`/`anyOf`/`oneOf`/`not`/`if`/`then`/`else`),
//! boolean schemas, and local `$ref` into `$defs`/`definitions`.
//!
//! Validation is work-bounded: composition over shared `$ref`
//! targets is memoized per (schema, value) pair and a step budget
//! fails closed on schemas that would otherwise take exponential
//! time. Unused `$defs` entries constrain nothing and are only
//! checked when a `$ref` reaches them.
//!
//! Anything outside that subset fails closed instead of being silently
//! ignored: an unknown keyword, a keyword this validator does not
//! enforce (`pattern`, `format`, `patternProperties`,
//! `unevaluatedProperties`, external or dynamic references, content
//! keywords), a malformed keyword value, or a schema that is neither an
//! object nor a boolean is an explicit error. [`validate`] checks the
//! whole schema first, so an unsupported keyword is rejected even in a
//! branch the current value never reaches. Annotation keywords
//! (`title`, `description`, `default`, `examples`, `deprecated`,
//! `readOnly`, `writeOnly`, `$comment`, `$schema`) carry no constraint
//! and are accepted after a shape check.

use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap};

use serde_json::{Map, Number, Value};

/// Deepest schema nesting the shape check walks. Parsed JSON is already
/// depth-limited; this bounds programmatically built schemas too.
const MAX_SCHEMA_DEPTH: usize = 128;
/// Deepest validation recursion. Legitimate recursive schemas consume
/// one data level per hop and parsed data is depth-limited; a pure
/// `$ref` cycle that consumes nothing hits this bound and fails closed
/// instead of looping.
const MAX_VALIDATE_DEPTH: usize = 192;
/// Total `validate_at` steps one validation may take. Composition
/// (`oneOf`/`anyOf`) over shared `$ref` targets is memoized, so a
/// chained `d_i = oneOf[$ref d_{i-1}, $ref d_{i-1}]` schema costs
/// linear steps; a schema that still needs more than this budget
/// (e.g. a huge flat `anyOf`) fails closed with a budget error
/// instead of hanging the caller.
const MAX_VALIDATE_STEPS: usize = 100_000;
/// Total schema nodes the shape check walks. Inline schema trees are
/// linear in their serialized size; this bounds programmatically
/// built schemas the same way.
const MAX_SCHEMA_NODES: usize = 500_000;

const TYPES: [&str; 7] = [
    "object", "array", "string", "boolean", "null", "number", "integer",
];

/// `$schema` values whose keyword semantics match the enforced subset.
/// Any other dialect is rejected rather than guessed.
const SUPPORTED_DIALECTS: [&str; 5] = [
    "https://json-schema.org/draft/2020-12/schema",
    "https://json-schema.org/draft/2019-09/schema",
    "http://json-schema.org/draft-07/schema",
    "http://json-schema.org/draft-06/schema",
    "http://json-schema.org/draft-04/schema",
];

/// Validates `value` against `schema`, returning a path-qualified reason.
///
/// The schema itself is checked first: an unsupported or malformed
/// schema is an error, never a silent pass.
///
/// # Errors
/// Human-readable first violation, e.g. `$.text: expected string`, or
/// the schema defect, e.g. `$.text: unsupported schema keyword
/// 'pattern' (fail-closed)`.
pub fn validate(schema: &Value, value: &Value) -> Result<(), String> {
    check_schema(schema)?;
    let mut ctx = ValidateCtx::new();
    validate_at(schema, schema, value, "$", 0, &mut ctx).map_err(VErr::into_message)
}

/// Per-validation state: step budget, the active (schema, value)
/// stack for cycle detection, and memoized results for completed
/// (schema, value) pairs. Memoization is what keeps composition
/// over shared `$ref` targets polynomial: each distinct pair is
/// evaluated once, however many branches reach it.
struct ValidateCtx {
    steps_remaining: usize,
    active: Vec<(usize, usize)>,
    memo: HashMap<(usize, usize, Option<String>), Result<(), String>>,
}

impl ValidateCtx {
    fn new() -> Self {
        Self {
            steps_remaining: MAX_VALIDATE_STEPS,
            active: Vec::new(),
            memo: HashMap::new(),
        }
    }
}

/// Validation failure: a value violation (a composition branch simply
/// does not match) versus a schema defect such as a `$ref` cycle
/// (fail-closed everywhere, including inside composition branches).
enum VErr {
    Violation(String),
    Schema(String),
}

impl VErr {
    fn into_message(self) -> String {
        match self {
            Self::Violation(message) | Self::Schema(message) => message,
        }
    }
}

type VResult = Result<(), VErr>;

fn violation(message: String) -> VErr {
    VErr::Violation(message)
}

/// Checks that `schema` is well-formed and uses only keywords
/// [`validate`] enforces, without validating a value. Discovery and
/// registration paths use this to refuse an unsupported schema before
/// it can be invoked.
///
/// # Errors
/// Path-qualified schema defect.
pub(crate) fn check_schema(schema: &Value) -> Result<(), String> {
    let mut visited_refs = BTreeSet::new();
    // The root pointer is already being checked; a `$ref: "#"` back to
    // it must not restart the walk.
    visited_refs.insert(String::new());
    let mut nodes_remaining = MAX_SCHEMA_NODES;
    check_at(
        schema,
        schema,
        "$",
        0,
        &mut visited_refs,
        &mut nodes_remaining,
    )
}

fn unsupported(path: &str, keyword: &str) -> String {
    format!("{path}: unsupported schema keyword '{keyword}' (fail-closed)")
}

fn malformed(path: &str, keyword: &str, expected: &str) -> String {
    format!("{path}: invalid schema: '{keyword}' must be {expected}")
}

#[allow(clippy::too_many_lines)] // one dispatch over every keyword
fn check_at(
    schema: &Value,
    root: &Value,
    path: &str,
    depth: usize,
    visited_refs: &mut BTreeSet<String>,
    nodes_remaining: &mut usize,
) -> Result<(), String> {
    if *nodes_remaining == 0 {
        return Err(format!(
            "{path}: schema complexity budget of {MAX_SCHEMA_NODES} nodes exceeded (fail-closed)"
        ));
    }
    *nodes_remaining -= 1;
    if depth > MAX_SCHEMA_DEPTH {
        return Err(format!("{path}: schema nesting exceeds {MAX_SCHEMA_DEPTH}"));
    }
    let map = match schema {
        Value::Bool(_) => return Ok(()),
        Value::Object(map) => map,
        _ => {
            return Err(format!(
                "{path}: schema must be an object or boolean (fail-closed)"
            ));
        }
    };
    for (keyword, value) in map {
        match keyword.as_str() {
            // Annotations: no constraint, shape-checked only.
            "title" | "description" | "$comment" => {
                if !value.is_string() {
                    return Err(malformed(path, keyword, "a string"));
                }
            }
            "default" | "const" => {}
            "examples" => {
                if !value.is_array() {
                    return Err(malformed(path, keyword, "an array"));
                }
            }
            "deprecated" | "readOnly" | "writeOnly" | "uniqueItems" => {
                if !value.is_boolean() {
                    return Err(malformed(path, keyword, "a boolean"));
                }
            }
            "$schema" => {
                let dialect = value
                    .as_str()
                    .ok_or_else(|| malformed(path, keyword, "a string"))?;
                if !SUPPORTED_DIALECTS.contains(&dialect.trim_end_matches('#')) {
                    return Err(format!(
                        "{path}: unsupported schema dialect '{dialect}' (fail-closed)"
                    ));
                }
            }
            "$defs" | "definitions" => {
                // Only the container shape is checked here. A def is
                // shape-checked when a `$ref` actually reaches it
                // (see the `$ref` arm), so an unused def carrying an
                // unsupported keyword does not reject the whole
                // schema — it constrains nothing.
                if !value.is_object() {
                    return Err(malformed(path, keyword, "an object of schemas"));
                }
            }
            "$ref" => {
                let reference = value
                    .as_str()
                    .ok_or_else(|| malformed(path, keyword, "a string"))?;
                let target =
                    resolve_ref(root, reference).map_err(|reason| format!("{path}: {reason}"))?;
                // Follow each distinct target once: recursive schemas
                // terminate, and a target outside the walked tree
                // (e.g. into `enum` data) is still shape-checked.
                let pointer = reference.strip_prefix('#').unwrap_or(reference);
                if visited_refs.insert(pointer.to_owned()) {
                    check_at(
                        target,
                        root,
                        &format!("{path} ($ref {reference})"),
                        depth + 1,
                        visited_refs,
                        nodes_remaining,
                    )?;
                }
            }
            "type" => check_type_keyword(value, path)?,
            "enum" => match value.as_array() {
                Some(allowed) if !allowed.is_empty() => {}
                _ => return Err(malformed(path, keyword, "a non-empty array")),
            },
            "minimum" | "maximum" => {
                if !value.is_number() {
                    return Err(malformed(path, keyword, "a number"));
                }
            }
            "exclusiveMinimum" | "exclusiveMaximum" => {
                // Draft 2020-12 numeric form, plus the legacy boolean
                // modifier form older MCP schemas still emit.
                if !value.is_number() && !value.is_boolean() {
                    return Err(malformed(path, keyword, "a number or boolean"));
                }
            }
            "multipleOf" => {
                let divisor = value
                    .as_number()
                    .ok_or_else(|| malformed(path, keyword, "a positive number"))?;
                if cmp_number(divisor, &Number::from(0)) != Ordering::Greater {
                    return Err(malformed(path, keyword, "a positive number"));
                }
            }
            "minLength" | "maxLength" | "minItems" | "maxItems" | "minProperties"
            | "maxProperties" | "minContains" | "maxContains" => {
                if value.as_u64().is_none() {
                    return Err(malformed(path, keyword, "a non-negative integer"));
                }
            }
            "properties" | "dependentSchemas" => {
                let subschemas = value
                    .as_object()
                    .ok_or_else(|| malformed(path, keyword, "an object of schemas"))?;
                for (name, subschema) in subschemas {
                    check_at(
                        subschema,
                        root,
                        &format!("{path}.{keyword}.{name}"),
                        depth + 1,
                        visited_refs,
                        nodes_remaining,
                    )?;
                }
            }
            "required" => check_string_array(value, path, keyword)?,
            "dependentRequired" => {
                let deps = value
                    .as_object()
                    .ok_or_else(|| malformed(path, keyword, "an object of string arrays"))?;
                for (name, required) in deps {
                    check_string_array(required, &format!("{path}.{keyword}.{name}"), keyword)?;
                }
            }
            "dependencies" => {
                let deps = value.as_object().ok_or_else(|| {
                    malformed(path, keyword, "an object of string arrays or schemas")
                })?;
                for (name, dep) in deps {
                    if dep.is_array() {
                        check_string_array(dep, &format!("{path}.{keyword}.{name}"), keyword)?;
                    } else {
                        check_at(
                            dep,
                            root,
                            &format!("{path}.{keyword}.{name}"),
                            depth + 1,
                            visited_refs,
                            nodes_remaining,
                        )?;
                    }
                }
            }
            "additionalProperties"
            | "additionalItems"
            | "propertyNames"
            | "contains"
            | "not"
            | "if"
            | "then"
            | "else" => {
                check_at(
                    value,
                    root,
                    &format!("{path}.{keyword}"),
                    depth + 1,
                    visited_refs,
                    nodes_remaining,
                )?;
            }
            "items" => match value {
                Value::Array(tuple) => {
                    for (index, subschema) in tuple.iter().enumerate() {
                        check_at(
                            subschema,
                            root,
                            &format!("{path}.items[{index}]"),
                            depth + 1,
                            visited_refs,
                            nodes_remaining,
                        )?;
                    }
                }
                _ => check_at(
                    value,
                    root,
                    &format!("{path}.items"),
                    depth + 1,
                    visited_refs,
                    nodes_remaining,
                )?,
            },
            "prefixItems" => {
                let tuple = value
                    .as_array()
                    .ok_or_else(|| malformed(path, keyword, "an array of schemas"))?;
                for (index, subschema) in tuple.iter().enumerate() {
                    check_at(
                        subschema,
                        root,
                        &format!("{path}.prefixItems[{index}]"),
                        depth + 1,
                        visited_refs,
                        nodes_remaining,
                    )?;
                }
            }
            "allOf" | "anyOf" | "oneOf" => {
                let branches = value
                    .as_array()
                    .filter(|branches| !branches.is_empty())
                    .ok_or_else(|| malformed(path, keyword, "a non-empty array of schemas"))?;
                for (index, branch) in branches.iter().enumerate() {
                    check_at(
                        branch,
                        root,
                        &format!("{path}.{keyword}[{index}]"),
                        depth + 1,
                        visited_refs,
                        nodes_remaining,
                    )?;
                }
            }
            // Known JSON Schema keywords this validator does not
            // enforce. Rejecting them explicitly is the fail-closed
            // contract; silently ignoring them was the defect.
            "pattern"
            | "format"
            | "patternProperties"
            | "unevaluatedProperties"
            | "unevaluatedItems"
            | "contentEncoding"
            | "contentMediaType"
            | "contentSchema"
            | "$id"
            | "$anchor"
            | "$dynamicAnchor"
            | "$dynamicRef"
            | "$recursiveRef"
            | "$recursiveAnchor"
            | "$vocabulary" => {
                return Err(unsupported(path, keyword));
            }
            _ => return Err(unsupported(path, keyword)),
        }
    }
    // Cross-keyword shape: a modifier without the keyword it modifies
    // would otherwise be silently inert.
    if (map.contains_key("then") || map.contains_key("else")) && !map.contains_key("if") {
        return Err(format!(
            "{path}: invalid schema: 'then'/'else' require 'if' (fail-closed)"
        ));
    }
    if (map.contains_key("minContains") || map.contains_key("maxContains"))
        && !map.contains_key("contains")
    {
        return Err(format!(
            "{path}: invalid schema: 'minContains'/'maxContains' require 'contains' (fail-closed)"
        ));
    }
    if map.contains_key("additionalItems") && !matches!(map.get("items"), Some(Value::Array(_))) {
        return Err(format!(
            "{path}: invalid schema: 'additionalItems' requires tuple 'items' (fail-closed)"
        ));
    }
    for (exclusive, bound) in [
        ("exclusiveMinimum", "minimum"),
        ("exclusiveMaximum", "maximum"),
    ] {
        if matches!(map.get(exclusive), Some(Value::Bool(_))) && !map.contains_key(bound) {
            return Err(format!(
                "{path}: invalid schema: boolean '{exclusive}' requires '{bound}' (fail-closed)"
            ));
        }
    }
    Ok(())
}

fn check_type_keyword(value: &Value, path: &str) -> Result<(), String> {
    let names: Vec<&str> = match value {
        Value::String(name) => vec![name.as_str()],
        Value::Array(names) if !names.is_empty() => names
            .iter()
            .map(|name| {
                name.as_str()
                    .ok_or_else(|| malformed(path, "type", "a string or array of strings"))
            })
            .collect::<Result<_, _>>()?,
        _ => {
            return Err(malformed(
                path,
                "type",
                "a string or non-empty array of strings",
            ));
        }
    };
    let mut seen = BTreeSet::new();
    for name in names {
        if !TYPES.contains(&name) {
            return Err(format!(
                "{path}: invalid schema: unknown type '{name}' (fail-closed)"
            ));
        }
        if !seen.insert(name) {
            return Err(format!(
                "{path}: invalid schema: duplicate type '{name}' (fail-closed)"
            ));
        }
    }
    Ok(())
}

fn check_string_array(value: &Value, path: &str, keyword: &str) -> Result<(), String> {
    let items = value
        .as_array()
        .ok_or_else(|| malformed(path, keyword, "an array of unique strings"))?;
    let mut seen = BTreeSet::new();
    for item in items {
        let name = item
            .as_str()
            .ok_or_else(|| malformed(path, keyword, "an array of unique strings"))?;
        if !seen.insert(name) {
            return Err(malformed(path, keyword, "an array of unique strings"));
        }
    }
    Ok(())
}

/// Resolves a local `$ref` (`#` or `#/...` JSON Pointer) against the
/// root schema. External references are unsupported, fail-closed.
fn resolve_ref<'a>(root: &'a Value, reference: &str) -> Result<&'a Value, String> {
    if reference == "#" {
        return Ok(root);
    }
    let Some(pointer) = reference.strip_prefix("#/") else {
        return Err(format!(
            "unsupported $ref '{reference}': only local references are enforced (fail-closed)"
        ));
    };
    let mut current = root;
    for raw_segment in pointer.split('/') {
        let segment = percent_decode(raw_segment)
            .ok_or_else(|| format!("invalid $ref '{reference}' (fail-closed)"))?
            .replace("~1", "/")
            .replace("~0", "~");
        current = match current {
            Value::Object(map) => map.get(&segment),
            Value::Array(items) => segment.parse::<usize>().ok().and_then(|i| items.get(i)),
            _ => None,
        }
        .ok_or_else(|| format!("unresolvable $ref '{reference}' (fail-closed)"))?;
    }
    Ok(current)
}

fn percent_decode(segment: &str) -> Option<String> {
    if !segment.contains('%') {
        return Some(segment.to_owned());
    }
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = segment.get(index + 1..index + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn validate_at(
    schema: &Value,
    root: &Value,
    value: &Value,
    path: &str,
    depth: usize,
    ctx: &mut ValidateCtx,
) -> VResult {
    if depth > MAX_VALIDATE_DEPTH {
        return Err(VErr::Schema(format!(
            "{path}: schema recursion exceeds {MAX_VALIDATE_DEPTH} (fail-closed)"
        )));
    }
    // Re-entering the same schema node against the same value node
    // without consuming data is a reference cycle (a -> b -> a, or a
    // composition that refers back to itself): fail closed instead of
    // recursing until the stack gives out. Legitimate recursive
    // schemas always descend into a child value, so they never repeat
    // a pair on the active stack.
    let pair = (
        std::ptr::from_ref(schema) as usize,
        std::ptr::from_ref(value) as usize,
    );
    if ctx.active.contains(&pair) {
        return Err(VErr::Schema(format!(
            "{path}: schema reference cycle (fail-closed)"
        )));
    }
    // Memoized pair: composition over shared `$ref` targets reaches
    // the same (schema, value) pair exponentially often; evaluate it
    // once. Scalar values carry a fingerprint in the key because
    // `propertyNames` validates synthetic strings whose allocation
    // can be reused after drop; composite values always belong to
    // the input tree, which outlives the validation, so pointer
    // identity is exact for them. Only completed Ok/violation
    // results are memoized — a schema defect (cycle, budget)
    // propagates and is never cached as a branch outcome.
    let memo_key = (
        pair.0,
        pair.1,
        match value {
            Value::Array(_) | Value::Object(_) => None,
            scalar => Some(canonical_key(scalar)),
        },
    );
    if let Some(cached) = ctx.memo.get(&memo_key) {
        return cached.clone().map_err(violation);
    }
    if ctx.steps_remaining == 0 {
        return Err(VErr::Schema(format!(
            "{path}: schema validation budget of {MAX_VALIDATE_STEPS} steps exceeded (fail-closed)"
        )));
    }
    ctx.steps_remaining -= 1;
    ctx.active.push(pair);
    let result = validate_inner(schema, root, value, path, depth, ctx);
    ctx.active.pop();
    match &result {
        Ok(()) => {
            ctx.memo.insert(memo_key, Ok(()));
        }
        Err(VErr::Violation(message)) => {
            ctx.memo.insert(memo_key, Err(message.clone()));
        }
        Err(VErr::Schema(_)) => {}
    }
    result
}

/// True when `map` carries no constraint besides `$ref` (annotations
/// and `$defs` do not constrain), so the reference can be followed in
/// this frame instead of recursing.
fn is_ref_only(map: &Map<String, Value>) -> bool {
    map.contains_key("$ref")
        && map.keys().all(|keyword| {
            matches!(
                keyword.as_str(),
                "$ref"
                    | "$defs"
                    | "definitions"
                    | "$schema"
                    | "$comment"
                    | "title"
                    | "description"
                    | "default"
                    | "examples"
                    | "deprecated"
                    | "readOnly"
                    | "writeOnly"
            )
        })
}

/// Evaluates one composition branch: a violation means "does not
/// match"; a schema defect propagates fail-closed.
fn branch_matches(
    schema: &Value,
    root: &Value,
    value: &Value,
    path: &str,
    depth: usize,
    ctx: &mut ValidateCtx,
) -> Result<bool, VErr> {
    match validate_at(schema, root, value, path, depth, ctx) {
        Ok(()) => Ok(true),
        Err(VErr::Violation(_)) => Ok(false),
        Err(defect @ VErr::Schema(_)) => Err(defect),
    }
}

#[allow(clippy::too_many_lines)] // one dispatch over every enforced keyword
fn validate_inner(
    schema: &Value,
    root: &Value,
    value: &Value,
    path: &str,
    depth: usize,
    ctx: &mut ValidateCtx,
) -> VResult {
    // Follow ref-only schemas iteratively, detecting a pure cycle
    // (a -> b -> a) by node identity within this frame.
    let mut current = schema;
    let mut followed: Vec<usize> = Vec::new();
    let map = loop {
        let map = match current {
            Value::Bool(true) => return Ok(()),
            Value::Bool(false) => {
                return Err(violation(format!(
                    "{path}: value not allowed by false schema"
                )));
            }
            Value::Object(map) => map,
            _ => {
                return Err(VErr::Schema(format!(
                    "{path}: schema must be an object or boolean (fail-closed)"
                )));
            }
        };
        if is_ref_only(map) {
            let reference = map.get("$ref").and_then(Value::as_str).unwrap_or_default();
            let target = resolve_ref(root, reference)
                .map_err(|reason| VErr::Schema(format!("{path}: {reason}")))?;
            let target_id = std::ptr::from_ref(target) as usize;
            if followed.contains(&target_id) {
                return Err(VErr::Schema(format!(
                    "{path}: schema reference cycle (fail-closed)"
                )));
            }
            followed.push(target_id);
            current = target;
            continue;
        }
        break map;
    };

    if let Some(reference) = map.get("$ref").and_then(Value::as_str) {
        // $ref with sibling constraints: both apply (Draft 2020-12).
        let target = resolve_ref(root, reference)
            .map_err(|reason| VErr::Schema(format!("{path}: {reason}")))?;
        validate_at(target, root, value, path, depth + 1, ctx)?;
    }
    if let Some(constant) = map.get("const")
        && !json_equal(constant, value)
    {
        return Err(violation(format!("{path}: value does not equal const")));
    }
    if let Some(allowed) = map.get("enum").and_then(Value::as_array)
        && !allowed.iter().any(|candidate| json_equal(candidate, value))
    {
        return Err(violation(format!("{path}: value not in enum")));
    }
    if let Some(kind) = map.get("type") {
        let kinds: Vec<&str> = match kind {
            Value::String(name) => vec![name.as_str()],
            Value::Array(names) => names.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        if !kinds.iter().any(|name| type_matches(name, value)) {
            return Err(violation(format!(
                "{path}: expected {}",
                kinds.join(" or ")
            )));
        }
    }

    if let Some(number) = value.as_number() {
        validate_number(map, number, path)?;
    }
    if let Some(text) = value.as_str() {
        let length = u64::try_from(text.chars().count()).unwrap_or(u64::MAX);
        if let Some(min) = map.get("minLength").and_then(Value::as_u64)
            && length < min
        {
            return Err(violation(format!("{path}: shorter than minLength {min}")));
        }
        if let Some(max) = map.get("maxLength").and_then(Value::as_u64)
            && length > max
        {
            return Err(violation(format!("{path}: longer than maxLength {max}")));
        }
    }
    if let Some(items) = value.as_array() {
        validate_array(map, root, items, path, depth, ctx)?;
    }
    if let Some(object) = value.as_object() {
        validate_object(map, root, value, object, path, depth, ctx)?;
    }

    // Composition applies regardless of instance type.
    if let Some(branches) = map.get("allOf").and_then(Value::as_array) {
        for branch in branches {
            validate_at(branch, root, value, path, depth + 1, ctx)?;
        }
    }
    if let Some(branches) = map.get("anyOf").and_then(Value::as_array) {
        let mut matched = false;
        for branch in branches {
            if branch_matches(branch, root, value, path, depth + 1, ctx)? {
                matched = true;
                break;
            }
        }
        if !matched {
            return Err(violation(format!(
                "{path}: does not match any anyOf schema"
            )));
        }
    }
    if let Some(branches) = map.get("oneOf").and_then(Value::as_array) {
        let mut matches = 0_usize;
        for branch in branches {
            if branch_matches(branch, root, value, path, depth + 1, ctx)? {
                matches += 1;
            }
        }
        if matches != 1 {
            return Err(violation(format!(
                "{path}: matches {matches} oneOf schemas, expected exactly one"
            )));
        }
    }
    if let Some(branch) = map.get("not")
        && branch_matches(branch, root, value, path, depth + 1, ctx)?
    {
        return Err(violation(format!("{path}: matches forbidden 'not' schema")));
    }
    if let Some(condition) = map.get("if") {
        if branch_matches(condition, root, value, path, depth + 1, ctx)? {
            if let Some(then) = map.get("then") {
                validate_at(then, root, value, path, depth + 1, ctx)?;
            }
        } else if let Some(otherwise) = map.get("else") {
            validate_at(otherwise, root, value, path, depth + 1, ctx)?;
        }
    }
    Ok(())
}

fn type_matches(kind: &str, value: &Value) -> bool {
    match kind {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        "number" => value.is_number(),
        // JSON Schema: a number with zero fractional part is an integer,
        // so 1.0 matches even though serde_json stores it as f64.
        "integer" => value.as_number().is_some_and(|number| {
            number_as_i128(number).is_some()
                || number
                    .as_f64()
                    .is_some_and(|float| float.is_finite() && float.fract() == 0.0)
        }),
        _ => false,
    }
}

fn validate_number(map: &Map<String, Value>, number: &Number, path: &str) -> VResult {
    // Every declared bound applies: a numeric `exclusiveMinimum`
    // does not replace `minimum` (Draft 2020-12 treats them as
    // independent keywords), and the legacy boolean form makes its
    // inclusive bound strict. `{minimum: 10, exclusiveMinimum: 5}`
    // therefore rejects 7.
    for (bound_key, exclusive_key, is_minimum) in [
        ("minimum", "exclusiveMinimum", true),
        ("maximum", "exclusiveMaximum", false),
    ] {
        let exclusive = map.get(exclusive_key);
        let boolean_strict = matches!(exclusive, Some(Value::Bool(true)));
        let mut checks: Vec<(&Number, bool)> = Vec::new();
        if let Some(bound) = map.get(bound_key).and_then(Value::as_number) {
            checks.push((bound, boolean_strict));
        }
        if let Some(Value::Number(bound)) = exclusive {
            checks.push((bound, true));
        }
        for (bound, strict) in checks {
            let ordering = cmp_number(number, bound);
            let violated = if is_minimum {
                ordering == Ordering::Less || (strict && ordering == Ordering::Equal)
            } else {
                ordering == Ordering::Greater || (strict && ordering == Ordering::Equal)
            };
            if violated {
                let relation = match (is_minimum, strict) {
                    (true, true) => "not above exclusiveMinimum",
                    (true, false) => "below minimum",
                    (false, true) => "not below exclusiveMaximum",
                    (false, false) => "above maximum",
                };
                return Err(violation(format!("{path}: {relation} {bound}")));
            }
        }
    }
    if let Some(divisor) = map.get("multipleOf").and_then(Value::as_number)
        && !is_multiple_of(number, divisor)
    {
        return Err(violation(format!("{path}: not a multiple of {divisor}")));
    }
    Ok(())
}

fn validate_array(
    map: &Map<String, Value>,
    root: &Value,
    items: &[Value],
    path: &str,
    depth: usize,
    ctx: &mut ValidateCtx,
) -> VResult {
    let length = u64::try_from(items.len()).unwrap_or(u64::MAX);
    if let Some(min) = map.get("minItems").and_then(Value::as_u64)
        && length < min
    {
        return Err(violation(format!("{path}: fewer than minItems {min}")));
    }
    if let Some(max) = map.get("maxItems").and_then(Value::as_u64)
        && length > max
    {
        return Err(violation(format!("{path}: more than maxItems {max}")));
    }
    if map.get("uniqueItems") == Some(&Value::Bool(true)) {
        let mut seen = BTreeSet::new();
        for item in items {
            if !seen.insert(canonical_key(item)) {
                return Err(violation(format!("{path}: items are not unique")));
            }
        }
    }
    let prefix = map.get("prefixItems").and_then(Value::as_array);
    if let Some(prefix) = prefix {
        for (index, subschema) in prefix.iter().enumerate() {
            if let Some(item) = items.get(index) {
                validate_at(
                    subschema,
                    root,
                    item,
                    &format!("{path}[{index}]"),
                    depth + 1,
                    ctx,
                )?;
            }
        }
    }
    match map.get("items") {
        Some(Value::Array(tuple)) => {
            // Legacy tuple form: positional schemas, then
            // `additionalItems` governs the rest.
            for (index, subschema) in tuple.iter().enumerate() {
                if let Some(item) = items.get(index) {
                    validate_at(
                        subschema,
                        root,
                        item,
                        &format!("{path}[{index}]"),
                        depth + 1,
                        ctx,
                    )?;
                }
            }
            if let Some(additional) = map.get("additionalItems") {
                for (index, item) in items.iter().enumerate().skip(tuple.len()) {
                    validate_at(
                        additional,
                        root,
                        item,
                        &format!("{path}[{index}]"),
                        depth + 1,
                        ctx,
                    )?;
                }
            }
        }
        Some(item_schema) => {
            // Draft 2020-12: `items` governs everything after
            // `prefixItems`.
            let start = prefix.map_or(0, Vec::len);
            for (index, item) in items.iter().enumerate().skip(start) {
                validate_at(
                    item_schema,
                    root,
                    item,
                    &format!("{path}[{index}]"),
                    depth + 1,
                    ctx,
                )?;
            }
        }
        None => {}
    }
    if let Some(contains) = map.get("contains") {
        let mut matches = 0_usize;
        for item in items {
            if branch_matches(contains, root, item, path, depth + 1, ctx)? {
                matches += 1;
            }
        }
        let matches = u64::try_from(matches).unwrap_or(u64::MAX);
        let min = map.get("minContains").and_then(Value::as_u64).unwrap_or(1);
        if matches < min {
            return Err(violation(format!(
                "{path}: fewer than {min} items match 'contains'"
            )));
        }
        if let Some(max) = map.get("maxContains").and_then(Value::as_u64)
            && matches > max
        {
            return Err(violation(format!(
                "{path}: more than {max} items match 'contains'"
            )));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_lines)] // one dispatch over every object keyword
fn validate_object(
    map: &Map<String, Value>,
    root: &Value,
    value: &Value,
    object: &Map<String, Value>,
    path: &str,
    depth: usize,
    ctx: &mut ValidateCtx,
) -> VResult {
    let length = u64::try_from(object.len()).unwrap_or(u64::MAX);
    if let Some(min) = map.get("minProperties").and_then(Value::as_u64)
        && length < min
    {
        return Err(violation(format!("{path}: fewer than minProperties {min}")));
    }
    if let Some(max) = map.get("maxProperties").and_then(Value::as_u64)
        && length > max
    {
        return Err(violation(format!("{path}: more than maxProperties {max}")));
    }
    if let Some(required) = map.get("required").and_then(Value::as_array) {
        for key in required.iter().filter_map(Value::as_str) {
            if !object.contains_key(key) {
                return Err(violation(format!(
                    "{path}.{key}: required property missing"
                )));
            }
        }
    }
    let properties = map.get("properties").and_then(Value::as_object);
    if let Some(properties) = properties {
        for (key, subschema) in properties {
            if let Some(child) = object.get(key) {
                validate_at(
                    subschema,
                    root,
                    child,
                    &format!("{path}.{key}"),
                    depth + 1,
                    ctx,
                )?;
            }
        }
    }
    // `additionalProperties` applies whether or not `properties` is
    // present: `false` without `properties` allows no keys at all.
    if let Some(additional) = map.get("additionalProperties") {
        for (key, child) in object {
            if properties.is_some_and(|properties| properties.contains_key(key)) {
                continue;
            }
            match additional {
                Value::Bool(true) => {}
                Value::Bool(false) => {
                    return Err(violation(format!(
                        "{path}.{key}: additional property not allowed"
                    )));
                }
                subschema => {
                    validate_at(
                        subschema,
                        root,
                        child,
                        &format!("{path}.{key}"),
                        depth + 1,
                        ctx,
                    )?;
                }
            }
        }
    }
    if let Some(names) = map.get("propertyNames") {
        for key in object.keys() {
            validate_at(
                names,
                root,
                &Value::String(key.clone()),
                &format!("{path}.{key}"),
                depth + 1,
                ctx,
            )
            .map_err(|error| match error {
                VErr::Violation(reason) => {
                    violation(format!("{path}: property name rejected: {reason}"))
                }
                defect @ VErr::Schema(_) => defect,
            })?;
        }
    }
    if let Some(deps) = map.get("dependentRequired").and_then(Value::as_object) {
        for (key, required) in deps {
            if object.contains_key(key)
                && let Some(required) = required.as_array()
            {
                for needed in required.iter().filter_map(Value::as_str) {
                    if !object.contains_key(needed) {
                        return Err(violation(format!(
                            "{path}.{needed}: required by dependentRequired on '{key}'"
                        )));
                    }
                }
            }
        }
    }
    if let Some(deps) = map.get("dependentSchemas").and_then(Value::as_object) {
        for (key, subschema) in deps {
            if object.contains_key(key) {
                validate_at(subschema, root, value, path, depth + 1, ctx)?;
            }
        }
    }
    if let Some(deps) = map.get("dependencies").and_then(Value::as_object) {
        for (key, dep) in deps {
            if !object.contains_key(key) {
                continue;
            }
            match dep {
                Value::Array(required) => {
                    for needed in required.iter().filter_map(Value::as_str) {
                        if !object.contains_key(needed) {
                            return Err(violation(format!(
                                "{path}.{needed}: required by dependencies on '{key}'"
                            )));
                        }
                    }
                }
                subschema => {
                    validate_at(subschema, root, value, path, depth + 1, ctx)?;
                }
            }
        }
    }
    Ok(())
}

/// JSON equality with numeric cross-representation equality: `1` and
/// `1.0` are the same JSON Schema value.
fn json_equal(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Number(a), Value::Number(b)) => cmp_number(a, b) == Ordering::Equal,
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| json_equal(x, y))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(key, x)| b.get(key).is_some_and(|y| json_equal(x, y)))
        }
        _ => left == right,
    }
}

/// Canonical string key honouring [`json_equal`], for `uniqueItems`.
fn canonical_key(value: &Value) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(flag) => format!("bool:{flag}"),
        Value::Number(number) => format!("number:{}", canonical_number(number)),
        Value::String(text) => format!("string:{text:?}"),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(canonical_key).collect();
            format!("array:[{}]", parts.join(","))
        }
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            let parts: Vec<String> = entries
                .iter()
                .map(|(key, child)| format!("{key:?}:{}", canonical_key(child)))
                .collect();
            format!("object:{{{}}}", parts.join(","))
        }
    }
}

#[allow(clippy::cast_possible_truncation)] // integral float within i128 range, checked above
fn canonical_number(number: &Number) -> String {
    if let Some(integer) = number_as_i128(number) {
        return integer.to_string();
    }
    match number.as_f64() {
        // Integral floats key as integers so 1 and 1.0 collide; -0.0
        // normalizes to 0 through the same path.
        Some(float) if float.is_finite() && float.fract() == 0.0 && float.abs() < 1.7e38 => {
            (float as i128).to_string()
        }
        Some(float) => format!("{float:e}"),
        None => number.to_string(),
    }
}

fn number_as_i128(number: &Number) -> Option<i128> {
    number
        .as_i64()
        .map(i128::from)
        .or_else(|| number.as_u64().map(i128::from))
}

/// Exact numeric ordering across integer/float representations, so a
/// bound at 2^53 cannot be slipped by 2^53 + 1 through f64 rounding.
fn cmp_number(left: &Number, right: &Number) -> Ordering {
    match (number_as_i128(left), number_as_i128(right)) {
        (Some(a), Some(b)) => a.cmp(&b),
        (Some(a), None) => right
            .as_f64()
            .map_or(Ordering::Greater, |b| cmp_int_float(a, b)),
        (None, Some(b)) => left
            .as_f64()
            .map_or(Ordering::Less, |a| cmp_int_float(b, a).reverse()),
        (None, None) => match (left.as_f64(), right.as_f64()) {
            (Some(a), Some(b)) => a.partial_cmp(&b).unwrap_or(Ordering::Equal),
            _ => Ordering::Equal,
        },
    }
}

#[allow(clippy::cast_possible_truncation)] // bounds-checked above; fract/floor handled explicitly
fn cmp_int_float(integer: i128, float: f64) -> Ordering {
    // 2^127, one past the largest i128 magnitude representable exactly.
    const LIMIT: f64 = 170_141_183_460_469_231_731_687_303_715_884_105_728.0;
    if float >= LIMIT {
        return Ordering::Less;
    }
    if float < -LIMIT {
        return Ordering::Greater;
    }
    if float.fract() == 0.0 {
        integer.cmp(&(float as i128))
    } else if integer <= float.floor() as i128 {
        Ordering::Less
    } else {
        Ordering::Greater
    }
}

fn is_multiple_of(value: &Number, divisor: &Number) -> bool {
    if let (Some(value), Some(divisor)) = (number_as_i128(value), number_as_i128(divisor)) {
        return divisor != 0 && value % divisor == 0;
    }
    // Exact decimal arithmetic for the common case (0.01-style
    // divisors), where binary floats would misjudge the quotient.
    if let (Some((value_mantissa, value_exp)), Some((divisor_mantissa, divisor_exp))) =
        (parse_decimal(value), parse_decimal(divisor))
        && divisor_mantissa != 0
    {
        let shift = value_exp - divisor_exp;
        let checked = if shift >= 0 {
            u32::try_from(shift)
                .ok()
                .and_then(|shift| 10i128.checked_pow(shift))
                .and_then(|factor| value_mantissa.checked_mul(factor))
                .map(|scaled| scaled % divisor_mantissa == 0)
        } else {
            u32::try_from(-shift)
                .ok()
                .and_then(|shift| 10i128.checked_pow(shift))
                .and_then(|factor| divisor_mantissa.checked_mul(factor))
                .map(|scaled| value_mantissa % scaled == 0)
        };
        if let Some(result) = checked {
            return result;
        }
    }
    match (value.as_f64(), divisor.as_f64()) {
        (Some(value), Some(divisor)) if divisor != 0.0 => {
            let quotient = value / divisor;
            (quotient - quotient.round()).abs() <= 1e-9 * quotient.abs().max(1.0)
        }
        _ => false,
    }
}

/// Parses a JSON number into `(mantissa, exponent)` with
/// value = mantissa * 10^exponent, when it fits an i128 mantissa.
fn parse_decimal(number: &Number) -> Option<(i128, i32)> {
    let text = number.to_string();
    let (mantissa_text, exponent) = match text.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, exponent.parse::<i32>().ok()?),
        None => (text.as_str(), 0),
    };
    let (sign, digits) = match mantissa_text.strip_prefix('-') {
        Some(rest) => (-1i128, rest),
        None => (
            1i128,
            mantissa_text.strip_prefix('+').unwrap_or(mantissa_text),
        ),
    };
    let (whole, fraction) = match digits.split_once('.') {
        Some((whole, fraction)) => (whole, fraction),
        None => (digits, ""),
    };
    if whole.is_empty() && fraction.is_empty() {
        return None;
    }
    let mut mantissa: i128 = 0;
    for digit in whole.bytes().chain(fraction.bytes()) {
        if !digit.is_ascii_digit() {
            return None;
        }
        mantissa = mantissa
            .checked_mul(10)?
            .checked_add(i128::from(digit - b'0'))?;
    }
    let exponent = exponent.checked_sub(i32::try_from(fraction.len()).ok()?)?;
    Some((sign * mantissa, exponent))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::validate;

    #[test]
    fn schema_additional_properties_false_without_properties_rejects_extra() {
        let schema = json!({"type": "object", "additionalProperties": false});
        assert!(validate(&schema, &json!({})).is_ok());
        assert!(validate(&schema, &json!({"extra": 1})).is_err());
    }

    #[test]
    fn schema_additional_properties_false_with_properties_rejects_extra() {
        let schema = json!({
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"],
            "additionalProperties": false
        });
        assert!(validate(&schema, &json!({"text": "hi"})).is_ok());
        assert!(validate(&schema, &json!({"text": "hi", "extra": 1})).is_err());
        assert!(validate(&schema, &json!({})).is_err());
    }

    #[test]
    fn schema_additional_properties_schema_is_enforced() {
        let schema = json!({
            "type": "object",
            "properties": {"name": {"type": "string"}},
            "additionalProperties": {"type": "integer"}
        });
        assert!(validate(&schema, &json!({"name": "a", "count": 2})).is_ok());
        assert!(validate(&schema, &json!({"name": "a", "count": "two"})).is_err());
    }

    #[test]
    fn schema_pattern_keyword_rejected_fail_closed() {
        // Even a value that would match the pattern is refused: the
        // constraint is never silently dropped.
        let schema = json!({"type": "string", "pattern": "^[a-z]+$"});
        let error = validate(&schema, &json!("abc")).expect_err("pattern must fail closed");
        assert!(error.contains("pattern"), "{error}");
    }

    #[test]
    fn schema_format_keyword_rejected_fail_closed() {
        let schema = json!({"type": "string", "format": "date-time"});
        let error =
            validate(&schema, &json!("2026-12-28T00:00:00Z")).expect_err("format must fail closed");
        assert!(error.contains("format"), "{error}");
    }

    #[test]
    fn schema_unknown_keyword_rejected_even_in_untaken_branch() {
        // The unsupported keyword sits under an absent optional
        // property; checking only the taken path would miss it.
        let schema = json!({
            "type": "object",
            "properties": {"maybe": {"type": "string", "pattern": "^x$"}},
            "additionalProperties": false
        });
        assert!(validate(&schema, &json!({})).is_err());
        let vendor = json!({"type": "string", "x-vendor-rule": true});
        assert!(validate(&vendor, &json!("hi")).is_err());
    }

    #[test]
    fn schema_composition_keywords_are_enforced() {
        let any_of = json!({"anyOf": [{"type": "string"}, {"type": "integer", "minimum": 10}]});
        assert!(validate(&any_of, &json!("hi")).is_ok());
        assert!(validate(&any_of, &json!(10)).is_ok());
        assert!(validate(&any_of, &json!(3)).is_err());
        assert!(validate(&any_of, &json!(true)).is_err());

        let one_of = json!({"oneOf": [{"type": "number"}, {"type": "integer"}]});
        assert!(validate(&one_of, &json!(1.5)).is_ok());
        assert!(
            validate(&one_of, &json!(1)).is_err(),
            "matches both branches"
        );
        assert!(validate(&one_of, &json!("x")).is_err());

        let all_of = json!({"allOf": [{"type": "string"}, {"minLength": 3}]});
        assert!(validate(&all_of, &json!("abc")).is_ok());
        assert!(validate(&all_of, &json!("ab")).is_err());

        let not = json!({"not": {"type": "string"}});
        assert!(validate(&not, &json!(1)).is_ok());
        assert!(validate(&not, &json!("x")).is_err());

        let conditional = json!({
            "type": "object",
            "if": {"properties": {"kind": {"const": "a"}}, "required": ["kind"]},
            "then": {"required": ["a_field"]},
            "else": {"required": ["b_field"]}
        });
        assert!(validate(&conditional, &json!({"kind": "a", "a_field": 1})).is_ok());
        assert!(validate(&conditional, &json!({"kind": "a"})).is_err());
        assert!(validate(&conditional, &json!({"kind": "b", "b_field": 1})).is_ok());
        assert!(validate(&conditional, &json!({"kind": "b"})).is_err());
    }

    #[test]
    fn schema_local_ref_and_defs_are_enforced() {
        let schema = json!({
            "type": "object",
            "properties": {"child": {"$ref": "#/$defs/node"}},
            "additionalProperties": false,
            "$defs": {
                "node": {
                    "type": "object",
                    "properties": {
                        "value": {"type": "integer"},
                        "child": {"$ref": "#/$defs/node"}
                    },
                    "required": ["value"],
                    "additionalProperties": false
                }
            }
        });
        assert!(
            validate(
                &schema,
                &json!({"child": {"value": 1, "child": {"value": 2}}})
            )
            .is_ok()
        );
        assert!(
            validate(
                &schema,
                &json!({"child": {"value": 1, "child": {"value": "x"}}})
            )
            .is_err()
        );
        assert!(validate(&schema, &json!({"child": {"value": 1, "extra": true}})).is_err());
    }

    #[test]
    fn schema_external_and_unresolvable_refs_rejected_fail_closed() {
        let external = json!({"$ref": "https://example.com/schema.json"});
        assert!(validate(&external, &json!({})).is_err());
        let missing = json!({"$ref": "#/$defs/absent"});
        assert!(validate(&missing, &json!({})).is_err());
        let into_data = json!({"enum": [{"pattern": "x"}], "$ref": "#/enum/0"});
        assert!(validate(&into_data, &json!({"pattern": "x"})).is_err());
    }

    #[test]
    fn schema_ref_cycle_rejected_not_hanging() {
        let schema = json!({
            "$ref": "#/$defs/a",
            "$defs": {
                "a": {"$ref": "#/$defs/b"},
                "b": {"$ref": "#/$defs/a"}
            }
        });
        assert!(validate(&schema, &json!(1)).is_err());
    }

    #[test]
    fn schema_composition_ref_cycle_rejected_fail_closed() {
        // The cycle hides inside anyOf/not: a schema defect must
        // propagate, not be read as "branch does not match".
        let schema = json!({
            "anyOf": [{"$ref": "#"}, {"type": "string"}]
        });
        assert!(validate(&schema, &json!("hi")).is_err());
        let negated = json!({"not": {"$ref": "#"}});
        assert!(validate(&negated, &json!(1)).is_err());
    }

    #[test]
    fn schema_deep_recursive_data_rejected_not_crashing() {
        let schema = json!({
            "$ref": "#/$defs/node",
            "$defs": {"node": {
                "type": "object",
                "properties": {"child": {"$ref": "#/$defs/node"}},
                "additionalProperties": false
            }}
        });
        let mut value = json!({});
        for _ in 0..600 {
            value = json!({"child": value});
        }
        assert!(validate(&schema, &value).is_err());
        let mut shallow = json!({});
        for _ in 0..50 {
            shallow = json!({"child": shallow});
        }
        assert!(validate(&schema, &shallow).is_ok());
    }

    #[test]
    fn schema_type_array_is_enforced() {
        let schema = json!({"type": ["string", "null"]});
        assert!(validate(&schema, &json!("hi")).is_ok());
        assert!(validate(&schema, &json!(null)).is_ok());
        assert!(validate(&schema, &json!(1)).is_err());
        // 1.0 is an integer under JSON Schema.
        assert!(validate(&json!({"type": "integer"}), &json!(1.0)).is_ok());
        assert!(validate(&json!({"type": "integer"}), &json!(1.5)).is_err());
    }

    #[test]
    fn schema_non_object_schema_is_validated() {
        assert!(validate(&json!(true), &json!({"anything": 1})).is_ok());
        assert!(validate(&json!(false), &json!(null)).is_err());
        for bad in [json!("object"), json!(42), json!(null), json!(["type"])] {
            assert!(
                validate(&bad, &json!({})).is_err(),
                "schema {bad} must fail closed"
            );
        }
        // Boolean subschemas too.
        let nested = json!({"type": "object", "properties": {"x": false}});
        assert!(validate(&nested, &json!({})).is_ok());
        assert!(validate(&nested, &json!({"x": 1})).is_err());
    }

    #[test]
    fn schema_malformed_keyword_values_rejected_fail_closed() {
        for schema in [
            json!({"type": "str"}),
            json!({"type": 42}),
            json!({"type": []}),
            json!({"type": ["string", "string"]}),
            json!({"required": "text"}),
            json!({"required": [1]}),
            json!({"properties": []}),
            json!({"properties": {"x": "string"}}),
            json!({"minLength": "3"}),
            json!({"minLength": -1}),
            json!({"minimum": "0"}),
            json!({"multipleOf": 0}),
            json!({"enum": []}),
            json!({"additionalProperties": "no"}),
            json!({"items": 42}),
            json!({"anyOf": []}),
            json!({"then": {"type": "string"}}),
            json!({"minContains": 2}),
            json!({"exclusiveMinimum": true}),
            json!({"$schema": "https://example.com/unknown-dialect"}),
        ] {
            assert!(
                validate(&schema, &json!({})).is_err(),
                "schema {schema} must fail closed"
            );
        }
    }

    #[test]
    fn schema_numeric_and_size_constraints_are_enforced() {
        assert!(validate(&json!({"const": "fixed"}), &json!("fixed")).is_ok());
        assert!(validate(&json!({"const": "fixed"}), &json!("other")).is_err());
        // Numeric equality crosses representations in enum/const.
        assert!(validate(&json!({"enum": [1, "a"]}), &json!(1.0)).is_ok());
        assert!(validate(&json!({"exclusiveMinimum": 5}), &json!(5)).is_err());
        assert!(validate(&json!({"exclusiveMinimum": 5}), &json!(6)).is_ok());
        assert!(validate(&json!({"minimum": 5, "exclusiveMinimum": true}), &json!(5)).is_err());
        assert!(validate(&json!({"exclusiveMaximum": 5}), &json!(5)).is_err());
        assert!(validate(&json!({"multipleOf": 0.01}), &json!(1.23)).is_ok());
        assert!(validate(&json!({"multipleOf": 0.01}), &json!(1.234)).is_err());
        // A bound at 2^53 cannot be slipped by 2^53 + 1.
        let bound = json!({"maximum": 9_007_199_254_740_992_u64});
        assert!(validate(&bound, &json!(9_007_199_254_740_993_u64)).is_err());
        assert!(validate(&json!({"minItems": 2}), &json!([1])).is_err());
        assert!(validate(&json!({"maxItems": 1}), &json!([1, 2])).is_err());
        assert!(validate(&json!({"uniqueItems": true}), &json!([1, 1.0])).is_err());
        assert!(validate(&json!({"uniqueItems": true}), &json!([1, 2])).is_ok());
        assert!(validate(&json!({"minProperties": 1}), &json!({})).is_err());
        assert!(validate(&json!({"maxProperties": 1}), &json!({"a": 1, "b": 2})).is_err());
    }

    #[test]
    fn schema_array_and_object_keywords_are_enforced() {
        let prefix = json!({
            "prefixItems": [{"type": "string"}, {"type": "integer"}],
            "items": {"type": "boolean"}
        });
        assert!(validate(&prefix, &json!(["a", 1, true])).is_ok());
        assert!(validate(&prefix, &json!(["a", 1, "no"])).is_err());
        assert!(validate(&prefix, &json!([1, 1])).is_err());

        let tuple = json!({
            "items": [{"type": "string"}],
            "additionalItems": false
        });
        assert!(validate(&tuple, &json!(["a"])).is_ok());
        assert!(validate(&tuple, &json!(["a", "b"])).is_err());

        let contains = json!({"contains": {"type": "integer"}, "minContains": 2});
        assert!(validate(&contains, &json!([1, "a", 2])).is_ok());
        assert!(validate(&contains, &json!([1, "a"])).is_err());

        let names = json!({"propertyNames": {"maxLength": 2}});
        assert!(validate(&names, &json!({"ab": 1})).is_ok());
        assert!(validate(&names, &json!({"abc": 1})).is_err());

        let dependent = json!({
            "dependentRequired": {"credit_card": ["billing_address"]}
        });
        assert!(validate(&dependent, &json!({})).is_ok());
        assert!(validate(&dependent, &json!({"credit_card": 1})).is_err());
        assert!(
            validate(
                &dependent,
                &json!({"credit_card": 1, "billing_address": "x"})
            )
            .is_ok()
        );
    }

    #[test]
    fn schema_annotations_and_known_dialect_accepted() {
        let schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "title": "Echo",
            "description": "Echoes text",
            "type": "object",
            "properties": {
                "text": {"type": "string", "default": "", "examples": ["hi"]}
            },
            "additionalProperties": false
        });
        assert!(validate(&schema, &json!({"text": "hi"})).is_ok());
        assert!(validate(&schema, &json!({"text": 1})).is_err());
    }
    #[test]
    fn schema_minimum_and_numeric_exclusive_minimum_both_apply() {
        // Draft 2020-12: the two keywords are independent; the
        // numeric exclusive bound must not replace the inclusive one.
        let schema = json!({"minimum": 10, "exclusiveMinimum": 5});
        assert!(
            validate(&schema, &json!(7)).is_err(),
            "7 is below minimum 10"
        );
        assert!(validate(&schema, &json!(10)).is_ok());
        let schema = json!({"maximum": 10, "exclusiveMaximum": 20});
        assert!(
            validate(&schema, &json!(15)).is_err(),
            "15 is above maximum 10"
        );
        assert!(validate(&schema, &json!(10)).is_ok());
        // And the stricter exclusive bound still bites on its own.
        let schema = json!({"minimum": 5, "exclusiveMinimum": 10});
        assert!(validate(&schema, &json!(10)).is_err());
        assert!(validate(&schema, &json!(11)).is_ok());
        let schema = json!({"maximum": 20, "exclusiveMaximum": 10});
        assert!(validate(&schema, &json!(10)).is_err());
        assert!(validate(&schema, &json!(9)).is_ok());
    }

    #[test]
    fn schema_unused_defs_do_not_reject_whole_schema() {
        // An unused def constrains nothing, even with an unsupported
        // keyword inside; a used one still fails closed.
        let schema = json!({
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "$defs": {"unused": {"type": "string", "pattern": "^x$"}}
        });
        assert!(validate(&schema, &json!({"text": "hi"})).is_ok());
        let used = json!({
            "$ref": "#/$defs/used",
            "$defs": {"used": {"type": "string", "pattern": "^x$"}}
        });
        assert!(validate(&used, &json!("xyz")).is_err());
    }

    #[test]
    fn schema_exponential_ref_chain_is_memoized_not_hanging() {
        // d_i = oneOf[$ref d_{i-1}, $ref d_{i-1}]: naive evaluation
        // is 2^40 branch evaluations; memoization makes it linear
        // and the answer is still exact.
        let mut defs = serde_json::Map::new();
        defs.insert("d0".to_owned(), json!({"const": "x"}));
        for i in 1..=40 {
            let prev = format!("#/$defs/d{}", i - 1);
            defs.insert(
                format!("d{i}"),
                json!({"oneOf": [{"$ref": prev}, {"$ref": prev}]}),
            );
        }
        let schema = json!({"$ref": "#/$defs/d40", "$defs": defs});
        let started = std::time::Instant::now();
        assert!(validate(&schema, &json!("y")).is_err());
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "memoized chain must finish fast, took {:?}",
            started.elapsed()
        );
        // anyOf form of the same chain accepts the matching value.
        let mut defs = serde_json::Map::new();
        defs.insert("d0".to_owned(), json!({"const": "x"}));
        for i in 1..=40 {
            let prev = format!("#/$defs/d{}", i - 1);
            defs.insert(
                format!("d{i}"),
                json!({"anyOf": [{"$ref": prev}, {"$ref": prev}]}),
            );
        }
        let schema = json!({"$ref": "#/$defs/d40", "$defs": defs});
        assert!(validate(&schema, &json!("x")).is_ok());
        assert!(validate(&schema, &json!("y")).is_err());
    }

    #[test]
    fn schema_validation_step_budget_fails_closed_not_hanging() {
        // A flat anyOf wider than the step budget is refused with a
        // clear budget error instead of being evaluated to the end.
        let branches: Vec<serde_json::Value> = (0..=100_000).map(|i| json!({"const": i})).collect();
        let schema = json!({"anyOf": branches});
        let error = validate(&schema, &json!(-1)).expect_err("budget must fail closed");
        assert!(error.contains("budget"), "{error}");
    }

    #[test]
    fn schema_property_names_memo_does_not_cross_contaminate() {
        // propertyNames validates synthetic key strings; results for
        // one object must not leak into the next via reused
        // allocations.
        let schema = json!({
            "type": "array",
            "items": {"type": "object", "propertyNames": {"maxLength": 2}}
        });
        assert!(validate(&schema, &json!([{"ab": 1}, {"abc": 1}])).is_err());
        assert!(validate(&schema, &json!([{"abc": 1}, {"ab": 1}])).is_err());
        assert!(validate(&schema, &json!([{"ab": 1}, {"cd": 1}])).is_ok());
    }
}
