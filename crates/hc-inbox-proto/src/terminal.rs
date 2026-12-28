//! Text typed into a terminal (with `hc send`, or as an agent's first prompt).
//!
//! It is JSON on one line, with `<`, DEL and the C1 controls written as `\u` escapes too: `serde_json` already
//! escapes C0 controls, so the result carries no control sequence a terminal would act on, and it can't close or
//! forge an hc `<hc from="…">` tag.
//!
//! `$`, `` ` `` and `!` are escaped as well, so the line is inert if a shell gets it instead of an agent, as when the
//! agent has exited: every string of the JSON is a double-quoted shell word, inside which nothing is left that a shell
//! expands. The prefix's bracket is escaped too, `\[hc-inbox]`: unescaped, `[hc-inbox]` is a glob that a one-letter
//! file name such as `h` would turn into a command; escaped, it is the literal word `[hc-inbox]`, which is no command.

use serde::de::IgnoredAny;
use serde_json::Value;

/// Starts each line of inbox input typed into a bot, so it can tell that input from a person's.
pub const INBOX_PREFIX: &str = "\\[hc-inbox] ";

/// `text` as one line of inbox input for a bot: the prefix, then [`text`].
pub fn inbox_line(text: &str) -> String {
    let mut out = String::with_capacity(INBOX_PREFIX.len() + text.len());
    out.push_str(INBOX_PREFIX);
    push_text(text, &mut out);
    out
}

/// Formats `text` as an inbox line if its byte length does not exceed `max_bytes`, bailing out
/// early without validating or allocating the full input once escaped output exceeds the limit.
pub fn inbox_line_bounded(text: &str, max_bytes: usize) -> Option<String> {
    let budget = max_bytes.checked_sub(INBOX_PREFIX.len())?;
    let mut out = String::with_capacity(INBOX_PREFIX.len() + text.len().min(budget));
    out.push_str(INBOX_PREFIX);
    // Compacting + escaping any text is never longer than escaping it as a JSON string, so
    // exceeding `max_bytes` here rules out both valid JSON and plain-text fallback without
    // scanning the rest of `text`.
    if !compact_and_escape_bounded(text, &mut out, max_bytes) {
        return None;
    }
    if serde_json::from_str::<IgnoredAny>(text).is_ok() {
        return Some(out);
    }
    out.truncate(INBOX_PREFIX.len());
    push_json_string_bounded(text, &mut out, max_bytes).then_some(out)
}

/// Whether [`inbox_line`] for `text` fits in `max_bytes` bytes, bailing out early without
/// allocating.
pub fn inbox_line_fits(text: &str, max_bytes: usize) -> bool {
    let Some(budget) = max_bytes.checked_sub(INBOX_PREFIX.len()) else {
        return false;
    };
    if compact_and_escape_len_bounded(text, budget).is_none() {
        return false;
    }
    if serde_json::from_str::<IgnoredAny>(text).is_ok() {
        return true;
    }
    json_string_len_bounded(text, budget).is_some()
}

/// `value` as one line of JSON that is safe to type into a terminal.
pub fn json(value: &Value) -> String {
    escape(&value.to_string())
}

/// `text` as safe terminal input: JSON is retyped on one line, keeping every digit of its numbers; anything else
/// becomes a JSON string.
pub fn text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    push_text(text, &mut out);
    out
}

fn push_text(text: &str, out: &mut String) {
    if serde_json::from_str::<IgnoredAny>(text).is_ok() {
        let _ = compact_and_escape_bounded(text, out, usize::MAX);
    } else {
        let _ = push_json_string_bounded(text, out, usize::MAX);
    }
}

fn needs_escape(c: char) -> bool {
    matches!(c, '<' | '$' | '`' | '!') || ('\u{7f}'..='\u{9f}').contains(&c)
}

fn escaped_char_len(c: char) -> usize {
    if needs_escape(c) { 6 } else { c.len_utf8() }
}

fn push_unicode_escape(out: &mut String, c: char) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let code = c as u32;
    let buf = [
        b'\\',
        b'u',
        HEX[((code >> 12) & 0xf) as usize],
        HEX[((code >> 8) & 0xf) as usize],
        HEX[((code >> 4) & 0xf) as usize],
        HEX[(code & 0xf) as usize],
    ];
    out.push_str(std::str::from_utf8(&buf).expect("ASCII hex"));
}

fn push_escaped_char(out: &mut String, c: char) {
    if needs_escape(c) {
        push_unicode_escape(out, c);
    } else {
        out.push(c);
    }
}

fn compact_and_escape_bounded(json: &str, out: &mut String, max_bytes: usize) -> bool {
    let mut in_string = false;
    let mut escaped = false;
    for c in json.chars() {
        if in_string {
            let add = escaped_char_len(c);
            if out.len().saturating_add(add) > max_bytes {
                return false;
            }
            push_escaped_char(out, c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
        } else if c == '"' {
            if out.len().saturating_add(1) > max_bytes {
                return false;
            }
            in_string = true;
            out.push('"');
        } else if !matches!(c, ' ' | '\t' | '\n' | '\r') {
            let add = escaped_char_len(c);
            if out.len().saturating_add(add) > max_bytes {
                return false;
            }
            push_escaped_char(out, c);
        }
    }
    true
}

fn compact_and_escape_len_bounded(json: &str, max_bytes: usize) -> Option<usize> {
    let mut len = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for c in json.chars() {
        if in_string {
            len = len.checked_add(escaped_char_len(c))?;
            if len > max_bytes {
                return None;
            }
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
        } else if c == '"' {
            len = len.checked_add(1)?;
            if len > max_bytes {
                return None;
            }
            in_string = true;
        } else if !matches!(c, ' ' | '\t' | '\n' | '\r') {
            len = len.checked_add(escaped_char_len(c))?;
            if len > max_bytes {
                return None;
            }
        }
    }
    Some(len)
}

fn json_string_char_len(c: char) -> usize {
    match c {
        '"' | '\\' | '\x08' | '\x0c' | '\n' | '\r' | '\t' => 2,
        c if (c as u32) < 0x20 || needs_escape(c) => 6,
        c => c.len_utf8(),
    }
}

fn push_json_string_bounded(text: &str, out: &mut String, max_bytes: usize) -> bool {
    if out.len().saturating_add(text.len()).saturating_add(2) > max_bytes {
        return false;
    }
    out.push('"');
    for c in text.chars() {
        let add = json_string_char_len(c);
        if out.len().saturating_add(add).saturating_add(1) > max_bytes {
            return false;
        }
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || needs_escape(c) => push_unicode_escape(out, c),
            c => out.push(c),
        }
    }
    out.push('"');
    true
}

fn json_string_len_bounded(text: &str, max_bytes: usize) -> Option<usize> {
    if text.len().saturating_add(2) > max_bytes {
        return None;
    }
    let mut len = 2usize;
    for c in text.chars() {
        len = len.checked_add(json_string_char_len(c))?;
        if len > max_bytes {
            return None;
        }
    }
    Some(len)
}

/// These characters only occur inside JSON strings, where a `\u` escape keeps the JSON valid and its value equal.
fn escape(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    for c in json.chars() {
        push_escaped_char(&mut out, c);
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
            r#"\[hc-inbox] {"id":"msg_1"}"#
        );
        assert_eq!(
            inbox_line("\\[hc-inbox] x"),
            r#"\[hc-inbox] "\\[hc-inbox] x""#
        );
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

    /// A terminal whose agent has exited is left at a shell: the line must do nothing there, even with a one-letter
    /// file in the folder that the prefix would match as a glob, and a command of that name.
    #[cfg(unix)]
    #[test]
    fn an_inbox_line_is_inert_at_a_shell() {
        const LETTERS: [&str; 8] = ["h", "c", "i", "n", "b", "o", "x", "-"];
        let root = std::env::temp_dir().join(format!("hc-inbox-shell-{}", std::process::id()));
        let dir = root.join("cwd");
        let bin = root.join("bin");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        for letter in LETTERS {
            std::fs::write(dir.join(letter), "").unwrap();
            let command = bin.join(letter);
            std::fs::write(&command, format!("#!/bin/sh\ntouch 'ran {letter}'\n")).unwrap();
            let mut permissions = std::fs::metadata(&command).unwrap().permissions();
            std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
            std::fs::set_permissions(&command, permissions).unwrap();
        }
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let hostile = json!({
            "title": "$(touch dollar) `touch backtick` ${HOME} !! \"; touch quote; \" ' ; touch single",
            "body": "\\\"$(touch escaped)\\",
            "n": 1,
        });
        let line = inbox_line(&hostile.to_string());
        for forbidden in ['$', '`', '!'] {
            assert!(!line.contains(forbidden), "{line}");
        }
        let unescaped = line.strip_prefix('\\').unwrap();
        let ran = |shell: &str, line: &str| {
            let status = std::process::Command::new(shell)
                .arg("-c")
                .arg(line)
                .current_dir(&dir)
                .env("PATH", &path)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap();
            let mut made: Vec<_> = std::fs::read_dir(&dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .filter(|name| !LETTERS.contains(&name.as_str()))
                .collect();
            for name in &made {
                std::fs::remove_file(dir.join(name)).unwrap();
            }
            made.sort();
            (status.success(), made)
        };
        let mut shells = Vec::new();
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
            shells.push(shell);
            assert_eq!(ran(shell, &line), (false, vec![]), "{shell} ran {line}");
        }
        for (shell, glob) in [("/bin/bash", "ran b"), ("/bin/zsh", "ran b")] {
            if shells.contains(&shell) {
                assert_eq!(
                    ran(shell, unescaped),
                    (true, vec![glob.to_owned()]),
                    "the test's folder makes an unescaped prefix run a command under {shell}"
                );
            }
        }
        std::fs::remove_dir_all(&root).unwrap();
        assert!(
            shells.contains(&"/bin/bash"),
            "bash is needed for this test"
        );
        if cfg!(target_os = "macos") {
            assert!(shells.contains(&"/bin/zsh"), "zsh is needed for this test");
        }
    }

    #[test]
    fn escaped_json_decodes_to_the_same_value() {
        let value = json!({ "title": "<script>\u{85} $(x) `y` !z", "n": 1 });
        let typed = super::json(&value);
        assert!(!typed.contains('<'));
        assert_eq!(serde_json::from_str::<Value>(&typed).unwrap(), value);
    }

    #[test]
    fn bounded_and_fits_match_inbox_line_at_exact_boundaries() {
        let cases = [
            r#"{"id":"msg_1","n":12345678901234567890123}"#,
            "{\n  \"a\" : \"<$!`\\u0007\u{7f}\u{9b}é🚀\"\n}",
            "plain text with <$!` \"quotes\" \\slash\n\t\r\x08\x0c\x01\u{7f}\u{9b}é🚀",
            "          not json at all",
            "          {\"ok\":true}          ",
            "",
        ];
        for input in cases {
            let full = inbox_line(input);
            let exact = full.len();
            assert_eq!(
                inbox_line_bounded(input, exact),
                Some(full.clone()),
                "{input:?}"
            );
            assert!(inbox_line_fits(input, exact), "{input:?}");
            assert_eq!(inbox_line_bounded(input, exact - 1), None, "{input:?}");
            assert!(!inbox_line_fits(input, exact - 1), "{input:?}");
            assert_eq!(inbox_line_bounded(input, 0), None);
            assert!(!inbox_line_fits(input, 0));
            assert_eq!(inbox_line_bounded(input, INBOX_PREFIX.len() - 1), None);
            assert!(!inbox_line_fits(input, INBOX_PREFIX.len() - 1));
        }

        let huge_json = format!(r#"{{"id":"msg_1","blob":"{}"}}"#, "x".repeat(256 << 10));
        assert_eq!(inbox_line_bounded(&huge_json, 16 << 10), None);
        assert!(!inbox_line_fits(&huge_json, 16 << 10));
    }
}
