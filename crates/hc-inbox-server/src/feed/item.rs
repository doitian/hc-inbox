use std::collections::HashMap;

use hc_inbox_proto::{Payload, PublishRequest};
use serde_json::Value;
use serde_json::value::RawValue;

use super::{Feed, Item};

/// The message for `item`, and its id from the feed's `id` pointer. The payload keeps the
/// item's exact JSON text; text that isn't JSON becomes a JSON string.
pub(super) fn publish_request(feed: &Feed, item: &Item) -> (PublishRequest, Option<String>) {
    let (value, payload) = parse(&item.text);
    let id = feed
        .id
        .as_deref()
        .and_then(|pointer| pointer_text(&item.text, pointer))
        .filter(|id| !id.is_empty());
    let request = PublishRequest {
        title: title(feed, &value),
        body: pick(feed.body.as_deref(), &value),
        source: Some(feed.source()),
        payload: Some(payload),
        labels: item.labels.clone(),
        ..Default::default()
    };
    (request, id)
}

/// The message for an item the store refused as built: the source as its title and the
/// item's text as its body, which the store always accepts.
pub(super) fn fallback_request(feed: &Feed, item: &Item) -> PublishRequest {
    let (_, payload) = parse(&item.text);
    PublishRequest {
        title: feed.source(),
        body: item.text.clone(),
        source: Some(feed.source()),
        payload: Some(payload),
        ..Default::default()
    }
}

pub(super) fn parse(text: &str) -> (Value, Payload) {
    let trimmed = text.trim();
    if let Ok(value) = serde_json::from_str::<Value>(trimmed)
        && let Ok(payload) = Payload::from_json(trimmed)
    {
        return (value, payload);
    }
    let value = Value::String(text.to_string());
    let payload = Payload::from_value(&value);
    (value, payload)
}

/// The value at the JSON pointer in `text`, read from the text itself so numbers keep every
/// digit: a string unescaped, anything else as written without whitespace between tokens.
/// Text that isn't JSON is itself the value at the empty pointer.
pub(super) fn pointer_text(text: &str, pointer: &str) -> Option<String> {
    let Ok(mut raw) = serde_json::from_str::<&RawValue>(text.trim()) else {
        return pointer.is_empty().then(|| text.to_string());
    };
    if !pointer.is_empty() {
        for token in pointer.strip_prefix('/')?.split('/') {
            let token = token.replace("~1", "/").replace("~0", "~");
            raw = match raw.get().as_bytes().first()? {
                b'{' => {
                    let object: HashMap<String, &RawValue> =
                        serde_json::from_str(raw.get()).ok()?;
                    object.get(&token).copied()?
                }
                b'[' => {
                    let array: Vec<&RawValue> = serde_json::from_str(raw.get()).ok()?;
                    array.get(token.parse::<usize>().ok()?).copied()?
                }
                _ => return None,
            };
        }
    }
    let raw = raw.get().trim();
    match raw.as_bytes().first()? {
        b'"' => serde_json::from_str(raw).ok(),
        _ => Some(compact(raw)),
    }
}

/// Valid JSON text without the whitespace between tokens, numbers kept as written.
fn compact(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    let mut in_string = false;
    let mut escaped = false;
    for c in json.chars() {
        if in_string {
            match (escaped, c) {
                (true, _) => escaped = false,
                (false, '\\') => escaped = true,
                (false, '"') => in_string = false,
                _ => {}
            }
        } else if c == '"' {
            in_string = true;
        } else if c.is_ascii_whitespace() {
            continue;
        }
        out.push(c);
    }
    out
}

/// The title the `title` pointer picks, else the whole item; the source when that is blank,
/// since a message needs a title.
fn title(feed: &Feed, item: &Value) -> String {
    let title = pick(feed.title.as_deref(), item);
    if title.trim().is_empty() {
        feed.source()
    } else {
        title
    }
}

/// The value at `pointer`, else the whole item: a string as it is, anything else
/// pretty-printed.
fn pick(pointer: Option<&str>, item: &Value) -> String {
    let value = pointer
        .and_then(|pointer| item.pointer(pointer))
        .unwrap_or(item);
    match value {
        Value::String(text) => text.clone(),
        other => serde_json::to_string_pretty(other).unwrap_or_else(|_| other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::FeedConfig;

    fn feed(extra: &str) -> Feed {
        let config: FeedConfig = toml::from_str(&format!(
            "name = \"hooks\"\nurl = \"http://127.0.0.1:1\"\ntransport = \"raw\"\n{extra}"
        ))
        .unwrap();
        Feed::new(&config).unwrap()
    }

    fn request(feed: &Feed, text: &str) -> (PublishRequest, Option<String>) {
        publish_request(
            feed,
            &Item {
                text: text.into(),
                ..Default::default()
            },
        )
    }

    #[test]
    fn pointers_pick_the_title_body_and_id() {
        let feed = feed("title = \"/pr/title\"\nbody = \"/pr/body\"\nid = \"/delivery\"");
        let text = r#" {"delivery":42,"pr":{"title":"Fix login","body":"details"},"n":18446744073709551617} "#;
        let (request, id) = request(&feed, text);
        assert_eq!(request.title, "Fix login");
        assert_eq!(request.body, "details");
        assert_eq!(request.source.as_deref(), Some("feed:hooks"));
        assert_eq!(request.payload.unwrap().get(), text.trim());
        assert_eq!(id.as_deref(), Some("42"));
    }

    #[test]
    fn title_and_body_default_to_the_whole_item_pretty_printed() {
        let feed = feed("title = \"/missing\"");
        let (request, id) = request(&feed, r#"{"a":[1,2]}"#);
        let pretty = "{\n  \"a\": [\n    1,\n    2\n  ]\n}";
        assert_eq!(request.title, pretty);
        assert_eq!(request.body, pretty);
        assert_eq!(id, None);
    }

    #[test]
    fn text_that_isnt_json_becomes_a_string() {
        let feed = feed("");
        let (request, _) = request(&feed, "deploy failed\nat step 3");
        assert_eq!(request.title, "deploy failed\nat step 3");
        assert_eq!(request.body, "deploy failed\nat step 3");
        assert_eq!(
            request.payload.unwrap().get(),
            r#""deploy failed\nat step 3""#
        );
    }

    #[test]
    fn a_blank_title_falls_back_to_the_source() {
        let feed = feed("title = \"/t\"");
        assert_eq!(request(&feed, r#"{"t":" "}"#).0.title, "feed:hooks");
        assert_eq!(request(&feed, "\"\"").0.title, "feed:hooks");
    }

    #[test]
    fn adjacent_large_ids_stay_distinct() {
        let feed = feed("id = \"/id\"");
        let first = request(&feed, r#"{"id":18446744073709551616}"#).1;
        let second = request(&feed, r#"{"id":18446744073709551617}"#).1;
        assert_eq!(first.as_deref(), Some("18446744073709551616"));
        assert_eq!(second.as_deref(), Some("18446744073709551617"));
    }

    #[test]
    fn adjacent_large_numbers_inside_composite_ids_stay_distinct() {
        let feed = feed("id = \"/id\"");
        let first = request(&feed, r#"{"id":[18446744073709551616]}"#).1;
        let second = request(&feed, r#"{"id":[18446744073709551617]}"#).1;
        assert_eq!(first.as_deref(), Some("[18446744073709551616]"));
        assert_eq!(second.as_deref(), Some("[18446744073709551617]"));
    }

    #[test]
    fn pointer_text_walks_objects_and_arrays() {
        let text = r#"{"a/b":{"c~d":[1, {"e":"x\u0041"}]},"n":1.10,"o":{ "k" : 1 }}"#;
        assert_eq!(pointer_text(text, "/a~1b/c~0d/1/e").as_deref(), Some("xA"));
        assert_eq!(pointer_text(text, "/n").as_deref(), Some("1.10"));
        assert_eq!(pointer_text(text, "/o").as_deref(), Some(r#"{"k":1}"#));
        let spaced = r#"{"o": { "s" : "a \" b\\", "n" : [ 1.0e400 , 2 ] }}"#;
        assert_eq!(
            pointer_text(spaced, "/o").as_deref(),
            Some(r#"{"s":"a \" b\\","n":[1.0e400,2]}"#)
        );
        assert_eq!(pointer_text(text, "/a~1b/c~0d/9"), None);
        assert_eq!(pointer_text(text, "/missing"), None);
        assert_eq!(pointer_text("not json", "/x"), None);
        assert_eq!(pointer_text("not json", "").as_deref(), Some("not json"));
    }
}
