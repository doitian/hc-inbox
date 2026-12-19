//! Bodies and payloads that hold JSON, shown indented.

use hc_inbox_proto::json;
use serde_json::value::RawValue;

/// `text` indented when it is a JSON object or array. Other JSON, such as a lone number or
/// word, reads the same either way and is left as prose.
pub fn json_text(text: &str) -> Option<String> {
    let text = text.trim();
    if !text.starts_with(['{', '[']) {
        return None;
    }
    serde_json::from_str::<&RawValue>(text).ok()?;
    Some(json::pretty(text))
}

/// A payload indented. A payload that is a string holding a JSON object or array, as when a
/// publisher sent the JSON text quoted, shows that JSON rather than its escaped string.
pub fn payload(raw: &str) -> String {
    serde_json::from_str::<String>(raw)
        .ok()
        .and_then(|text| json_text(&text))
        .unwrap_or_else(|| json::pretty(raw))
}

#[cfg(test)]
mod tests {
    use super::{json_text, payload};

    #[test]
    fn objects_and_arrays_are_indented_and_other_text_is_not() {
        assert_eq!(
            json_text(" {\"n\":18446744073709551617,\"a\":[1]}\n").as_deref(),
            Some("{\n  \"n\": 18446744073709551617,\n  \"a\": [\n    1\n  ]\n}")
        );
        assert_eq!(json_text("[]").as_deref(), Some("[]"));
        for prose in [
            "deploy failed",
            "42",
            "\"quoted\"",
            "[x] done",
            "{ not json }",
            "",
        ] {
            assert_eq!(json_text(prose), None, "{prose:?}");
        }
    }

    #[test]
    fn a_string_payload_holding_json_shows_that_json() {
        assert_eq!(
            payload(r#""{\"n\":18446744073709551617}""#),
            "{\n  \"n\": 18446744073709551617\n}"
        );
        assert_eq!(payload(r#""plain text""#), r#""plain text""#);
        assert_eq!(payload(r#""42""#), r#""42""#);
        assert_eq!(payload(r#"{"s":"{}"}"#), "{\n  \"s\": \"{}\"\n}");
    }
}
