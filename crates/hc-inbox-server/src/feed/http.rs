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

/// Splits on LF or CRLF, dropping blank lines. A line whose content is over the limit is
/// skipped with a warning rather than buffered.
#[derive(Debug)]
struct Lines {
    buf: Vec<u8>,
    read: usize,
    scan: usize,
    skipping: bool,
    limit: usize,
}

impl Default for Lines {
    fn default() -> Self {
        Self::new(MAX_ITEM)
    }
}

/// A line without its terminator: an LF and the CR before it. A trailing CR still waiting
/// for its LF counts as terminator too, so the same length holds however the line is split.
fn content(line: &[u8]) -> &[u8] {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    line.strip_suffix(b"\r").unwrap_or(line)
}

impl Lines {
    fn new(limit: usize) -> Self {
        Self {
            buf: Vec::new(),
            read: 0,
            scan: 0,
            skipping: false,
            limit,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.compact_if_needed(bytes.len());
        self.buf.extend_from_slice(bytes);
    }

    fn next_line(&mut self) -> Option<String> {
        loop {
            let Some(rel_end) = self.buf[self.scan..].iter().position(|&byte| byte == b'\n') else {
                self.scan = self.buf.len();
                let unread = &self.buf[self.read..];
                if content(unread).len() > self.limit {
                    self.skip();
                }
                if self.skipping || self.read == self.buf.len() {
                    self.reset();
                }
                return None;
            };
            let end = self.scan + rel_end;
            let start = self.read;
            self.read = end + 1;
            self.scan = self.read;
            let line_len = content(&self.buf[start..=end]).len();
            if line_len > self.limit {
                self.skip();
            }
            if std::mem::take(&mut self.skipping) {
                self.reset_if_empty();
                continue;
            }
            let line = String::from_utf8_lossy(content(&self.buf[start..=end]));
            let out = (!line.trim().is_empty()).then(|| line.into_owned());
            self.reset_if_empty();
            if let Some(line) = out {
                return Some(line);
            }
        }
    }

    fn compact_if_needed(&mut self, incoming: usize) {
        if self.read == self.buf.len() {
            self.reset();
            return;
        }
        let remaining = self.buf.len() - self.read;
        if self.read >= remaining
            && (self.read >= 4096 || self.buf.capacity() - self.buf.len() < incoming)
        {
            self.buf.copy_within(self.read.., 0);
            self.buf.truncate(remaining);
            self.scan -= self.read;
            self.read = 0;
        }
    }

    fn reset_if_empty(&mut self) {
        if self.read == self.buf.len() {
            self.reset();
        }
    }

    fn reset(&mut self) {
        self.buf.clear();
        self.read = 0;
        self.scan = 0;
    }

    fn skip(&mut self) {
        if !self.skipping {
            tracing::warn!("skipping a line over {} bytes", self.limit);
        }
        self.skipping = true;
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

    /// Every way of cutting `text` into two chunks, and into single bytes.
    fn splits(text: &[u8]) -> Vec<Vec<&[u8]>> {
        let mut all: Vec<Vec<&[u8]>> = (0..=text.len())
            .map(|at| vec![&text[..at], &text[at..]])
            .collect();
        all.push(text.chunks(1).collect());
        all
    }

    #[test]
    fn the_limit_counts_content_without_the_terminator_however_it_is_split() {
        for ending in ["\n", "\r\n"] {
            for (content, kept) in [("abcd", true), ("abcde", false)] {
                let text = format!("{content}{ending}next{ending}");
                for chunks in splits(text.as_bytes()) {
                    let mut lines = Lines::new(4);
                    let mut found = Vec::new();
                    for chunk in &chunks {
                        lines.push(chunk);
                        while let Some(line) = lines.next_line() {
                            found.push(line);
                        }
                    }
                    let expected: &[&str] = if kept { &[content, "next"] } else { &["next"] };
                    assert_eq!(found, expected, "{chunks:?}");
                }
            }
        }
    }

    #[test]
    fn a_cr_not_before_an_lf_is_content() {
        let mut lines = Lines::new(4);
        lines.push(b"abc\rd\nab\r\r\nok\n");
        let found: Vec<_> = std::iter::from_fn(|| lines.next_line()).collect();
        assert_eq!(found, ["ab\r", "ok"]);
    }

    #[test]
    fn a_line_over_the_limit_is_skipped() {
        let long = vec![b'x'; MAX_ITEM + 1];
        assert_eq!(
            lines(&[b"first\n", &long, b"xx\nnext\n"]),
            ["first", "next"]
        );
    }

    #[test]
    fn large_multi_line_burst_and_chunked_large_line() {
        let mut lines = Lines::new(512 << 10);
        let mut burst = String::new();
        for i in 0..10_000 {
            burst.push_str(&format!("line-{i}\r\n"));
        }
        lines.push(burst.as_bytes());
        let mut count = 0usize;
        while let Some(line) = lines.next_line() {
            assert_eq!(line, format!("line-{count}"));
            count += 1;
        }
        assert_eq!(count, 10_000);
        assert!(lines.buf.is_empty());
        assert_eq!(lines.read, 0);
        assert_eq!(lines.scan, 0);

        let payload = "b".repeat(128 << 10);
        let full = format!("{payload}\r\n");
        let mut got = None;
        for chunk in full.as_bytes().chunks(512) {
            lines.push(chunk);
            if let Some(line) = lines.next_line() {
                got = Some(line);
            } else {
                assert_eq!(lines.scan, lines.buf.len());
            }
        }
        assert_eq!(got.as_deref(), Some(payload.as_str()));
        assert!(lines.buf.is_empty());
    }

    #[test]
    fn lines_compaction_and_chunked_oversized_skip_stay_bounded() {
        let mut lines = Lines::new(32);
        let mut received = Vec::new();
        lines.push(b"head-");
        for i in 0..2_000 {
            let chunk = format!("{i}\r\nhead-");
            lines.push(chunk.as_bytes());
            while let Some(line) = lines.next_line() {
                received.push(line);
            }
            assert!(
                lines.buf.len() <= 8192,
                "buffer grew unboundedly: {}",
                lines.buf.len()
            );
        }
        lines.push(b"end\n");
        while let Some(line) = lines.next_line() {
            received.push(line);
        }
        assert_eq!(received.len(), 2_001);
        assert_eq!(received[0], "head-0");
        assert_eq!(received[2_000], "head-end");

        let mut lines = Lines::new(8);
        lines.push(b"0123456789");
        assert_eq!(lines.next_line(), None);
        assert!(lines.skipping);
        assert!(lines.buf.is_empty());
        for _ in 0..10 {
            lines.push(b"ab");
            assert_eq!(lines.next_line(), None);
            assert!(lines.skipping);
            assert!(lines.buf.is_empty());
        }
        lines.push(b"end\nok\n");
        assert_eq!(lines.next_line().as_deref(), Some("ok"));
        assert!(!lines.skipping);
        assert!(lines.buf.is_empty());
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
    fn ndjson_cursors_survive_unpaired_surrogate_in_unrelated_field() {
        let items = ndjson(
            Some("/seq"),
            false,
            br#"{"seq":"m1","b":"cut \ud83d"}
"#,
        );
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id.as_deref(), Some("m1"));
        assert_eq!(items[0].checkpoint.as_deref(), Some("m1"));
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
