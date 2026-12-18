//! Streaming HTTP feeds: SSE (resumed with `Last-Event-ID`), NDJSON (resumed with
//! `?after=<cursor>` when `cursor_field` is set) and raw lines or chunks.

use std::collections::VecDeque;

use anyhow::{Result, bail};
use bytes::Bytes;
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;
use hc_inbox_proto::sse::SseParser;
use reqwest::header::{ACCEPT, HeaderValue};
use url::Url;

use super::item::pointer_text;
use super::{Feed, Item, Kind, MAX_ITEM};
use crate::config::Split;

pub(super) struct Connection {
    body: BoxStream<'static, reqwest::Result<Bytes>>,
    framing: Framing,
    ready: VecDeque<Item>,
    /// The body ended; a last line without a newline has been taken.
    ended: bool,
}

enum Framing {
    Sse(SseParser),
    Ndjson {
        lines: Lines,
        cursor: Option<String>,
        has_id: bool,
    },
    Lines(Lines),
    Chunks,
}

impl Connection {
    pub(super) async fn open(
        feed: &Feed,
        client: &reqwest::Client,
        checkpoint: Option<String>,
    ) -> Result<Self> {
        let mut url = feed.url.clone();
        let mut request = client.get(url.clone());
        let framing = match &feed.kind {
            Kind::Sse => {
                request = request.header(ACCEPT, "text/event-stream");
                let checkpoint = checkpoint.unwrap_or_default();
                if !checkpoint.is_empty() {
                    match HeaderValue::from_bytes(checkpoint.as_bytes()) {
                        Ok(id) => request = request.header("Last-Event-ID", id),
                        Err(_) => {
                            tracing::warn!(id = checkpoint, "the last event ID can't be sent")
                        }
                    }
                }
                Framing::Sse(SseParser::new(MAX_ITEM).resuming(checkpoint))
            }
            Kind::Ndjson { cursor } => {
                if cursor.is_some()
                    && let Some(after) = checkpoint
                {
                    set_after(&mut url, &after);
                    request = client.get(url);
                }
                request = request.header(ACCEPT, "application/x-ndjson");
                Framing::Ndjson {
                    lines: Lines::default(),
                    cursor: cursor.clone(),
                    has_id: feed.id.is_some(),
                }
            }
            Kind::Raw { split: Split::Line } => Framing::Lines(Lines::default()),
            Kind::Raw {
                split: Split::Chunk,
            } => Framing::Chunks,
            Kind::WebSocket { .. } => unreachable!("websocket feeds don't use HTTP"),
        };
        if let Some(token) = &feed.token {
            request = request.bearer_auth(token);
        }
        let response = request.send().await?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            let body: String = body.trim().chars().take(200).collect();
            bail!("HTTP {status}: {body}");
        }
        Ok(Self {
            body: response.bytes_stream().boxed(),
            framing,
            ready: VecDeque::new(),
            ended: false,
        })
    }

    pub(super) async fn next(&mut self) -> Result<Option<Item>> {
        loop {
            if let Some(item) = self.ready.pop_front() {
                return Ok(Some(item));
            }
            match self.body.next().await {
                Some(chunk) => self.framing.push(&chunk?, &mut self.ready)?,
                None if self.ended => return Ok(None),
                None => {
                    self.ended = true;
                    if matches!(self.framing, Framing::Ndjson { .. } | Framing::Lines(_)) {
                        self.framing.push(b"\n", &mut self.ready)?;
                    }
                }
            }
        }
    }
}

impl Framing {
    fn push(&mut self, chunk: &[u8], ready: &mut VecDeque<Item>) -> Result<()> {
        match self {
            Self::Sse(parser) => {
                parser.push(chunk);
                let skipped = parser.skipped();
                while let Some(event) = parser.next_event() {
                    ready.push_back(Item {
                        text: event.data,
                        id: event.id.filter(|id| !id.is_empty()),
                        checkpoint: Some(event.last_event_id),
                        ..Default::default()
                    });
                }
                if parser.skipped() > skipped {
                    tracing::warn!("skipped an SSE event over {MAX_ITEM} bytes");
                }
            }
            Self::Ndjson {
                lines,
                cursor,
                has_id,
            } => {
                lines.push(chunk);
                while let Some(line) = lines.next_line() {
                    let mut item = Item {
                        text: line,
                        ..Default::default()
                    };
                    if let Some(pointer) = cursor
                        && let Some(value) = pointer_text(&item.text, pointer)
                    {
                        if !*has_id {
                            item.id = Some(value.clone());
                        }
                        item.checkpoint = Some(value);
                    }
                    ready.push_back(item);
                }
            }
            Self::Lines(lines) => {
                lines.push(chunk);
                while let Some(line) = lines.next_line() {
                    ready.push_back(Item {
                        text: line,
                        ..Default::default()
                    });
                }
            }
            Self::Chunks => {
                let text = String::from_utf8_lossy(chunk);
                if !text.trim().is_empty() {
                    ready.push_back(Item {
                        text: text.into_owned(),
                        ..Default::default()
                    });
                }
            }
        }
        Ok(())
    }
}

/// Replaces any `after` in the query, keeping the other parameters.
fn set_after(url: &mut Url, after: &str) {
    let others: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(key, _)| key != "after")
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    url.query_pairs_mut()
        .clear()
        .extend_pairs(others)
        .append_pair("after", after);
}

/// Splits on LF, dropping a trailing CR and blank lines. A line over [`MAX_ITEM`] bytes is
/// skipped with a warning rather than buffered.
#[derive(Debug, Default)]
struct Lines {
    buf: Vec<u8>,
    skipping: bool,
}

impl Lines {
    fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    fn next_line(&mut self) -> Option<String> {
        loop {
            let Some(end) = self.buf.iter().position(|&byte| byte == b'\n') else {
                if self.buf.len() > MAX_ITEM {
                    if !self.skipping {
                        tracing::warn!("skipping a line over {MAX_ITEM} bytes");
                    }
                    self.skipping = true;
                    self.buf.clear();
                }
                return None;
            };
            let line: Vec<u8> = self.buf.drain(..=end).collect();
            if std::mem::take(&mut self.skipping) {
                continue;
            }
            if line.len() - 1 > MAX_ITEM {
                tracing::warn!("skipping a line over {MAX_ITEM} bytes");
                continue;
            }
            let line = String::from_utf8_lossy(&line);
            let line = line.trim_end_matches(['\n', '\r']);
            if !line.trim().is_empty() {
                return Some(line.to_string());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(chunks: &[&[u8]]) -> Vec<String> {
        let mut lines = Lines::default();
        let mut found = Vec::new();
        for chunk in chunks {
            lines.push(chunk);
            while let Some(line) = lines.next_line() {
                found.push(line);
            }
        }
        found
    }

    #[test]
    fn lines_join_chunks_and_skip_blank_ones() {
        assert_eq!(
            lines(&[b"{\"a\":", b"1}\r\n\n  \nsecond\nunfinished"]),
            ["{\"a\":1}", "second"]
        );
    }

    #[test]
    fn a_line_that_crosses_the_limit_in_the_chunk_with_its_newline_is_skipped() {
        let at_limit = vec![b'x'; MAX_ITEM];
        assert_eq!(lines(&[&at_limit, b"x\nnext\n"]), ["next"]);
        assert_eq!(lines(&[&at_limit, b"\nnext\n"]).len(), 2);
    }

    #[test]
    fn a_line_over_the_limit_is_skipped() {
        let long = vec![b'x'; MAX_ITEM + 1];
        assert_eq!(
            lines(&[b"first\n", &long, b"xx\nnext\n"]),
            ["first", "next"]
        );
    }

    fn ndjson(cursor: Option<&str>, has_id: bool, text: &[u8]) -> Vec<Item> {
        let mut framing = Framing::Ndjson {
            lines: Lines::default(),
            cursor: cursor.map(str::to_string),
            has_id,
        };
        let mut ready = VecDeque::new();
        framing.push(text, &mut ready).unwrap();
        ready.into()
    }

    #[test]
    fn ndjson_cursors_become_the_checkpoint_and_the_id() {
        let items = ndjson(Some("/seq"), false, b"{\"seq\":5}\n{\"seq\":\"6\"}\n{}\n");
        let found: Vec<_> = items
            .iter()
            .map(|item| (item.id.as_deref(), item.checkpoint.as_deref()))
            .collect();
        assert_eq!(
            found,
            [(Some("5"), Some("5")), (Some("6"), Some("6")), (None, None)]
        );

        let items = ndjson(Some("/seq"), true, b"{\"seq\":5}\n");
        assert_eq!(items[0].id, None);
        assert_eq!(items[0].checkpoint.as_deref(), Some("5"));
    }

    #[test]
    fn set_after_replaces_the_configured_after() {
        let mut url = Url::parse("http://h/items?after=0&token=kept&after=1").unwrap();
        set_after(&mut url, "18446744073709551617");
        assert_eq!(url.query(), Some("token=kept&after=18446744073709551617"));
    }

    #[test]
    fn ndjson_cursors_keep_every_digit() {
        let items = ndjson(
            Some("/seq"),
            false,
            b"{\"seq\":18446744073709551616}\n{\"seq\":18446744073709551617}\n",
        );
        let ids: Vec<_> = items.iter().map(|item| item.id.as_deref()).collect();
        assert_eq!(
            ids,
            [Some("18446744073709551616"), Some("18446744073709551617")]
        );
        assert_eq!(items[1].checkpoint.as_deref(), Some("18446744073709551617"));
    }

    #[test]
    fn sse_events_carry_their_own_id_and_the_last_one() {
        let mut framing = Framing::Sse(SseParser::new(MAX_ITEM).resuming("0"));
        let mut ready = VecDeque::new();
        framing
            .push(b"data: z\n\nid: 1\ndata: a\n\ndata: b\n\n", &mut ready)
            .unwrap();
        let found: Vec<_> = ready
            .iter()
            .map(|item| {
                (
                    item.text.as_str(),
                    item.id.as_deref(),
                    item.checkpoint.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            found,
            [
                ("z", None, Some("0")),
                ("a", Some("1"), Some("1")),
                ("b", None, Some("1"))
            ]
        );
    }
}
