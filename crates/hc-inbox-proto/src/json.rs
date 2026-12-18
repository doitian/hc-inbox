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

#[cfg(test)]
mod tests {
    use super::compact;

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
