//! Validation for ACP form-mode elicitation (`elicitation/create`).
//!
//! ACP's `form` mode restricts `requestedSchema` to a flat JSON-Schema subset:
//! an object of primitive properties — strings (with optional format
//! constraints), single- and multi-select enums, integers, numbers, and
//! booleans. Two pure passes live here, both dependency-free:
//!
//! - [`check_schema`] structurally classifies an inbound schema: malformed
//!   ones are rejected early with `invalid params`, well-formed ones with a
//!   property outside the subset still surface the card (the operator can
//!   decline or dismiss) instead of dropping the request silently.
//! - [`validate_answer`] checks a submitted `content` object against the
//!   schema: required fields present, no undeclared keys, and every supported
//!   field within its constraints. Per-field messages mirror what the browser
//!   shows so a `400` from the server reads the same as client-side feedback.

use serde_json::Value;

/// The shape of one supported property.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PropertyKind {
    /// A plain string, optionally with `minLength`/`maxLength`/`format`.
    String,
    /// A single-select: `enum: [...]` (with optional `enumNames`).
    Enum,
    /// A titled single-select: `oneOf: [{ const, title }]`.
    OneOf,
    Integer,
    Number,
    Boolean,
    /// A multi-select: `array` with `items` holding an enum or `anyOf` consts.
    MultiSelect,
    /// Outside the ACP subset (nested objects, `$ref`, unknown types): the
    /// card still renders, with an explanation; accept is refused for the
    /// field.
    Unsupported,
}

/// Whether a schema is renderable at all, and whether every field is
/// answerable in this client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaCheck {
    /// Every property is inside the ACP form subset.
    Supported,
    /// Structurally valid, but at least one property is outside the subset:
    /// surface the card, let the operator decline or dismiss.
    Unsupported,
}

/// The `properties` object of a well-formed schema, or the reason it is not.
fn properties_of(schema: &Value) -> Result<&serde_json::Map<String, Value>, String> {
    let Some(object) = schema.as_object() else {
        return Err("requestedSchema must be a JSON object".to_string());
    };
    if object.get("type").and_then(Value::as_str) != Some("object") {
        return Err("requestedSchema must have type \"object\"".to_string());
    }
    let Some(properties) = object.get("properties").and_then(Value::as_object) else {
        return Err("requestedSchema must declare a \"properties\" object".to_string());
    };
    Ok(properties)
}

/// Classify one property schema against the ACP form subset. Select kinds
/// require every offered value to be a string: a non-string enum item or
/// const makes the property out-of-subset rather than silently
/// unsatisfiable.
fn classify(property: &Value) -> PropertyKind {
    let kind = property.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "boolean" => PropertyKind::Boolean,
        "integer" => PropertyKind::Integer,
        "number" => PropertyKind::Number,
        "string" => {
            if let Some(values) = property.get("enum").and_then(Value::as_array) {
                if values.is_empty() {
                    return PropertyKind::String;
                }
                return if values.iter().all(Value::is_string) {
                    PropertyKind::Enum
                } else {
                    PropertyKind::Unsupported
                };
            }
            if let Some(choices) = property.get("oneOf").and_then(Value::as_array) {
                if choices.is_empty() {
                    return PropertyKind::String;
                }
                return if choices
                    .iter()
                    .all(|choice| choice.get("const").is_some_and(Value::is_string))
                {
                    PropertyKind::OneOf
                } else {
                    PropertyKind::Unsupported
                };
            }
            PropertyKind::String
        }
        "array" => {
            let items = property.get("items");
            let enum_items = items
                .and_then(|items| items.get("enum"))
                .and_then(Value::as_array)
                .is_some_and(|values| !values.is_empty() && values.iter().all(Value::is_string));
            let anyof_items = items
                .and_then(|items| items.get("anyOf"))
                .and_then(Value::as_array)
                .is_some_and(|choices| {
                    !choices.is_empty()
                        && choices
                            .iter()
                            .all(|choice| choice.get("const").is_some_and(Value::is_string))
                });
            if enum_items || anyof_items {
                PropertyKind::MultiSelect
            } else {
                PropertyKind::Unsupported
            }
        }
        _ => PropertyKind::Unsupported,
    }
}

/// Structurally validate an inbound form `requestedSchema`.
///
/// `Err` carries the reason the request is malformed — the handler answers
/// the adapter with `invalid params` and never stalls the stream. A supported
/// but partly out-of-subset schema returns [`SchemaCheck::Unsupported`] so the
/// question still reaches the operator. An empty `properties` object is a
/// valid degenerate form: the question is the prompt itself, and the only
/// acceptable answer is an empty object.
pub fn check_schema(schema: &Value) -> Result<SchemaCheck, String> {
    let properties = properties_of(schema)?;
    if properties.values().any(|property| !property.is_object()) {
        return Err("every requestedSchema property must be an object".to_string());
    }
    if properties
        .values()
        .any(|p| classify(p) == PropertyKind::Unsupported)
    {
        return Ok(SchemaCheck::Unsupported);
    }
    Ok(SchemaCheck::Supported)
}

/// The option values a single-select accepts, if the property is a select.
fn single_select_options<'a>(property: &'a Value, kind: &PropertyKind) -> Option<Vec<&'a str>> {
    match kind {
        PropertyKind::Enum => property
            .get("enum")
            .and_then(Value::as_array)
            .map(|values| values.iter().filter_map(Value::as_str).collect()),
        PropertyKind::OneOf => property
            .get("oneOf")
            .and_then(Value::as_array)
            .map(|choices| {
                choices
                    .iter()
                    .filter_map(|choice| choice.get("const").and_then(Value::as_str))
                    .collect()
            }),
        _ => None,
    }
}

/// The option values a multi-select accepts, if it is one.
fn multi_select_options(property: &Value) -> Option<Vec<&str>> {
    let items = property.get("items")?;
    items
        .get("enum")
        .and_then(Value::as_array)
        .map(|values| values.iter().filter_map(Value::as_str).collect())
        .or_else(|| {
            items.get("anyOf").and_then(Value::as_array).map(|choices| {
                choices
                    .iter()
                    .filter_map(|choice| choice.get("const").and_then(Value::as_str))
                    .collect()
            })
        })
}

fn as_finite(value: &Value) -> Option<f64> {
    value.as_f64().filter(|n| n.is_finite())
}

fn format_ok(format: &str, text: &str) -> bool {
    match format {
        "email" => {
            if text.chars().any(char::is_whitespace) {
                return false;
            }
            // Exactly one `@`: a second one in the domain is not an email.
            let Some((local, domain)) = text.split_once('@') else {
                return false;
            };
            !local.is_empty()
                && !domain.is_empty()
                && !domain.contains('@')
                && !domain.starts_with('.')
                && !domain.ends_with('.')
        }
        "uri" => text.split_once(':').is_some_and(|(scheme, rest)| {
            !scheme.is_empty()
                && scheme.chars().next().is_some_and(char::is_alphabetic)
                && scheme
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
                && !rest.is_empty()
                && !rest.chars().any(char::is_whitespace)
        }),
        "date" => chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d").is_ok(),
        "date-time" => chrono::DateTime::parse_from_rfc3339(text).is_ok(),
        _ => true,
    }
}

/// Validate a submitted `content` object against a form `requestedSchema`.
///
/// `Ok(())` accepts; `Err` carries one human-readable message per problem
/// field (required fields missing, undeclared keys, constraint violations),
/// which the API surfaces as a `400` with structured details.
pub fn validate_answer(schema: &Value, content: &Value) -> Result<(), Vec<String>> {
    let properties = match properties_of(schema) {
        Ok(properties) => properties,
        Err(reason) => return Err(vec![reason]),
    };
    let Some(object) = content.as_object() else {
        return Err(vec![
            "the accepted content must be a JSON object".to_string()
        ]);
    };
    let mut errors = Vec::new();

    let required = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|keys| {
            keys.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    for key in &required {
        match object.get(key) {
            None | Some(Value::Null) => {
                let label = properties
                    .get(key)
                    .and_then(|property| property.get("title"))
                    .and_then(Value::as_str)
                    .filter(|t| !t.is_empty())
                    .unwrap_or(key);
                errors.push(format!("\"{label}\" is required"));
            }
            Some(_) => {}
        }
    }
    for key in object.keys() {
        if !properties.contains_key(key) {
            errors.push(format!("\"{key}\" is not a declared field of the question"));
        }
    }
    for (key, property) in properties {
        let Some(value) = object.get(key) else {
            continue;
        };
        if value.is_null() {
            // ACP's ElicitationContentValue has no null: an explicit null is
            // a malformed answer, not an omitted one. A required key's null
            // is already reported as "is required" by the loop above.
            if !required.contains(key) {
                let label = property
                    .get("title")
                    .and_then(Value::as_str)
                    .filter(|t| !t.is_empty())
                    .unwrap_or(key);
                errors.push(format!("\"{label}\" must not be null"));
            }
            continue;
        }
        let kind = classify(property);
        let label = property
            .get("title")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .unwrap_or(key);
        match kind {
            PropertyKind::Unsupported => {
                errors.push(format!(
                    "\"{label}\" uses a schema this client cannot submit; decline or dismiss instead"
                ));
            }
            PropertyKind::String => {
                let Some(text) = value.as_str() else {
                    errors.push(format!("\"{label}\" must be a string"));
                    continue;
                };
                if let Some(min) = property.get("minLength").and_then(Value::as_u64) {
                    if (text.chars().count() as u64) < min {
                        errors.push(format!(
                            "\"{label}\" must be at least {min} character{}",
                            if min == 1 { "" } else { "s" }
                        ));
                    }
                }
                if let Some(max) = property.get("maxLength").and_then(Value::as_u64) {
                    if (text.chars().count() as u64) > max {
                        errors.push(format!("\"{label}\" must be at most {max} characters"));
                    }
                }
                if let Some(format) = property.get("format").and_then(Value::as_str) {
                    if !format_ok(format, text) {
                        errors.push(format!("\"{label}\" is not a valid {format}"));
                    }
                }
            }
            PropertyKind::Enum | PropertyKind::OneOf => {
                let Some(text) = value.as_str() else {
                    errors.push(format!("\"{label}\" must be a string"));
                    continue;
                };
                let options = single_select_options(property, &kind).unwrap_or_default();
                if !options.contains(&text) {
                    errors.push(format!("\"{label}\" must be one of the offered choices"));
                }
            }
            PropertyKind::Integer => {
                // JSON has one number type, so an integral float (`3.0`) is
                // as much an integer as `3`; only a fractional part
                // disqualifies.
                let Some(number) = as_finite(value).filter(|n| n.fract() == 0.0) else {
                    errors.push(format!("\"{label}\" must be an integer"));
                    continue;
                };
                if let Some(min) = property.get("minimum").and_then(as_finite) {
                    if number < min {
                        errors.push(format!("\"{label}\" must be at least {min}"));
                    }
                }
                if let Some(max) = property.get("maximum").and_then(as_finite) {
                    if number > max {
                        errors.push(format!("\"{label}\" must be at most {max}"));
                    }
                }
            }
            PropertyKind::Number => {
                let Some(number) = as_finite(value) else {
                    errors.push(format!("\"{label}\" must be a finite number"));
                    continue;
                };
                if let Some(min) = property.get("minimum").and_then(as_finite) {
                    if number < min {
                        errors.push(format!("\"{label}\" must be at least {min}"));
                    }
                }
                if let Some(max) = property.get("maximum").and_then(as_finite) {
                    if number > max {
                        errors.push(format!("\"{label}\" must be at most {max}"));
                    }
                }
            }
            PropertyKind::Boolean => {
                if !value.is_boolean() {
                    errors.push(format!("\"{label}\" must be true or false"));
                }
            }
            PropertyKind::MultiSelect => {
                let Some(entries) = value.as_array() else {
                    errors.push(format!("\"{label}\" must be an array of choices"));
                    continue;
                };
                let mut texts = Vec::with_capacity(entries.len());
                for entry in entries {
                    let Some(text) = entry.as_str() else {
                        errors.push(format!("\"{label}\" must contain only strings"));
                        continue;
                    };
                    texts.push(text);
                }
                let options = multi_select_options(property).unwrap_or_default();
                if texts.iter().any(|text| !options.contains(text)) {
                    errors.push(format!("\"{label}\" must only contain offered choices"));
                }
                let unique = texts.iter().collect::<std::collections::HashSet<_>>();
                if unique.len() != texts.len() {
                    errors.push(format!("\"{label}\" must not repeat a choice"));
                }
                if let Some(min) = property.get("minItems").and_then(Value::as_u64) {
                    if (texts.len() as u64) < min {
                        errors.push(format!(
                            "\"{label}\" needs at least {min} choice{}",
                            if min == 1 { "" } else { "s" }
                        ));
                    }
                }
                if let Some(max) = property.get("maxItems").and_then(Value::as_u64) {
                    if (texts.len() as u64) > max {
                        errors.push(format!("\"{label}\" allows at most {max} choices"));
                    }
                }
            }
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn schema() -> Value {
        json!({
        "type": "object",
        "title": "Testy elicitation form",
        "properties": {
            "name": { "type": "string", "title": "Name" },
            "email": { "type": "string", "format": "email" },
            "homepage": { "type": "string", "format": "uri" },
            "birthday": { "type": "string", "format": "date" },
            "available_at": { "type": "string", "format": "date-time" },
            "confidence": { "type": "number", "minimum": 0.0, "maximum": 1.0 },
            "age": { "type": "integer", "minimum": 0, "maximum": 120 },
            "confirmed": { "type": "boolean" },
            "priority": {
                "type": "string",
                "enum": ["low", "normal", "high"]
            },
            "approach": {
                "type": "string",
                "oneOf": [
                    { "const": "extend", "title": "Extend the reviewed control" },
                    { "const": "replace", "title": "Replace it" }
                ]
            },
            "tags": {
                "type": "array",
                "minItems": 1,
                "maxItems": 2,
                "items": { "type": "string", "enum": ["rust", "acp"] }
            }
        },
        "required": ["name", "confidence", "age", "confirmed"]
        })
    }

    #[test]
    fn classifies_the_supported_subset() {
        assert_eq!(check_schema(&schema()), Ok(SchemaCheck::Supported));
    }

    #[test]
    fn malformed_schemas_are_rejected_with_a_reason() {
        assert!(check_schema(&json!("not an object")).is_err());
        assert!(check_schema(&json!({ "type": "string" })).is_err());
        assert!(check_schema(&json!({ "type": "object" })).is_err());
    }

    #[test]
    fn an_empty_properties_object_is_a_valid_degenerate_form() {
        let schema = json!({ "type": "object", "properties": {} });
        assert_eq!(check_schema(&schema), Ok(SchemaCheck::Supported));
        assert_eq!(validate_answer(&schema, &json!({})), Ok(()));
        let errors = validate_answer(&schema, &json!({ "extra": "x" })).unwrap_err();
        assert!(errors.iter().any(|e| e.contains("not a declared field")));
    }

    #[test]
    fn an_out_of_subset_property_surfaces_as_unsupported_not_malformed() {
        let schema = json!({
            "type": "object",
            "properties": {
                "fine": { "type": "string" },
                "nested": { "type": "object", "properties": { "x": { "type": "string" } } }
            }
        });
        assert_eq!(check_schema(&schema), Ok(SchemaCheck::Unsupported));
    }

    #[test]
    fn non_string_select_values_are_out_of_subset_not_unsatisfiable() {
        // A numeric enum (or a non-string oneOf const) cannot be answered
        // with the string the control produces, so it reads as unsupported —
        // the card renders with an explanation instead of a silently
        // unwinnable field.
        let schema = json!({
            "type": "object",
            "properties": {
                "numeric": { "type": "string", "enum": [1, 2] },
                "odd_const": { "type": "string", "oneOf": [{ "const": 3 }] },
                "mixed_items": { "type": "array", "items": { "type": "string", "enum": ["a", 2] } }
            }
        });
        assert_eq!(check_schema(&schema), Ok(SchemaCheck::Unsupported));
    }

    #[test]
    fn email_and_uri_formats_reject_whitespace_and_empty_shapes() {
        let schema = json!({
            "type": "object",
            "properties": {
                "email": { "type": "string", "format": "email" },
                "homepage": { "type": "string", "format": "uri" }
            }
        });
        let errors = validate_answer(&schema, &json!({ "email": "a@b@c", "homepage": "http:" }))
            .unwrap_err();
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(errors.iter().any(|e| e.contains("valid email")));
        assert!(errors.iter().any(|e| e.contains("valid uri")));
        let errors = validate_answer(
            &schema,
            &json!({ "email": "a b@example.com", "homepage": "http://ex ample.test" }),
        )
        .unwrap_err();
        assert_eq!(errors.len(), 2, "{errors:?}");
    }

    #[test]
    fn accepts_a_complete_answer() {
        let content = json!({
            "name": "Testy",
            "email": "testy@example.com",
            "homepage": "https://example.com",
            "birthday": "2026-01-01",
            "available_at": "2026-01-01T10:00:00Z",
            "confidence": 0.5,
            "age": 30,
            "confirmed": true,
            "priority": "high",
            "approach": "extend",
            "tags": ["rust", "acp"]
        });
        assert_eq!(validate_answer(&schema(), &content), Ok(()));
    }

    #[test]
    fn reports_every_violation_per_field() {
        let content = json!({
            "name": null,
            "email": "not-an-email",
            "homepage": "no scheme",
            "birthday": "01/02/2026",
            "available_at": "tomorrow",
            "confidence": 1.5,
            "age": 200.5,
            "confirmed": "yes",
            "priority": "urgent",
            "approach": "invent",
            "tags": ["rust", "rust", "ruby"],
            "extra": "undeclared"
        });
        let errors = validate_answer(&schema(), &content).unwrap_err();
        assert_eq!(errors.len(), 14, "{errors:?}");
        assert!(
            errors.iter().any(|e| e.contains("\"Name\" is required")),
            "{errors:?}"
        );
        assert!(errors.iter().any(|e| e.contains("valid email")));
        assert!(errors.iter().any(|e| e.contains("valid uri")));
        assert!(errors.iter().any(|e| e.contains("valid date")));
        assert!(errors.iter().any(|e| e.contains("valid date-time")));
        assert!(errors.iter().any(|e| e.contains("at most 1")));
        assert!(
            errors
                .iter()
                .any(|e| e.contains("\"age\" must be an integer")),
            "{errors:?}"
        );
        assert!(errors
            .iter()
            .any(|e| e.contains("\"confirmed\" must be true or false")));
        assert!(
            errors.iter().any(|e| e.contains("offered choices")),
            "{errors:?}"
        );
        assert!(errors.iter().any(|e| e.contains("not repeat a choice")));
        assert!(errors.iter().any(|e| e.contains("not a declared field")));
    }

    #[test]
    fn integers_accept_integral_floats_and_reject_fractional_ones() {
        let schema = json!({
            "type": "object",
            "properties": {
                "count": { "type": "integer" },
                "score": { "type": "number" }
            },
            "required": ["count", "score"]
        });
        assert_eq!(
            validate_answer(&schema, &json!({ "count": 3, "score": 1 })),
            Ok(())
        );
        // A JSON `3.0` is an integer to JSON Schema; only a fractional part
        // disqualifies.
        assert_eq!(
            validate_answer(&schema, &json!({ "count": 3.0, "score": 1 })),
            Ok(())
        );
        let errors = validate_answer(&schema, &json!({ "count": 3.5, "score": 1 })).unwrap_err();
        assert!(
            errors.iter().any(|e| e.contains("must be an integer")),
            "{errors:?}"
        );
    }

    #[test]
    fn explicit_nulls_are_rejected_rather_than_forwarded() {
        // ACP's ElicitationContentValue has no null, so an explicit null on
        // an optional key is a malformed answer — never forwarded on the
        // wire. A required key's null reads as the missing field it is.
        let errors = validate_answer(
            &schema(),
            &json!({ "name": null, "homepage": null, "confirmed": true, "confidence": 0.0, "age": 0 }),
        )
        .unwrap_err();
        assert!(
            errors.iter().any(|e| e.contains("\"Name\" is required")),
            "{errors:?}"
        );
        assert!(
            errors
                .iter()
                .any(|e| e.contains("\"homepage\" must not be null")),
            "{errors:?}"
        );
    }

    #[test]
    fn optional_nulls_pass_but_absent_required_fields_fail() {
        let content = json!({ "name": "x", "confirmed": false, "confidence": 0.0, "age": 0 });
        assert_eq!(validate_answer(&schema(), &content), Ok(()));
        let errors = validate_answer(&schema(), &json!({ "name": "x" })).unwrap_err();
        assert_eq!(errors.len(), 3, "{errors:?}");
        assert!(errors.iter().all(|e| e.contains("is required")));
    }

    #[test]
    fn an_unsupported_field_refuses_accept_with_an_explanation() {
        let schema = json!({
            "type": "object",
            "properties": {
                "fine": { "type": "string" },
                "nested": { "type": "object", "properties": {} }
            },
            "required": ["nested"]
        });
        let errors = validate_answer(&schema, &json!({ "fine": "x", "nested": {} })).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| e.contains("cannot submit; decline or dismiss")),
            "{errors:?}"
        );
    }
}
