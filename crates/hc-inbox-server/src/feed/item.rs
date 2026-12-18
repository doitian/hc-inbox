use hc_inbox_proto::{Payload, PublishRequest};
use serde_json::Value;

use super::{Feed, Item};

/// Titles taken from the item itself are cut to this many characters.
const MAX_TITLE: usize = 200;

/// The message for `item`, and its id from the feed's `id` pointer. The payload keeps the
/// item's exact JSON text; text that isn't JSON becomes a JSON string.
pub(super) fn publish_request(feed: &Feed, item: &Item) -> (PublishRequest, Option<String>) {
    let (value, payload) = parse(&item.text);
    let id = feed
        .id
        .as_deref()
        .and_then(|pointer| value.pointer(pointer))
        .map(scalar)
        .filter(|id| !id.is_empty());
    let request = PublishRequest {
        title: title(feed, &value),
        body: body(feed, &value),
        source: Some(feed.source()),
        payload: Some(payload),
        labels: item.labels.clone(),
        ..Default::default()
    };
    (request, id)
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

/// A string as it is; anything else as compact JSON.
pub(super) fn scalar(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn title(feed: &Feed, item: &Value) -> String {
    feed.title
        .as_deref()
        .and_then(|pointer| item.pointer(pointer))
        .map(one_line)
        .filter(|title| !title.is_empty())
        .or_else(|| Some(one_line(item)).filter(|title| !title.is_empty()))
        .unwrap_or_else(|| feed.source())
}

fn body(feed: &Feed, item: &Value) -> String {
    let value = feed
        .body
        .as_deref()
        .and_then(|pointer| item.pointer(pointer))
        .unwrap_or(item);
    match value {
        Value::String(text) => text.clone(),
        other => serde_json::to_string_pretty(other).unwrap_or_else(|_| other.to_string()),
    }
}

/// The first non-blank line of a string, or compact JSON, cut to [`MAX_TITLE`] characters.
fn one_line(value: &Value) -> String {
    let text = match value {
        Value::String(text) => text
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or_default()
            .to_string(),
        other => other.to_string(),
    };
    match text.char_indices().nth(MAX_TITLE) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text,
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
        let text = r#" {"delivery":42,"pr":{"title":"Fix login\nmore","body":"details"},"n":18446744073709551617} "#;
        let (request, id) = request(&feed, text);
        assert_eq!(request.title, "Fix login");
        assert_eq!(request.body, "details");
        assert_eq!(request.source.as_deref(), Some("feed:hooks"));
        assert_eq!(request.payload.unwrap().get(), text.trim());
        assert_eq!(id.as_deref(), Some("42"));
    }

    #[test]
    fn defaults_use_the_whole_item() {
        let feed = feed("title = \"/missing\"");
        let (request, id) = request(&feed, r#"{"a":[1,2]}"#);
        assert_eq!(request.title, r#"{"a":[1,2]}"#);
        assert_eq!(request.body, "{\n  \"a\": [\n    1,\n    2\n  ]\n}");
        assert_eq!(id, None);
    }

    #[test]
    fn text_that_isnt_json_becomes_a_string() {
        let feed = feed("");
        let (request, _) = request(&feed, "\n  deploy failed\nat step 3");
        assert_eq!(request.title, "deploy failed");
        assert_eq!(request.body, "\n  deploy failed\nat step 3");
        assert_eq!(
            request.payload.unwrap().get(),
            r#""\n  deploy failed\nat step 3""#
        );
    }

    #[test]
    fn an_empty_title_falls_back_to_the_source() {
        let feed = feed("title = \"/t\"");
        assert_eq!(request(&feed, r#"{"t":" "}"#).0.title, r#"{"t":" "}"#);
        assert_eq!(request(&feed, "\"\"").0.title, "feed:hooks");
    }

    #[test]
    fn long_titles_are_cut_on_a_character() {
        let feed = feed("");
        let title = request(&feed, &"é".repeat(MAX_TITLE + 5)).0.title;
        assert_eq!(title.chars().count(), MAX_TITLE + 1);
        assert!(title.ends_with('…'));
    }
}
