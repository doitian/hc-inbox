use hc_inbox_proto::{Payload, PublishRequest, json};
use serde_json::Value;

use super::template::{BODY, TITLE, TemplateContext, URL, pointer_raw};
use super::{Feed, Item};
use crate::config::TitleLines;

/// The message for `item`, and its id from the feed's `id` pointer. The payload keeps the
/// item's exact JSON text; text that isn't JSON becomes a JSON string.
pub(super) fn publish_request(feed: &Feed, item: &Item) -> (PublishRequest, Option<String>) {
    let trimmed = item.text.trim();
    let (is_json, payload) = parse_payload(&item.text, trimmed);
    let context = feed.templates.context(&item.text, is_json);
    let id = feed
        .id
        .as_deref()
        .and_then(|pointer| pointer_text_known(&item.text, trimmed, is_json, pointer))
        .filter(|id| !id.is_empty());
    let source = feed.source();
    let request = PublishRequest {
        title: title(
            feed,
            &item.text,
            trimmed,
            is_json,
            context.as_ref(),
            &source,
        ),
        body: feed
            .templates
            .render(BODY, context.as_ref(), &source)
            .unwrap_or_else(|| pick_body(&item.text, trimmed, is_json, feed.body.as_deref())),
        url: feed
            .templates
            .render(URL, context.as_ref(), &source)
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
    let (_, payload) = parse_payload(&item.text, item.text.trim());
    PublishRequest {
        title: feed.source(),
        body: item.text.clone(),
        source: Some(feed.source()),
        payload: Some(payload),
        ..Default::default()
    }
}

fn parse_payload(text: &str, trimmed: &str) -> (bool, Payload) {
    if let Ok(payload) = Payload::from_json(trimmed) {
        return (true, payload);
    }
    let payload = Payload::from_value(&Value::String(text.to_string()));
    (false, payload)
}

/// The value at the JSON pointer in `text`, read from the text itself so numbers keep every
/// digit: a string unescaped, anything else as written without whitespace between tokens.
/// Text that isn't JSON is itself the value at the empty pointer.
pub(super) fn pointer_text(text: &str, pointer: &str) -> Option<String> {
    let trimmed = text.trim();
    match pointer_raw(trimmed, pointer) {
        Some(Some(raw)) => raw_to_text(raw),
        Some(None) => None,
        None => pointer.is_empty().then(|| text.to_string()),
    }
}

fn pointer_text_known(text: &str, trimmed: &str, is_json: bool, pointer: &str) -> Option<String> {
    if !is_json {
        return pointer.is_empty().then(|| text.to_string());
    }
    if pointer.is_empty() {
        return raw_to_text(trimmed);
    }
    let raw = pointer_raw(trimmed, pointer)??;
    raw_to_text(raw)
}

fn raw_to_text(raw: &str) -> Option<String> {
    let raw = raw.trim();
    match raw.as_bytes().first()? {
        b'"' => serde_json::from_str(raw).ok(),
        _ => Some(json::compact(raw)),
    }
}

/// The title the template renders, else the value the `title` pointer picks, else the whole
/// item on one line, cut to its lines as `title_lines` says; the source when that is blank,
/// since a message needs a title. A pointer is read from the item's text, so numbers keep
/// every digit.
fn title(
    feed: &Feed,
    text: &str,
    trimmed: &str,
    is_json: bool,
    context: Option<&TemplateContext>,
    source: &str,
) -> String {
    let title = feed
        .templates
        .render(TITLE, context, source)
        .or_else(|| {
            feed.title
                .as_deref()
                .and_then(|pointer| pointer_text_known(text, trimmed, is_json, pointer))
        })
        .or_else(|| pointer_text_known(text, trimmed, is_json, ""))
        .unwrap_or_default();
    let title = one_line(&title, feed.title_lines);
    if title.is_empty() {
        source.to_string()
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
/// pretty-printed with string escapes decoded (falling back to raw pretty-printing when
/// `serde_json::Value` cannot represent the slice, such as numbers beyond `f64`).
fn pick_body(text: &str, trimmed: &str, is_json: bool, pointer: Option<&str>) -> String {
    if !is_json {
        return text.to_string();
    }
    let raw = pointer
        .and_then(|pointer| pointer_raw(trimmed, pointer).flatten())
        .unwrap_or(trimmed);
    if raw.starts_with('"')
        && let Ok(unescaped) = serde_json::from_str::<String>(raw)
    {
        return unescaped;
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(value) => serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string()),
        Err(_) => json::pretty(raw),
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
        assert_eq!(
            pointer_text(r#"{"k":1,"k":2}"#, "/k").as_deref(),
            Some("2"),
            "duplicate keys keep the last occurrence"
        );
        assert_eq!(
            pointer_text(r#"{"a\u0041":18446744073709551617}"#, "/aA").as_deref(),
            Some("18446744073709551617")
        );
        assert_eq!(pointer_text(r#"{"a":1} trailing"#, "/a"), None);
    }

    #[test]
    fn large_numbers_and_deep_nesting_work_across_templates_pointers_and_body() {
        let hooks = feed(
            "id = \"/id\"\n\
             title_template = \"id={{ id }} deep={{ deep }}\"\n\
             url_template = \"https://x.example/{{ id }}/{{ huge }}\"",
        );
        let text = r#"{"id":18446744073709551617,"huge":1e400,"deep":"ok"}"#;
        let (req, id) = request(&hooks, text);
        assert_eq!(id.as_deref(), Some("18446744073709551617"));
        assert_eq!(req.title, "id=18446744073709551617 deep=ok");
        assert_eq!(
            req.url.as_deref(),
            Some("https://x.example/18446744073709551617/1e400")
        );
        assert!(req.body.contains("18446744073709551617"), "{}", req.body);
        assert!(req.body.contains("1e400"), "{}", req.body);
        assert_eq!(req.payload.unwrap().get(), text);

        let depth = 140;
        let deep = format!(
            "{{\"id\":18446744073709551617,\"nested\":{}1{}}}",
            "[".repeat(depth),
            "]".repeat(depth)
        );
        let deep_feed = feed("id = \"/id\"\ntitle_template = \"{{ id }}\"");
        let (req, id) = request(&deep_feed, &deep);
        assert_eq!(id.as_deref(), Some("18446744073709551617"));
        assert_eq!(req.title, "18446744073709551617");
        assert_eq!(req.payload.unwrap().get(), deep);
    }

    #[test]
    fn unpaired_surrogate_in_unrelated_field_keeps_id_title_and_templates() {
        let text = r#"{"id":"m1","a":"T","b":"cut \ud83d"}"#;

        let pointers = feed("id = \"/id\"\ntitle = \"/a\"");
        let (req, id) = request(&pointers, text);
        assert_eq!(id.as_deref(), Some("m1"));
        assert_eq!(req.title, "T");

        let templated = feed(
            "id = \"/id\"\n\
             title_template = \"{{ a }}\"\n\
             url_template = \"https://x.example/{{ id }}\"",
        );
        let (req, id) = request(&templated, text);
        assert_eq!(id.as_deref(), Some("m1"));
        assert_eq!(req.title, "T");
        assert_eq!(req.url.as_deref(), Some("https://x.example/m1"));

        assert_eq!(pointer_text(text, "/a").as_deref(), Some("T"));
        assert_eq!(pointer_text(text, "/b"), None);
    }

    #[test]
    fn pretty_printed_object_body_decodes_unicode_and_slash_escapes() {
        let text = r#"{"id":"m1","a":"T","c":"\u4e2d\u6587 https:\/\/x.example","nested":{"link":"https:\/\/y.example\/\u4e2d"}}"#;
        let default_body = feed("title = \"/a\"");
        let (req, _) = request(&default_body, text);
        assert!(
            req.body.contains(r#""c": "中文 https://x.example""#),
            "{}",
            req.body
        );

        let pointed = feed("title = \"/a\"\nbody = \"/nested\"");
        let (req, _) = request(&pointed, text);
        assert_eq!(req.body, "{\n  \"link\": \"https://y.example/中\"\n}");
    }
}
