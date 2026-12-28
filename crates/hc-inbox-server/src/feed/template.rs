//! A feed's `title_template`, `body_template` and `url_template`: minijinja templates that
//! render a message's fields from its item, plus the single-pass JSON scanner shared with
//! pointer extraction.

use std::borrow::Cow;
use std::collections::BTreeMap;

use anyhow::{Context as _, Result};
use minijinja::{Environment, UndefinedBehavior};
use serde_json::Value;

use crate::config::FeedConfig;

pub(super) const TITLE: &str = "title";
pub(super) const BODY: &str = "body";
pub(super) const URL: &str = "url";

/// How deep exact parsing descends; deeper values become their compact JSON text.
const MAX_DEPTH: usize = 128;

/// The templates a feed sets, compiled, each named after the field it renders.
#[derive(Debug, Clone)]
pub(super) struct Templates {
    env: Environment<'static>,
    has_any: bool,
}

/// Per-item template variables parsed once and shared across `title`, `body` and `url` templates.
pub(super) struct TemplateContext {
    vars: minijinja::Value,
}

impl Templates {
    pub(super) fn new(config: &FeedConfig) -> Result<Self> {
        let mut env = Environment::new();
        // A field some items lack, and fields below it, render empty rather than fail.
        env.set_undefined_behavior(UndefinedBehavior::Chainable);
        let mut has_any = false;
        for (name, source) in [
            (TITLE, &config.title_template),
            (BODY, &config.body_template),
            (URL, &config.url_template),
        ] {
            if let Some(source) = source {
                env.add_template_owned(name, source.clone())
                    .with_context(|| format!("{name}_template"))?;
                has_any = true;
            }
        }
        Ok(Self { env, has_any })
    }

    /// Parses the item once into shared template variables when this feed has any template.
    pub(super) fn context(&self, text: &str, is_json: bool) -> Option<TemplateContext> {
        if !self.has_any {
            return None;
        }
        let vars = if is_json {
            parse_exact_context(text.trim()).unwrap_or_else(|| plain_text_context(text))
        } else {
            plain_text_context(text)
        };
        Some(TemplateContext { vars })
    }

    /// Renders `name` from the shared item context. `None` when the feed has no such template or
    /// it fails on this item, so the caller falls back to what it would use without one.
    pub(super) fn render(
        &self,
        name: &str,
        context: Option<&TemplateContext>,
        source: &str,
    ) -> Option<String> {
        let template = self.env.get_template(name).ok()?;
        let context = context?;
        template
            .render(context.vars.clone())
            .inspect_err(|err| tracing::warn!("{source}: {name}_template failed: {err:#}"))
            .ok()
    }
}

fn plain_text_context(text: &str) -> minijinja::Value {
    let mut vars = BTreeMap::new();
    vars.insert("item".to_string(), minijinja::Value::from(text));
    minijinja::Value::from(vars)
}

/// Validates `text` as JSON and returns the raw JSON slice at `pointer` in a single pass.
/// Returns `None` if `text` is not valid JSON or `pointer` is malformed, `Some(None)` if
/// valid JSON lacks `pointer`, and `Some(Some(slice))` when found.
pub(super) fn pointer_raw<'a>(text: &'a str, pointer: &str) -> Option<Option<&'a str>> {
    let mut parser = JsonParser::new(text);
    if pointer.is_empty() {
        let slice = parser.scan_raw_value(None)?;
        parser.expect_eof()?;
        return Some(Some(slice));
    }
    let rest = pointer.strip_prefix('/')?;
    let tokens: Vec<Cow<'_, str>> = rest.split('/').map(unescape_pointer_token).collect();
    let found = parser.find_pointer(&tokens)?;
    parser.expect_eof()?;
    Some(found)
}

fn unescape_pointer_token(token: &str) -> Cow<'_, str> {
    if token.contains('~') {
        Cow::Owned(token.replace("~1", "/").replace("~0", "~"))
    } else {
        Cow::Borrowed(token)
    }
}

fn parse_exact_context(text: &str) -> Option<minijinja::Value> {
    let mut parser = JsonParser::new(text);
    parser.skip_ws();
    if parser.peek() == Some(b'{') {
        let mut entries: BTreeMap<String, minijinja::Value> = parser.parse_object_entries(0)?;
        parser.expect_eof()?;
        let item = minijinja::Value::from(entries.clone());
        entries.insert("item".into(), item);
        Some(minijinja::Value::from(entries))
    } else {
        let item: minijinja::Value = parser.parse_value(0)?;
        parser.expect_eof()?;
        let mut entries = BTreeMap::new();
        entries.insert("item".to_string(), item);
        Some(minijinja::Value::from(entries))
    }
}

trait JsonBuilder: Sized {
    fn null() -> Self;
    fn bool(value: bool) -> Self;
    fn i64(value: i64) -> Self;
    fn u64(value: u64) -> Self;
    fn f64(value: f64) -> Self;
    fn string(value: String) -> Self;
    fn array(items: Vec<Self>) -> Self;
    fn object(entries: BTreeMap<String, Self>) -> Self;
}

impl JsonBuilder for minijinja::Value {
    fn null() -> Self {
        minijinja::Value::from(())
    }
    fn bool(value: bool) -> Self {
        minijinja::Value::from(value)
    }
    fn i64(value: i64) -> Self {
        minijinja::Value::from(value)
    }
    fn u64(value: u64) -> Self {
        minijinja::Value::from(value)
    }
    fn f64(value: f64) -> Self {
        minijinja::Value::from(value)
    }
    fn string(value: String) -> Self {
        minijinja::Value::from(value)
    }
    fn array(items: Vec<Self>) -> Self {
        minijinja::Value::from(items)
    }
    fn object(entries: BTreeMap<String, Self>) -> Self {
        minijinja::Value::from(entries)
    }
}

impl JsonBuilder for Value {
    fn null() -> Self {
        Value::Null
    }
    fn bool(value: bool) -> Self {
        Value::Bool(value)
    }
    fn i64(value: i64) -> Self {
        Value::from(value)
    }
    fn u64(value: u64) -> Self {
        Value::from(value)
    }
    fn f64(value: f64) -> Self {
        Value::from(value)
    }
    fn string(value: String) -> Self {
        Value::String(value)
    }
    fn array(items: Vec<Self>) -> Self {
        Value::Array(items)
    }
    fn object(entries: BTreeMap<String, Self>) -> Self {
        Value::Object(entries.into_iter().collect())
    }
}

#[derive(Clone, Copy)]
enum Container {
    Object,
    Array,
}

/// Single-pass RFC 8259 JSON parser/scanner.
struct JsonParser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len()
            && matches!(self.bytes[self.pos], b' ' | b'\t' | b'\n' | b'\r')
        {
            self.pos += 1;
        }
    }

    fn expect_eof(&mut self) -> Option<()> {
        self.skip_ws();
        (self.pos == self.bytes.len()).then_some(())
    }

    fn parse_value<B: JsonBuilder>(&mut self, depth: usize) -> Option<B> {
        self.skip_ws();
        if depth == MAX_DEPTH {
            let mut compact = String::new();
            self.scan_raw_value(Some(&mut compact))?;
            return Some(B::string(compact));
        }
        match self.peek()? {
            b'{' => self.parse_object_entries(depth).map(B::object),
            b'[' => self.parse_array(depth).map(B::array),
            b'"' => self.parse_string().map(B::string),
            b'-' | b'0'..=b'9' => Some(number(self.scan_number_token()?)),
            b't' => self.scan_literal("true").map(|_| B::bool(true)),
            b'f' => self.scan_literal("false").map(|_| B::bool(false)),
            b'n' => self.scan_literal("null").map(|_| B::null()),
            _ => None,
        }
    }

    fn parse_object_entries<B: JsonBuilder>(
        &mut self,
        depth: usize,
    ) -> Option<BTreeMap<String, B>> {
        if self.peek() != Some(b'{') {
            return None;
        }
        self.pos += 1;
        self.skip_ws();
        let mut entries = BTreeMap::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Some(entries);
        }
        loop {
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return None;
            }
            self.pos += 1;
            let value = self.parse_value(depth + 1)?;
            entries.insert(key, value);
            self.skip_ws();
            match self.peek()? {
                b',' => {
                    self.pos += 1;
                    self.skip_ws();
                }
                b'}' => {
                    self.pos += 1;
                    return Some(entries);
                }
                _ => return None,
            }
        }
    }

    fn parse_array<B: JsonBuilder>(&mut self, depth: usize) -> Option<Vec<B>> {
        if self.peek() != Some(b'[') {
            return None;
        }
        self.pos += 1;
        self.skip_ws();
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Some(items);
        }
        loop {
            items.push(self.parse_value(depth + 1)?);
            self.skip_ws();
            match self.peek()? {
                b',' => {
                    self.pos += 1;
                    self.skip_ws();
                }
                b']' => {
                    self.pos += 1;
                    return Some(items);
                }
                _ => return None,
            }
        }
    }

    fn find_pointer(&mut self, tokens: &[Cow<'_, str>]) -> Option<Option<&'a str>> {
        if tokens.is_empty() {
            return self.scan_raw_value(None).map(Some);
        }
        self.skip_ws();
        let (head, tail) = (&tokens[0], &tokens[1..]);
        match self.peek()? {
            b'{' => {
                self.pos += 1;
                self.skip_ws();
                if self.peek() == Some(b'}') {
                    self.pos += 1;
                    return Some(None);
                }
                let mut found = None;
                loop {
                    let (key_token, has_escape) = self.scan_string_token()?;
                    let matches_key = if has_escape {
                        serde_json::from_str::<String>(key_token)
                            .is_ok_and(|key| key == head.as_ref())
                    } else {
                        &key_token[1..key_token.len() - 1] == head.as_ref()
                    };
                    self.skip_ws();
                    if self.peek() != Some(b':') {
                        return None;
                    }
                    self.pos += 1;
                    if matches_key {
                        found = self.find_pointer(tail)?;
                    } else {
                        self.scan_raw_value(None)?;
                    }
                    self.skip_ws();
                    match self.peek()? {
                        b',' => {
                            self.pos += 1;
                            self.skip_ws();
                        }
                        b'}' => {
                            self.pos += 1;
                            return Some(found);
                        }
                        _ => return None,
                    }
                }
            }
            b'[' => {
                self.pos += 1;
                self.skip_ws();
                if self.peek() == Some(b']') {
                    self.pos += 1;
                    return Some(None);
                }
                let target = head.parse::<usize>().ok();
                let mut index = 0usize;
                let mut found = None;
                loop {
                    if target == Some(index) {
                        found = self.find_pointer(tail)?;
                    } else {
                        self.scan_raw_value(None)?;
                    }
                    index += 1;
                    self.skip_ws();
                    match self.peek()? {
                        b',' => {
                            self.pos += 1;
                            self.skip_ws();
                        }
                        b']' => {
                            self.pos += 1;
                            return Some(found);
                        }
                        _ => return None,
                    }
                }
            }
            _ => {
                self.scan_raw_value(None)?;
                Some(None)
            }
        }
    }

    /// Validates one JSON value iteratively (safe for arbitrary nesting depth) and optionally
    /// appends its compact JSON text to `out`.
    fn scan_raw_value(&mut self, mut out: Option<&mut String>) -> Option<&'a str> {
        self.skip_ws();
        let start = self.pos;
        let mut stack = Vec::new();
        loop {
            self.skip_ws();
            match self.peek()? {
                b'{' => {
                    self.pos += 1;
                    if let Some(buf) = out.as_deref_mut() {
                        buf.push('{');
                    }
                    self.skip_ws();
                    if self.peek() == Some(b'}') {
                        self.pos += 1;
                        if let Some(buf) = out.as_deref_mut() {
                            buf.push('}');
                        }
                    } else {
                        let key = self.validate_string_token()?;
                        if let Some(buf) = out.as_deref_mut() {
                            buf.push_str(key);
                        }
                        self.skip_ws();
                        if self.peek() != Some(b':') {
                            return None;
                        }
                        self.pos += 1;
                        if let Some(buf) = out.as_deref_mut() {
                            buf.push(':');
                        }
                        stack.push(Container::Object);
                        continue;
                    }
                }
                b'[' => {
                    self.pos += 1;
                    if let Some(buf) = out.as_deref_mut() {
                        buf.push('[');
                    }
                    self.skip_ws();
                    if self.peek() == Some(b']') {
                        self.pos += 1;
                        if let Some(buf) = out.as_deref_mut() {
                            buf.push(']');
                        }
                    } else {
                        stack.push(Container::Array);
                        continue;
                    }
                }
                b'"' => {
                    let token = self.validate_string_token()?;
                    if let Some(buf) = out.as_deref_mut() {
                        buf.push_str(token);
                    }
                }
                b'-' | b'0'..=b'9' => {
                    let token = self.scan_number_token()?;
                    if let Some(buf) = out.as_deref_mut() {
                        buf.push_str(token);
                    }
                }
                b't' => {
                    let token = self.scan_literal("true")?;
                    if let Some(buf) = out.as_deref_mut() {
                        buf.push_str(token);
                    }
                }
                b'f' => {
                    let token = self.scan_literal("false")?;
                    if let Some(buf) = out.as_deref_mut() {
                        buf.push_str(token);
                    }
                }
                b'n' => {
                    let token = self.scan_literal("null")?;
                    if let Some(buf) = out.as_deref_mut() {
                        buf.push_str(token);
                    }
                }
                _ => return None,
            }

            loop {
                let Some(&top) = stack.last() else {
                    return Some(&self.src[start..self.pos]);
                };
                self.skip_ws();
                match (top, self.peek()?) {
                    (Container::Object, b',') => {
                        self.pos += 1;
                        if let Some(buf) = out.as_deref_mut() {
                            buf.push(',');
                        }
                        self.skip_ws();
                        let key = self.validate_string_token()?;
                        if let Some(buf) = out.as_deref_mut() {
                            buf.push_str(key);
                        }
                        self.skip_ws();
                        if self.peek() != Some(b':') {
                            return None;
                        }
                        self.pos += 1;
                        if let Some(buf) = out.as_deref_mut() {
                            buf.push(':');
                        }
                        break;
                    }
                    (Container::Object, b'}') => {
                        self.pos += 1;
                        if let Some(buf) = out.as_deref_mut() {
                            buf.push('}');
                        }
                        stack.pop();
                    }
                    (Container::Array, b',') => {
                        self.pos += 1;
                        if let Some(buf) = out.as_deref_mut() {
                            buf.push(',');
                        }
                        break;
                    }
                    (Container::Array, b']') => {
                        self.pos += 1;
                        if let Some(buf) = out.as_deref_mut() {
                            buf.push(']');
                        }
                        stack.pop();
                    }
                    _ => return None,
                }
            }
        }
    }

    fn scan_string_token(&mut self) -> Option<(&'a str, bool)> {
        if self.peek() != Some(b'"') {
            return None;
        }
        let start = self.pos;
        self.pos += 1;
        let mut has_escape = false;
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b'"' => {
                    let end = self.pos;
                    self.pos += 1;
                    return Some((&self.src[start..=end], has_escape));
                }
                b'\\' => {
                    has_escape = true;
                    self.pos += 1;
                    match self.peek()? {
                        b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {
                            self.pos += 1;
                        }
                        b'u' => {
                            self.pos += 1;
                            let hex = self.bytes.get(self.pos..self.pos + 4)?;
                            if !hex.iter().all(u8::is_ascii_hexdigit) {
                                return None;
                            }
                            self.pos += 4;
                        }
                        _ => return None,
                    }
                }
                0x00..=0x1f => return None,
                _ => self.pos += 1,
            }
        }
        None
    }

    fn parse_string(&mut self) -> Option<String> {
        let (token, has_escape) = self.scan_string_token()?;
        if has_escape {
            Some(serde_json::from_str(token).unwrap_or_else(|_| token.to_owned()))
        } else {
            Some(token[1..token.len() - 1].to_owned())
        }
    }

    fn validate_string_token(&mut self) -> Option<&'a str> {
        self.scan_string_token().map(|(token, _)| token)
    }

    fn scan_number_token(&mut self) -> Option<&'a str> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek()? {
            b'0' => self.pos += 1,
            b'1'..=b'9' => {
                self.pos += 1;
                while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
                    self.pos += 1;
                }
            }
            _ => return None,
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            let frac_start = self.pos;
            while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
            if self.pos == frac_start {
                return None;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            let exp_start = self.pos;
            while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
            if self.pos == exp_start {
                return None;
            }
        }
        Some(&self.src[start..self.pos])
    }

    fn scan_literal(&mut self, lit: &'static str) -> Option<&'static str> {
        if self.bytes[self.pos..].starts_with(lit.as_bytes()) {
            self.pos += lit.len();
            Some(lit)
        } else {
            None
        }
    }
}

/// An integer that fits 64 bits as an integer; a number with a fraction or an exponent as
/// an `f64` when that is the same decimal value, so `1e3` and `1.0e3` are both 1000; any
/// other number (an integer beyond 64 bits, a float that rounds or underflows) as its text.
fn number<B: JsonBuilder>(text: &str) -> B {
    if let Ok(n) = text.parse::<i64>() {
        return B::i64(n);
    }
    if let Ok(n) = text.parse::<u64>() {
        return B::u64(n);
    }
    if text.contains(['.', 'e', 'E'])
        && let Ok(n) = text.parse::<f64>()
        && n.is_finite()
        && decimal(text).is_some_and(|value| decimal(&format!("{n:e}")) == Some(value))
    {
        return B::f64(n);
    }
    B::string(text.to_string())
}

/// A JSON number's decimal value as its sign, its digits without leading or trailing zeros,
/// and the power of ten of their last; zero is `(negative, "", 0)`.
fn decimal(text: &str) -> Option<(bool, String, i64)> {
    let (negative, text) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let (mantissa, exponent) = match text.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, exponent.parse::<i64>().ok()?),
        None => (text, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = format!("{whole}{fraction}");
    let trimmed = digits.trim_end_matches('0');
    let exponent = exponent
        .checked_sub(i64::try_from(fraction.len()).ok()?)?
        .checked_add(i64::try_from(digits.len() - trimmed.len()).ok()?)?;
    let trimmed = trimmed.trim_start_matches('0');
    if trimmed.is_empty() {
        return Some((negative, String::new(), 0));
    }
    Some((negative, trimmed.to_string(), exponent))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exact_text(text: &str) -> Value {
        let mut parser = JsonParser::new(text.trim());
        let value = parser.parse_value(0).unwrap();
        parser.expect_eof().unwrap();
        value
    }

    #[test]
    fn numbers_a_float_or_64_bits_cant_hold_keep_their_digits() {
        assert_eq!(
            exact_text(
                r#"{"a":[-3, 18446744073709551615, 1.5, 18446744073709551617, 1e400, 0.1000000000000000055511]}"#
            ),
            serde_json::json!({ "a": [
                -3, 18446744073709551615u64, 1.5, "18446744073709551617", "1e400",
                "0.1000000000000000055511"
            ]})
        );
        assert_eq!(
            exact_text(r#"[1.0e-400, 2.0e-400, 1e-400, 5e-324, 4.9e-324, 0.1, 1.10, -0.0]"#),
            serde_json::json!([
                "1.0e-400", "2.0e-400", "1e-400", 5e-324, "4.9e-324", 0.1, 1.1, -0.0
            ])
        );
        assert_eq!(
            exact_text(r#"[1e3, 1.0e3, 1E+3, 10.00e2, 2.5e-3]"#),
            serde_json::json!([1000.0, 1000.0, 1000.0, 1000.0, 0.0025])
        );
        assert_eq!(
            exact_text(r#"[true, null, "s"]"#),
            serde_json::json!([true, null, "s"])
        );
    }

    #[test]
    fn deep_values_become_their_text() {
        let depth = MAX_DEPTH + 10;
        let deep = format!("{}1{}", "[".repeat(depth), "]".repeat(depth));
        let mut value = &exact_text(&deep);
        for _ in 0..MAX_DEPTH {
            value = &value[0];
        }
        assert_eq!(
            value,
            &Value::String(format!("{}1{}", "[".repeat(10), "]".repeat(10)))
        );

        let spaced = format!(
            "{} {{ \"k\" : [ 1 , \"a b\" ] }} {}",
            "[".repeat(MAX_DEPTH),
            "]".repeat(MAX_DEPTH)
        );
        let mut value = &exact_text(&spaced);
        for _ in 0..MAX_DEPTH {
            value = &value[0];
        }
        assert_eq!(value, &Value::String(r#"{"k":[1,"a b"]}"#.into()));
    }

    #[test]
    fn invalid_json_is_rejected_even_past_max_depth() {
        let bad_deep = format!(
            "{}1,{}",
            "[".repeat(MAX_DEPTH + 5),
            "]".repeat(MAX_DEPTH + 5)
        );
        assert!(parse_exact_context(&bad_deep).is_none());
        for bad in [
            "",
            "{",
            "[1,]",
            r#"{"a":1,}"#,
            r#"{"a":01}"#,
            r#"{"a":1.}"#,
            r#"{"a":1e}"#,
            r#"{"a":1} trailing"#,
            "\"raw\nnewline\"",
            r#""\a""#,
            r#""\u123""#,
            r#""\uGGGG""#,
        ] {
            assert!(parse_exact_context(bad).is_none(), "{bad:?}");
            assert!(pointer_raw(bad, "/a").is_none(), "{bad:?}");
        }
    }

    #[test]
    fn unpaired_surrogate_in_unrelated_field_does_not_break_templates_or_pointers() {
        let text = r#"{"\ud83d":"bad-key","id":"m1","a":"T","b":"cut \ud83d"}"#;
        assert_eq!(pointer_raw(text, "/id"), Some(Some(r#""m1""#)));
        assert_eq!(pointer_raw(text, "/a"), Some(Some(r#""T""#)));
        assert_eq!(
            exact_text(text),
            serde_json::json!({
                r#""\ud83d""#: "bad-key",
                "id": "m1",
                "a": "T",
                "b": r#""cut \ud83d""#,
            })
        );

        let config: FeedConfig = toml::from_str(
            r#"
            name = "hooks"
            url = "http://127.0.0.1:1"
            transport = "raw"
            title_template = "{{ a }}"
            url_template = "https://x.example/{{ id }}"
            "#,
        )
        .unwrap();
        let templates = Templates::new(&config).unwrap();
        let ctx = templates.context(text, true);
        assert_eq!(
            templates
                .render(TITLE, ctx.as_ref(), "feed:hooks")
                .as_deref(),
            Some("T")
        );
        assert_eq!(
            templates.render(URL, ctx.as_ref(), "feed:hooks").as_deref(),
            Some("https://x.example/m1")
        );
    }

    #[test]
    fn shared_context_exposes_top_level_keys_and_whole_item_including_item_key() {
        let config: FeedConfig = toml::from_str(
            r#"
            name = "hooks"
            url = "http://127.0.0.1:1"
            transport = "raw"
            title_template = "{{ id }}:{{ item.item }}"
            body_template = "{{ a.b }}-{{ n }}-{{ item.id }}"
            url_template = "https://x.example/{{ big }}"
            "#,
        )
        .unwrap();
        let templates = Templates::new(&config).unwrap();
        let text = r#"{"id":18446744073709551617,"item":"inner","a":{"b":"ok"},"n":1e3,"big":18446744073709551615}"#;
        let ctx = templates.context(text, true);
        assert_eq!(
            templates
                .render(TITLE, ctx.as_ref(), "feed:hooks")
                .as_deref(),
            Some("18446744073709551617:inner")
        );
        assert_eq!(
            templates
                .render(BODY, ctx.as_ref(), "feed:hooks")
                .as_deref(),
            Some("ok-1000.0-18446744073709551617")
        );
        assert_eq!(
            templates.render(URL, ctx.as_ref(), "feed:hooks").as_deref(),
            Some("https://x.example/18446744073709551615")
        );
    }
}
