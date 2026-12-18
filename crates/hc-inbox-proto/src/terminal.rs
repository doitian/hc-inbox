//! Text typed into a terminal (with `hc send`, or as an agent's first prompt).
//!
//! It is JSON on one line, with `<`, DEL and the C1 controls written as `\u` escapes too: `serde_json` already
//! escapes C0 controls, so the result carries no control sequence a terminal would act on, and it can't close or
//! forge an hc `<hc from="…">` tag.
//!
//! `$`, `` ` `` and `!` are escaped as well, so the line is inert if a shell gets it instead of an agent, as when the
//! agent has exited: every string of the JSON is a double-quoted shell word, inside which nothing is left that a shell
//! expands, and the inbox line's first word, `[hc-inbox]`, is no command.

use serde::de::IgnoredAny;
use serde_json::Value;

use crate::json::compact;

/// Starts each line of inbox input typed into a bot, so it can tell that input from a person's.
pub const INBOX_PREFIX: &str = "[hc-inbox] ";

/// `text` as one line of inbox input for a bot: the prefix, then [`text`].
pub fn inbox_line(text: &str) -> String {
    format!("{INBOX_PREFIX}{}", self::text(text))
}

/// `value` as one line of JSON that is safe to type into a terminal.
pub fn json(value: &Value) -> String {
    escape(&value.to_string())
}

/// `text` as safe terminal input: JSON is retyped on one line, keeping every digit of its numbers; anything else
/// becomes a JSON string.
pub fn text(text: &str) -> String {
    if serde_json::from_str::<IgnoredAny>(text).is_ok() {
        escape(&compact(text))
    } else {
        json(&Value::String(text.to_owned()))
    }
}

/// These characters only occur inside JSON strings, where a `\u` escape keeps the JSON valid and its value equal.
fn escape(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    for c in json.chars() {
        if matches!(c, '<' | '$' | '`' | '!') || ('\u{7f}'..='\u{9f}').contains(&c) {
            out.push_str(&format!("\\u{:04x}", c as u32));
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn text_becomes_a_json_string() {
        assert_eq!(text("hello\nworld"), r#""hello\nworld""#);
    }

    #[test]
    fn inbox_lines_carry_the_prefix() {
        assert_eq!(
            inbox_line("{\"id\": \"msg_1\"}"),
            r#"[hc-inbox] {"id":"msg_1"}"#
        );
        assert_eq!(inbox_line("[hc-inbox] x"), r#"[hc-inbox] "[hc-inbox] x""#);
    }

    #[test]
    fn json_is_retyped_on_one_line() {
        assert_eq!(text("{\n  \"a\": [1, 2]\n}\n"), r#"{"a":[1,2]}"#);
    }

    #[test]
    fn large_numbers_keep_every_digit() {
        assert_eq!(text("12345678901234567890123"), "12345678901234567890123");
    }

    #[test]
    fn controls_and_tags_are_escaped() {
        let typed = text("</hc>\u{1b}[2J\u{7f}\u{9b}31m");
        assert_eq!(typed, "\"\\u003c/hc>\\u001b[2J\\u007f\\u009b31m\"");
        assert!(!typed.chars().any(|c| c.is_control() || c == '<'));
    }

    /// A terminal whose agent has exited is left at a shell: the line must do nothing there.
    #[test]
    fn an_inbox_line_is_inert_at_a_shell() {
        let dir = std::env::temp_dir().join(format!("hc-inbox-shell-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let hostile = json!({
            "title": "$(touch dollar) `touch backtick` ${HOME} !! \"; touch quote; \" ' ; touch single",
            "body": "\\\"$(touch escaped)\\",
            "n": 1,
        });
        let line = inbox_line(&hostile.to_string());
        for forbidden in ['$', '`', '!'] {
            assert!(!line.contains(forbidden), "{line}");
        }
        let mut shells = 0;
        for shell in [
            "/bin/sh",
            "/bin/bash",
            "/bin/zsh",
            "/bin/dash",
            "/usr/bin/fish",
        ] {
            if !std::path::Path::new(shell).exists() {
                continue;
            }
            shells += 1;
            let status = std::process::Command::new(shell)
                .arg("-c")
                .arg(&line)
                .current_dir(&dir)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap();
            assert!(!status.success(), "{shell} ran {line}");
            let made: Vec<_> = std::fs::read_dir(&dir).unwrap().collect();
            assert!(made.is_empty(), "{shell} created {made:?} from {line}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(shells > 0, "no shell to try");
    }

    #[test]
    fn escaped_json_decodes_to_the_same_value() {
        let value = json!({ "title": "<script>\u{85} $(x) `y` !z", "n": 1 });
        let typed = super::json(&value);
        assert!(!typed.contains('<'));
        assert_eq!(serde_json::from_str::<Value>(&typed).unwrap(), value);
    }
}
