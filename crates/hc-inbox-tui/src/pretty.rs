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

/// The most lines indented JSON may take on screen. The detail pane scrolls at most
/// `u16::MAX` rows, and wrapping adds rows, so longer JSON, such as a long flat array, shows
/// compact, wrapping to far fewer rows.
pub const SCREEN_LINES: usize = 10_000;

/// Indented JSON from [`json_text`] or [`payload`], compact when it is over [`SCREEN_LINES`].
pub fn on_screen(json: String) -> String {
    if json.lines().count() > SCREEN_LINES {
        json::compact(&json)
    } else {
        json
    }
}

#[cfg(test)]
mod tests {
    use super::{SCREEN_LINES, json_text, on_screen, payload};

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

    #[test]
    fn a_long_flat_array_shows_compact_on_screen() {
        let zeros = format!("[{}]", vec!["0"; 70_000].join(", "));
        let indented = json_text(&zeros).unwrap();
        assert!(indented.lines().count() > SCREEN_LINES);
        assert_eq!(on_screen(indented), zeros.replace(' ', ""));
        let short = json_text("[0, 0]").unwrap();
        assert_eq!(on_screen(short.clone()), short);
        assert_eq!(
            on_screen(payload(&format!("{zeros:?}"))),
            zeros.replace(' ', "")
        );
    }
}
