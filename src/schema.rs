//! JSON Schema helpers: provider normalization and local validation.
//!
//! Extracted from zamsse `ai::strict_schema`; `validate` is new. Model output is
//! untrusted, so every structured answer is validated here regardless of what the
//! provider promised.

use serde_json::{Value, json};

const MAX_DEPTH: usize = 64;

/// Normalize a schema for "strict" structured-output endpoints: lower-case type names
/// (Gemini style `OBJECT` is accepted), closed objects, every property required.
///
/// Note: strict mode makes optional properties required for the *model*. Local
/// validation still uses the original schema.
pub fn strict_schema(mut schema: Value) -> Value {
    fix(&mut schema, 0);
    schema
}

fn fix(schema: &mut Value, depth: usize) {
    if depth > MAX_DEPTH {
        return;
    }
    if let Some(kind) = schema["type"].as_str() {
        schema["type"] = json!(kind.to_ascii_lowercase());
    }
    if let Some(props) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        let required: Vec<_> = props.keys().cloned().collect();
        props.values_mut().for_each(|prop| fix(prop, depth + 1));
        schema["additionalProperties"] = json!(false);
        schema["required"] = json!(required);
    }
    if let Some(items) = schema.get_mut("items") {
        fix(items, depth + 1);
    }
    for key in ["anyOf", "oneOf", "allOf"] {
        if let Some(list) = schema.get_mut(key).and_then(Value::as_array_mut) {
            list.iter_mut().for_each(|item| fix(item, depth + 1));
        }
    }
}

/// Gemini `responseSchema` dialect: upper-case types, no `additionalProperties` / `$schema`.
pub fn gemini_schema(mut schema: Value) -> Value {
    fn walk(value: &mut Value, depth: usize) {
        if depth > MAX_DEPTH {
            return;
        }
        if let Some(object) = value.as_object_mut() {
            object.remove("additionalProperties");
            object.remove("$schema");
            if let Some(kind) = object.get("type").and_then(Value::as_str) {
                let upper = kind.to_ascii_uppercase();
                object.insert("type".into(), json!(upper));
            }
            object.values_mut().for_each(|child| walk(child, depth + 1));
        } else if let Some(list) = value.as_array_mut() {
            list.iter_mut().for_each(|child| walk(child, depth + 1));
        }
    }
    walk(&mut schema, 0);
    schema
}

/// Validate `value` against the supported subset of JSON Schema.
///
/// Supported: `type` (string or list), `enum`, `const`, `properties`, `required`,
/// `additionalProperties` (bool or schema), `items`, `minItems`, `maxItems`,
/// `minLength`, `maxLength`, `minimum`, `maximum`, `anyOf`, `oneOf`, `allOf`.
/// Unsupported keywords that would change meaning (`$ref`, `not`, `if`, `pattern`...)
/// make validation fail rather than pass silently.
pub fn validate(schema: &Value, value: &Value) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    check(schema, value, "$", 0, &mut errors);
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

fn kind_matches(kind: &str, value: &Value) -> bool {
    match kind.to_ascii_lowercase().as_str() {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        "number" => value.is_number(),
        "integer" => {
            value.is_i64() || value.is_u64() || value.as_f64().is_some_and(|n| n.fract() == 0.0)
        }
        _ => false,
    }
}

fn check(schema: &Value, value: &Value, path: &str, depth: usize, errors: &mut Vec<String>) {
    if errors.len() >= 20 {
        return;
    }
    if depth > MAX_DEPTH {
        errors.push(format!("{path}: nesting too deep"));
        return;
    }
    let Some(rules) = schema.as_object() else {
        if schema != &Value::Bool(true) {
            errors.push(format!("{path}: unsupported schema node"));
        }
        return;
    };
    for key in [
        "$ref",
        "not",
        "if",
        "then",
        "else",
        "pattern",
        "patternProperties",
        "dependentSchemas",
    ] {
        if rules.contains_key(key) {
            errors.push(format!("{path}: unsupported schema keyword `{key}`"));
            return;
        }
    }
    match rules.get("type") {
        Some(Value::String(kind)) if !kind_matches(kind, value) => {
            errors.push(format!("{path}: expected {kind}"));
            return;
        }
        Some(Value::Array(kinds))
            if !kinds
                .iter()
                .filter_map(Value::as_str)
                .any(|k| kind_matches(k, value)) =>
        {
            errors.push(format!("{path}: unexpected type"));
            return;
        }
        _ => {}
    }
    if let Some(allowed) = rules.get("enum").and_then(Value::as_array)
        && !allowed.contains(value)
    {
        errors.push(format!("{path}: not one of the allowed values"));
    }
    if rules.get("const").is_some_and(|expected| expected != value) {
        errors.push(format!("{path}: does not match the constant"));
    }
    if let Some(number) = value.as_f64() {
        if rules
            .get("minimum")
            .and_then(Value::as_f64)
            .is_some_and(|m| number < m)
        {
            errors.push(format!("{path}: below minimum"));
        }
        if rules
            .get("maximum")
            .and_then(Value::as_f64)
            .is_some_and(|m| number > m)
        {
            errors.push(format!("{path}: above maximum"));
        }
    }
    if let Some(text) = value.as_str() {
        let length = text.chars().count() as u64;
        if rules
            .get("minLength")
            .and_then(Value::as_u64)
            .is_some_and(|m| length < m)
        {
            errors.push(format!("{path}: too short"));
        }
        if rules
            .get("maxLength")
            .and_then(Value::as_u64)
            .is_some_and(|m| length > m)
        {
            errors.push(format!("{path}: too long"));
        }
    }
    if let Some(items) = value.as_array() {
        let length = items.len() as u64;
        if rules
            .get("minItems")
            .and_then(Value::as_u64)
            .is_some_and(|m| length < m)
        {
            errors.push(format!("{path}: too few items"));
        }
        if rules
            .get("maxItems")
            .and_then(Value::as_u64)
            .is_some_and(|m| length > m)
        {
            errors.push(format!("{path}: too many items"));
        }
        if let Some(item_schema) = rules.get("items") {
            for (index, item) in items.iter().enumerate() {
                check(
                    item_schema,
                    item,
                    &format!("{path}[{index}]"),
                    depth + 1,
                    errors,
                );
            }
        }
    }
    if let Some(object) = value.as_object() {
        for name in rules
            .get("required")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            if !object.contains_key(name) {
                errors.push(format!("{path}: missing required property `{name}`"));
            }
        }
        let properties = rules.get("properties").and_then(Value::as_object);
        for (name, child) in object {
            let child_path = format!("{path}.{name}");
            match properties.and_then(|p| p.get(name)) {
                Some(child_schema) => check(child_schema, child, &child_path, depth + 1, errors),
                None => match rules.get("additionalProperties") {
                    Some(Value::Bool(false)) => {
                        errors.push(format!("{child_path}: unexpected property"))
                    }
                    Some(extra @ Value::Object(_)) => {
                        check(extra, child, &child_path, depth + 1, errors)
                    }
                    _ => {}
                },
            }
        }
    }
    for key in ["allOf", "anyOf", "oneOf"] {
        let Some(list) = rules.get(key).and_then(Value::as_array) else {
            continue;
        };
        let passing = list
            .iter()
            .filter(|s| {
                let mut scratch = Vec::new();
                check(s, value, path, depth + 1, &mut scratch);
                scratch.is_empty()
            })
            .count();
        let ok = match key {
            "allOf" => passing == list.len(),
            "anyOf" => passing >= 1,
            _ => passing == 1,
        };
        if !ok {
            errors.push(format!("{path}: does not satisfy {key}"));
        }
    }
}

/// Parse model text as JSON, tolerating a surrounding Markdown code fence
/// (some CLIs wrap answers in one).
pub(crate) fn parse_json_text(text: &str) -> Result<Value, String> {
    let trimmed = text.trim();
    let unfenced = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .and_then(|rest| rest.trim_start().strip_suffix("```"))
        .map_or(trimmed, str::trim);
    serde_json::from_str(unfenced)
        .map_err(|error| format!("answer is not valid JSON ({})", error.classify_name()))
}

trait ClassifyName {
    fn classify_name(&self) -> &'static str;
}
impl ClassifyName for serde_json::Error {
    fn classify_name(&self) -> &'static str {
        match self.classify() {
            serde_json::error::Category::Io => "io",
            serde_json::error::Category::Syntax => "syntax",
            serde_json::error::Category::Data => "data",
            serde_json::error::Category::Eof => "truncated",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_schema_closes_objects_and_lowercases_types() {
        let schema = strict_schema(
            json!({"type":"OBJECT","properties":{"passed":{"type":"BOOLEAN"},
            "tags":{"type":"ARRAY","items":{"type":"OBJECT","properties":{"a":{"type":"STRING"}}}}}}),
        );
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["additionalProperties"], false);
        assert_eq!(schema["required"].as_array().unwrap().len(), 2);
        assert_eq!(
            schema["properties"]["tags"]["items"]["additionalProperties"],
            false
        );
    }

    #[test]
    fn gemini_schema_uses_its_dialect() {
        let schema = gemini_schema(
            json!({"type":"object","additionalProperties":false,"properties":{"a":{"type":"string"}}}),
        );
        assert_eq!(schema["type"], "OBJECT");
        assert!(schema.get("additionalProperties").is_none());
        assert_eq!(schema["properties"]["a"]["type"], "STRING");
    }

    #[test]
    fn validates_types_required_enums_and_bounds() {
        let schema = json!({"type":"object","required":["p","kind"],"additionalProperties":false,"properties":{
            "p":{"type":"integer","minimum":1,"maximum":5},
            "kind":{"enum":["a","b"]},
            "notes":{"type":"array","items":{"type":"string","maxLength":3},"maxItems":2}}});
        assert!(validate(&schema, &json!({"p":3,"kind":"a","notes":["ab"]})).is_ok());
        let errors = validate(
            &schema,
            &json!({"p":9,"kind":"z","extra":1,"notes":["abcd","a","b"]}),
        )
        .unwrap_err();
        assert!(errors.iter().any(|e| e.contains("above maximum")));
        assert!(errors.iter().any(|e| e.contains("allowed values")));
        assert!(errors.iter().any(|e| e.contains("unexpected property")));
        assert!(errors.iter().any(|e| e.contains("too long")));
        assert!(errors.iter().any(|e| e.contains("too many items")));
        assert!(
            validate(&schema, &json!({"kind":"a"})).unwrap_err()[0].contains("missing required")
        );
        assert!(validate(&schema, &json!({"p":1.5,"kind":"a"})).is_err());
    }

    #[test]
    fn unsupported_keywords_fail_closed() {
        assert!(validate(&json!({"$ref":"#/x"}), &json!(1)).is_err());
        assert!(validate(&json!({"pattern":"^a"}), &json!("a")).is_err());
    }

    #[test]
    fn parses_fenced_json() {
        assert_eq!(
            parse_json_text("```json\n{\"a\":1}\n```").unwrap(),
            json!({"a":1})
        );
        assert!(parse_json_text("sorry, no").is_err());
    }
}
