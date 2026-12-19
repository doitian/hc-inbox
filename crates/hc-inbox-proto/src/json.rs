//! JSON text helpers.

/// Drops the whitespace between JSON tokens. Strings can't hold raw whitespace other than
/// spaces and tabs, which stay, so every value, including each digit of a number, is kept.
pub fn compact(json: &str) -> String {
    let mut compact = String::with_capacity(json.len());
    let mut in_string = false;
    let mut escaped = false;
    for c in json.chars() {
        if in_string {
            compact.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
        } else if c == '"' {
            in_string = true;
            compact.push(c);
        } else if !matches!(c, ' ' | '\t' | '\n' | '\r') {
            compact.push(c);
        }
    }
    compact
}

/// How many times longer than its compact form [`pretty`] lets JSON grow.
pub const PRETTY_GROWTH: usize = 8;

/// Indents JSON two spaces a level with a space after each colon, keeping each value as
/// written, so a number keeps every digit. Indenting deep nesting grows with its depth, so
/// JSON that would come out more than [`PRETTY_GROWTH`] times longer (plus 64 KiB) is
/// returned compact instead.
pub fn pretty(json: &str) -> String {
    let compact = compact(json);
    let budget = compact.len().saturating_mul(PRETTY_GROWTH) + (64 << 10);
    let mut pretty = String::with_capacity(compact.len() * 2);
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    let newline = |pretty: &mut String, depth: usize| {
        pretty.push('\n');
        pretty.extend(std::iter::repeat_n("  ", depth));
    };
    let mut chars = compact.chars().peekable();
    while let Some(c) = chars.next() {
        if in_string {
            pretty.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        if pretty.len() > budget {
            return compact;
        }
        match c {
            '"' => {
                in_string = true;
                pretty.push(c);
            }
            '{' | '[' => {
                pretty.push(c);
                match chars.next_if(|next| matches!(next, '}' | ']')) {
                    Some(close) => pretty.push(close),
                    None => {
                        depth += 1;
                        newline(&mut pretty, depth);
                    }
                }
            }
            '}' | ']' => {
                depth = depth.saturating_sub(1);
                newline(&mut pretty, depth);
                pretty.push(c);
            }
            ',' => {
                pretty.push(c);
                newline(&mut pretty, depth);
            }
            ':' => pretty.push_str(": "),
            c => pretty.push(c),
        }
    }
    pretty
}

#[cfg(test)]
mod tests {
    use super::{compact, pretty};

    #[test]
    fn pretty_indents_and_keeps_every_value() {
        let json = r#"{"a": [18446744073709551617, 1.50, {}, []], "s": "x, {y}: \"z\" ", "o": {"k": null}}"#;
        assert_eq!(
            pretty(json),
            r#"{
  "a": [
    18446744073709551617,
    1.50,
    {},
    []
  ],
  "s": "x, {y}: \"z\" ",
  "o": {
    "k": null
  }
}"#
        );
        assert_eq!(pretty(r#""text""#), r#""text""#);
    }

    #[test]
    fn deep_nesting_comes_out_compact() {
        let depth = 200_000;
        let deep = format!("{}1{}", "[".repeat(depth), "]".repeat(depth));
        serde_json::from_str::<&serde_json::value::RawValue>(&deep).unwrap();
        assert_eq!(pretty(&deep), deep);

        let shallow = format!("{}1{}", "[".repeat(20), "]".repeat(20));
        assert!(pretty(&shallow).contains("\n                                        1\n"));
    }

    #[test]
    fn compact_keeps_strings_and_numbers() {
        let json = "{\r\n \"a b\" :\t[18446744073709551617,\r 1.50],\n\"q\\\"\\\\\": \" x \\\" \"}";
        let compact = compact(json);
        assert_eq!(
            compact,
            "{\"a b\":[18446744073709551617,1.50],\"q\\\"\\\\\":\" x \\\" \"}"
        );
        let original: serde_json::Value = serde_json::from_str(json).unwrap();
        let reparsed: serde_json::Value = serde_json::from_str(&compact).unwrap();
        assert_eq!(original, reparsed);
    }
}
