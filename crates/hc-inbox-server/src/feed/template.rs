//! A feed's `title_template`, `body_template` and `url_template`: minijinja templates that
//! render a message's fields from its item.

use std::collections::BTreeMap;

use anyhow::{Context as _, Result};
use hc_inbox_proto::json;
use minijinja::value::Serde;
use minijinja::{Environment, UndefinedBehavior};
use serde_json::value::RawValue;
use serde_json::{Map, Value};

use crate::config::FeedConfig;

pub(super) const TITLE: &str = "title";
pub(super) const BODY: &str = "body";
pub(super) const URL: &str = "url";

/// The templates a feed sets, compiled, each named after the field it renders.
#[derive(Debug, Clone)]
pub(super) struct Templates {
    env: Environment<'static>,
}

impl Templates {
    pub(super) fn new(config: &FeedConfig) -> Result<Self> {
        let mut env = Environment::new();
        // A field some items lack, and fields below it, render empty rather than fail.
        env.set_undefined_behavior(UndefinedBehavior::Chainable);
        for (name, source) in [
            (TITLE, &config.title_template),
            (BODY, &config.body_template),
            (URL, &config.url_template),
        ] {
            if let Some(source) = source {
                env.add_template_owned(name, source.clone())
                    .with_context(|| format!("{name}_template"))?;
            }
        }
        Ok(Self { env })
    }

    /// The field rendered from the item's `text`, whose top-level keys are variables and
    /// which is itself `item`. `None` when the feed has no such template or it fails on this
    /// item, so the caller falls back to what it would use without one.
    pub(super) fn render(&self, name: &str, text: &str, source: &str) -> Option<String> {
        let template = self.env.get_template(name).ok()?;
        let item = match serde_json::from_str::<&RawValue>(text.trim()) {
            Ok(raw) => exact(raw, 0),
            Err(_) => Value::String(text.to_string()),
        };
        let mut vars = match &item {
            Value::Object(map) => map.clone(),
            _ => Map::new(),
        };
        vars.insert("item".into(), item);
        template
            .render(Serde(vars))
            .inspect_err(|err| tracing::warn!("{source}: {name}_template failed: {err:#}"))
            .ok()
    }
}

/// How deep [`exact`] reads; deeper values are their compact JSON text.
const MAX_DEPTH: usize = 128;

/// `raw` as a value whose numbers are exact: a number that neither 64-bit integers nor
/// `f64` hold exactly becomes the string of its digits as written, so an id renders whole
/// rather than rounded.
fn exact(raw: &RawValue, depth: usize) -> Value {
    let text = raw.get().trim();
    if depth == MAX_DEPTH {
        return Value::String(json::compact(text));
    }
    let parsed = match text.as_bytes().first() {
        Some(b'{') => serde_json::from_str::<BTreeMap<String, &RawValue>>(text)
            .map(|map| {
                map.into_iter()
                    .map(|(key, value)| (key, exact(value, depth + 1)))
                    .collect()
            })
            .ok(),
        Some(b'[') => serde_json::from_str::<Vec<&RawValue>>(text)
            .map(|items| {
                items
                    .into_iter()
                    .map(|item| exact(item, depth + 1))
                    .collect()
            })
            .ok(),
        Some(b'-' | b'0'..=b'9') => Some(number(text)),
        _ => serde_json::from_str(text).ok(),
    };
    parsed.unwrap_or_else(|| Value::String(text.to_string()))
}

/// An integer that fits 64 bits as an integer; a number with a fraction or an exponent as
/// an `f64` when that is the same decimal value, so `1e3` and `1.0e3` are both 1000; any
/// other number (an integer beyond 64 bits, a float that rounds or underflows) as its text.
fn number(text: &str) -> Value {
    if let Ok(n) = text.parse::<i64>() {
        return n.into();
    }
    if let Ok(n) = text.parse::<u64>() {
        return n.into();
    }
    if text.contains(['.', 'e', 'E'])
        && let Ok(n) = text.parse::<f64>()
        && n.is_finite()
        && decimal(text).is_some_and(|value| decimal(&format!("{n:e}")) == Some(value))
    {
        return n.into();
    }
    Value::String(text.to_string())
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
        exact(serde_json::from_str(text).unwrap(), 0)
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
    }
}
