//! JSON text helpers.

use std::borrow::Cow;

/// Drops the whitespace between JSON tokens, borrowing `json` without allocating when it is
/// already compact. Strings can't hold raw whitespace other than spaces and tabs, which stay,
/// so every value, including each digit of a number, is kept.
pub fn compact_cow(json: &str) -> Cow<'_, str> {
    let bytes = json.as_bytes();
    let mut in_string = false;
    let mut escaped = false;
    let mut out: Option<String> = None;
    let mut copy_from = 0;

    for (i, &b) in bytes.iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
        } else if b == b'"' {
            in_string = true;
        } else if matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
            let buf = out.get_or_insert_with(|| String::with_capacity(json.len()));
            buf.push_str(&json[copy_from..i]);
            copy_from = i + 1;
        }
    }

    match out {
        Some(mut buf) => {
            buf.push_str(&json[copy_from..]);
            Cow::Owned(buf)
        }
        None => Cow::Borrowed(json),
    }
}

/// Drops the whitespace between JSON tokens. Strings can't hold raw whitespace other than
/// spaces and tabs, which stay, so every value, including each digit of a number, is kept.
pub fn compact(json: &str) -> String {
    compact_cow(json).into_owned()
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
    use std::borrow::Cow;

    use super::{compact, compact_cow, pretty};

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

    #[test]
    fn compact_cow_borrows_already_compact_json() {
        let already = r#"{"a b":[18446744073709551617,"hello \"world\" \t"],"u":"é🚀"}"#;
        assert!(matches!(compact_cow(already), Cow::Borrowed(s) if s == already));

        let spaced = "{\n  \"a b\": [1, 2]\n}";
        assert!(matches!(
            compact_cow(spaced),
            Cow::Owned(s) if s == r#"{"a b":[1,2]}"#
        ));
    }
}
