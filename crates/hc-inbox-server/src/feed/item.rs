use std::collections::HashMap;

use hc_inbox_proto::{Payload, PublishRequest, json};
use serde_json::Value;
use serde_json::value::RawValue;

use super::template::{BODY, TITLE, URL};
use super::{Feed, Item};
use crate::config::TitleLines;

/// The message for `item`, and its id from the feed's `id` pointer. The payload keeps the
/// item's exact JSON text; text that isn't JSON becomes a JSON string.
pub(super) fn publish_request(feed: &Feed, item: &Item) -> (PublishRequest, Option<String>) {
    let (value, payload) = parse(&item.text);
    let id = feed
        .id
        .as_deref()
        .and_then(|pointer| pointer_text(&item.text, pointer))
        .filter(|id| !id.is_empty());
    let source = feed.source();
    let request = PublishRequest {
        title: title(feed, &item.text),
        body: feed
            .templates
            .render(BODY, &item.text, &source)
            .unwrap_or_else(|| pick(feed.body.as_deref(), &value)),
        url: feed
            .templates
            .render(URL, &item.text, &source)
            .and_then(|url| web_link(&url)),
        source: Some(source),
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
        _ => Some(json::compact(raw)),
    }
}

/// The title the template renders, else the value the `title` pointer picks, else the whole
/// item on one line, cut to its lines as `title_lines` says; the source when that is blank,
/// since a message needs a title. A pointer is read from the item's text, so numbers keep
/// every digit.
fn title(feed: &Feed, text: &str) -> String {
    let title = feed
        .templates
        .render(TITLE, text, &feed.source())
        .or_else(|| {
            feed.title
                .as_deref()
                .and_then(|pointer| pointer_text(text, pointer))
        })
        .or_else(|| pointer_text(text, ""))
        .unwrap_or_default();
    let title = one_line(&title, feed.title_lines);
    if title.is_empty() {
        feed.source()
    } else {
        title
    }
}

fn one_line(text: &str, keep: TitleLines) -> String {
    let mut lines = text
        .split(['\n', '\r'])
        .map(str::trim)
        .filter(|line| !line.is_empty());
    match keep {
        TitleLines::First => lines.next().unwrap_or_default().to_string(),
        TitleLines::Join => lines.collect::<Vec<_>>().join(" "),
    }
}

/// `text` as a URL, escaped where it must be so it reads as one link, when it is an `http`
/// or `https` URL: an item is untrusted, and the link is meant to be opened.
fn web_link(text: &str) -> Option<String> {
    let url = url::Url::parse(text.trim()).ok()?;
    matches!(url.scheme(), "http" | "https").then(|| url.into())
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
    fn title_defaults_to_the_item_on_one_line_and_body_pretty_printed() {
        let feed = feed("title = \"/missing\"");
        let (request, id) = request(&feed, r#"{"a": [1, 18446744073709551617]}"#);
        assert_eq!(request.title, r#"{"a":[1,18446744073709551617]}"#);
        assert_eq!(request.body.lines().next(), Some("{"));
        assert_eq!(request.url, None);
        assert_eq!(id, None);
    }

    #[test]
    fn a_title_keeps_its_first_line_unless_told_to_join_them() {
        let text = r#"{"t":"\n  Deploy failed  \r\n\nat step 3\rretrying"}"#;
        assert_eq!(
            request(&feed("title = \"/t\""), text).0.title,
            "Deploy failed"
        );
        let join = feed("title = \"/t\"\ntitle_lines = \"join\"");
        assert_eq!(
            request(&join, text).0.title,
            "Deploy failed at step 3 retrying"
        );
    }

    #[test]
    fn text_that_isnt_json_becomes_a_string() {
        let feed = feed("");
        let (request, _) = request(&feed, "deploy failed\nat step 3");
        assert_eq!(request.title, "deploy failed");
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

    const SLACK: &str = r#"{
        "type": "slack.message",
        "event_id": "Ev0EXAMPLE1",
        "team": "T0EXAMPLE",
        "channel": "C0EXAMPLE1",
        "channel_type": "channel",
        "user": "U0EXAMPLE1",
        "text": "Scaling is complete. Everything is ready.\n\n*Workers*:\n• api: 10/30 (was 3/6)\n• Nodes: 8 → 13 :white_check_mark:\n\nMonitoring starts at 13:15. *Sent using* <@U0EXAMPLE2>",
        "ts": "1797652982.445259",
        "thread_ts": "1797560619.436389",
        "reason": "thread",
        "via_gateway": false,
        "app_id": "A0EXAMPLE1"
    }"#;

    const SLACK_URL: &str = "url_template = \"{% if channel and ts %}https://example.slack.com/archives/{{ channel }}/p{{ ts | replace('.', '') }}{% if thread_ts %}?thread_ts={{ thread_ts }}&cid={{ channel }}{% endif %}{% endif %}\"";

    #[test]
    fn templates_render_a_slack_message_link() {
        let feed = feed(&format!("title = \"/text\"\nbody = \"/text\"\n{SLACK_URL}"));
        let (slack, _) = request(&feed, SLACK);
        assert_eq!(slack.title, "Scaling is complete. Everything is ready.");
        assert!(slack.body.starts_with("Scaling is complete."));
        assert!(slack.body.ends_with("<@U0EXAMPLE2>"));
        assert_eq!(
            slack.url.as_deref(),
            Some(
                "https://example.slack.com/archives/C0EXAMPLE1/p1797652982445259?thread_ts=1797560619.436389&cid=C0EXAMPLE1"
            )
        );

        let top_level = r#"{"channel":"C1","ts":"1.2","text":"hi"}"#;
        assert_eq!(
            request(&feed, top_level).0.url.as_deref(),
            Some("https://example.slack.com/archives/C1/p12")
        );
        assert_eq!(request(&feed, "{}").0.url, None);
        assert_eq!(request(&feed, r#"{"channel":"C1"}"#).0.url, None);
    }

    #[test]
    fn templates_render_the_title_and_body() {
        let feed = feed(
            "title_template = \"[{{ repo.name }}] {{ item.title | upper }}\"\n\
             body_template = \"{% for c in commits %}- {{ c }}\\n{% endfor %}{{ missing.deeper }}\"",
        );
        let (request, _) = request(
            &feed,
            r#"{"repo":{"name":"inbox"},"title":"fix\nlogin","commits":["a","b"]}"#,
        );
        assert_eq!(request.title, "[inbox] FIX");
        assert_eq!(request.body, "- a\n- b\n");
    }

    #[test]
    fn a_failing_template_falls_back_and_a_bad_one_is_refused() {
        let feed = feed(
            "title_template = \"{{ n + 'x' }}\"\nbody_template = \"{{ n + 'x' }}\"\nurl_template = \"{{ n + 'x' }}\"",
        );
        let (request, _) = request(&feed, r#"{"n":1}"#);
        assert_eq!(request.title, r#"{"n":1}"#);
        assert_eq!(request.body, "{\n  \"n\": 1\n}");
        assert_eq!(request.url, None);

        let config: FeedConfig = toml::from_str(
            "name = \"hooks\"\nurl = \"http://127.0.0.1:1\"\ntransport = \"raw\"\nurl_template = \"{{ x\"",
        )
        .unwrap();
        assert!(Feed::new(&config).is_err());
    }

    #[test]
    fn a_url_keeps_every_digit_of_a_large_id() {
        let feed = feed("url_template = \"https://x.example/items/{{ id }}?n={{ n }}\"");
        let url = |text: &str| request(&feed, text).0.url.unwrap();
        assert_eq!(
            url(r#"{"id":18446744073709551616,"n":1}"#),
            "https://x.example/items/18446744073709551616?n=1"
        );
        assert_eq!(
            url(r#"{"id":18446744073709551617,"n":1}"#),
            "https://x.example/items/18446744073709551617?n=1"
        );
        assert_ne!(
            url(r#"{"id":1.0e-400,"n":1}"#),
            url(r#"{"id":2.0e-400,"n":1}"#)
        );
        assert_eq!(url(r#"{"id":1,"n":1.0e3}"#), url(r#"{"id":1,"n":1e3}"#),);
    }

    #[test]
    fn a_url_must_be_http() {
        let feed = feed("url_template = \"{{ link }}\"");
        let url = |link: &str| request(&feed, &format!(r#"{{"link":"{link}"}}"#)).0.url;
        assert_eq!(
            url(" https://x.example/a "),
            Some("https://x.example/a".into())
        );
        assert_eq!(url("http://x.example"), Some("http://x.example/".into()));
        assert_eq!(
            url("https://example.org/releases/June notes?q=a b"),
            Some("https://example.org/releases/June%20notes?q=a%20b".into())
        );
        assert_eq!(url("javascript:alert(1)"), None);
        assert_eq!(url("file:///etc/passwd"), None);
        assert_eq!(url("not a url"), None);
        assert_eq!(url(""), None);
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
