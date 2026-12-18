//! A Server-Sent Events parser, shared by the client's event stream and the server's SSE feeds.

/// One dispatched event.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SseEvent {
    /// The `id` this event carried itself, if any.
    pub id: Option<String>,
    /// The last event ID after this event: its own `id`, else the one before it, as a
    /// reconnecting client sends in `Last-Event-ID`.
    pub last_event_id: String,
    pub event: Option<String>,
    pub data: String,
}

/// Lines end with CRLF, LF or a lone CR, as the SSE format allows, and a blank line ends an
/// event. An event without `data` is not dispatched, but its `id` still becomes the last
/// event ID.
#[derive(Debug)]
pub struct SseParser {
    buf: Vec<u8>,
    /// The last line ended with a CR at the end of the buffer, so an LF that follows
    /// belongs to it.
    skip_lf: bool,
    last_event_id: String,
    id: Option<String>,
    event: Option<String>,
    data: Option<String>,
    limit: usize,
    /// The line being received is over the limit and is dropped up to its end; it marks the
    /// event oversized only if it sets one of its fields.
    dropping_line: bool,
    /// The event being received lost a line or went over the limit, so it won't be
    /// dispatched.
    oversized: bool,
    skipped: usize,
}

impl Default for SseParser {
    fn default() -> Self {
        Self::new(usize::MAX)
    }
}

impl SseParser {
    /// Events whose data, or any of whose lines, is over `limit` bytes are skipped.
    pub fn new(limit: usize) -> Self {
        Self {
            buf: Vec::new(),
            skip_lf: false,
            last_event_id: String::new(),
            id: None,
            event: None,
            data: None,
            limit,
            dropping_line: false,
            oversized: false,
            skipped: 0,
        }
    }

    /// Starts from the last event ID a reconnecting client sent, so events without an `id`
    /// of their own keep it.
    pub fn resuming(mut self, last_event_id: impl Into<String>) -> Self {
        self.last_event_id = last_event_id.into();
        self
    }

    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// How many events were skipped for their size.
    pub fn skipped(&self) -> usize {
        self.skipped
    }

    pub fn next_event(&mut self) -> Option<SseEvent> {
        while let Some(line) = self.next_line() {
            if line.is_empty() {
                let id = self.id.take();
                let event = self.event.take();
                let data = self.data.take();
                if std::mem::take(&mut self.oversized) {
                    self.skipped += 1;
                    continue;
                }
                if let Some(data) = data {
                    return Some(SseEvent {
                        id,
                        last_event_id: self.last_event_id.clone(),
                        event,
                        data,
                    });
                }
                continue;
            }
            let (field, value) = match line.split_once(':') {
                Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
                None => (line.as_str(), ""),
            };
            match field {
                "data" if self.oversized => {}
                "data" => {
                    let len = self.data.as_ref().map_or(0, |data| data.len() + 1) + value.len();
                    if len > self.limit {
                        self.data = None;
                        self.oversized = true;
                    } else {
                        match &mut self.data {
                            Some(data) => {
                                data.push('\n');
                                data.push_str(value);
                            }
                            None => self.data = Some(value.to_string()),
                        }
                    }
                }
                "id" if !value.contains('\0') => {
                    self.last_event_id = value.to_string();
                    self.id = Some(value.to_string());
                }
                "event" => self.event = Some(value.to_string()),
                _ => {}
            }
        }
        None
    }

    fn next_line(&mut self) -> Option<String> {
        loop {
            if self.skip_lf && !self.buf.is_empty() {
                if self.buf[0] == b'\n' {
                    self.buf.remove(0);
                }
                self.skip_lf = false;
            }
            let Some(end) = self
                .buf
                .iter()
                .position(|byte| matches!(byte, b'\r' | b'\n'))
            else {
                if self.buf.len() > self.limit && !self.dropping_line {
                    self.oversized |= shapes_the_event(&self.buf);
                    self.dropping_line = true;
                }
                if self.dropping_line {
                    self.buf.clear();
                }
                return None;
            };
            let terminator = match (self.buf[end], self.buf.get(end + 1)) {
                (b'\r', Some(b'\n')) => 2,
                (b'\r', None) => {
                    self.skip_lf = true;
                    1
                }
                _ => 1,
            };
            let dropping = std::mem::take(&mut self.dropping_line);
            if !dropping && end > self.limit {
                self.oversized |= shapes_the_event(&self.buf[..end]);
            }
            let line = (!dropping && end <= self.limit)
                .then(|| String::from_utf8_lossy(&self.buf[..end]).into_owned());
            self.buf.drain(..end + terminator);
            if let Some(line) = line {
                return Some(line);
            }
        }
    }
}

/// Whether a line starting with `start` sets a field of the event. Comments and unknown
/// fields are ignored, so dropping one leaves the event whole.
fn shapes_the_event(start: &[u8]) -> bool {
    let field = start.split(|&byte| byte == b':').next().unwrap_or_default();
    matches!(field, b"data" | b"id" | b"event")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn events(chunks: &[&[u8]]) -> Vec<SseEvent> {
        let mut parser = SseParser::default();
        let mut found = Vec::new();
        for chunk in chunks {
            parser.push(chunk);
            while let Some(event) = parser.next_event() {
                found.push(event);
            }
        }
        found
    }

    fn data(chunks: &[&[u8]]) -> Vec<String> {
        events(chunks).into_iter().map(|event| event.data).collect()
    }

    #[test]
    fn joins_data_lines_and_skips_comments() {
        let found =
            events(&[b": keep-alive\n\nid: 3\nevent: updated\ndata: {\"a\":\ndata: 1}\n\npartial"]);
        assert_eq!(
            found,
            [SseEvent {
                id: Some("3".into()),
                last_event_id: "3".into(),
                event: Some("updated".into()),
                data: "{\"a\":\n1}".into(),
            }]
        );
    }

    #[test]
    fn accepts_every_line_ending() {
        for ending in ["\n", "\r\n", "\r"] {
            let stream =
                format!("data: {{\"a\":{ending}data: 1}}{ending}{ending}data: 2{ending}{ending}");
            assert_eq!(
                data(&[stream.as_bytes()]),
                ["{\"a\":\n1}", "2"],
                "{ending:?}"
            );
        }
    }

    #[test]
    fn waits_for_the_lf_after_a_cr_at_a_chunk_end() {
        assert_eq!(data(&[b"data: 1\r", b"\ndata: 2\r\n\r", b"\n"]), ["1\n2"]);
    }

    #[test]
    fn the_last_event_id_carries_over_but_the_own_id_does_not() {
        let found = events(&[b"id: 7\n\ndata: a\n\nid: 8\ndata: b\n\ndata: c\n\nid\ndata: d\n\n"]);
        let ids: Vec<_> = found
            .iter()
            .map(|event| (event.id.as_deref(), event.last_event_id.as_str()))
            .collect();
        assert_eq!(
            ids,
            [(None, "7"), (Some("8"), "8"), (None, "8"), (Some(""), "")]
        );
    }

    #[test]
    fn a_resumed_parser_keeps_the_last_event_id_until_an_id_line_changes_it() {
        let mut parser = SseParser::default().resuming("2");
        parser.push(b"data: a\n\nid\ndata: b\n\ndata: c\n\n");
        let ids: Vec<_> = std::iter::from_fn(|| parser.next_event())
            .map(|event| (event.data, event.id, event.last_event_id))
            .collect();
        assert_eq!(
            ids,
            [
                ("a".into(), None, "2".into()),
                ("b".into(), Some(String::new()), String::new()),
                ("c".into(), None, String::new()),
            ]
        );
    }

    #[test]
    fn events_over_the_limit_are_skipped_even_in_small_pieces() {
        let mut parser = SseParser::new(16);
        let mut found = Vec::new();
        let mut chunks: Vec<Vec<u8>> = vec![b"data: ok\n\nid: 5\n".to_vec()];
        chunks.extend((0..10).map(|_| b"data: 12345\n".to_vec()));
        chunks.push(b"\ndata: 0123456789abcdefXYZ".to_vec());
        chunks.push(b"0123456789\n\ndata: after\n\n".to_vec());
        for chunk in chunks {
            parser.push(&chunk);
            while let Some(event) = parser.next_event() {
                found.push((event.data, event.last_event_id));
            }
        }
        assert_eq!(
            found,
            [("ok".into(), String::new()), ("after".into(), "5".into())]
        );
        assert_eq!(parser.skipped(), 2);
    }

    #[test]
    fn a_long_comment_or_unknown_field_leaves_the_next_event_whole() {
        let comment = format!(": {}", "x".repeat(40));
        let unknown = format!("retry{}", "9".repeat(40));
        for split in [false, true] {
            let mut parser = SseParser::new(16);
            let mut found = Vec::new();
            let mut chunks = vec![format!("{comment}\nid: 3\ndata: fine\n\n")];
            chunks.push(format!("{unknown}\ndata: next\n\n"));
            if split {
                chunks = chunks
                    .concat()
                    .as_bytes()
                    .chunks(5)
                    .map(|chunk| String::from_utf8(chunk.to_vec()).unwrap())
                    .collect();
            }
            for chunk in chunks {
                parser.push(chunk.as_bytes());
                while let Some(event) = parser.next_event() {
                    found.push((event.data, event.id, event.last_event_id));
                }
            }
            assert_eq!(
                found,
                [
                    ("fine".into(), Some("3".into()), "3".into()),
                    ("next".into(), None, "3".into()),
                ],
                "split: {split}"
            );
            assert_eq!(parser.skipped(), 0);
        }
    }

    #[test]
    fn the_line_limit_excludes_the_terminator_however_it_is_split() {
        for ending in ["\n", "\r\n", "\r"] {
            for (line, kept) in [("data: ab", true), ("data: abc", false)] {
                let text = format!("{line}{ending}{ending}data: ok{ending}{ending}");
                let text = text.as_bytes();
                let mut splits: Vec<Vec<&[u8]>> = (0..=text.len())
                    .map(|at| vec![&text[..at], &text[at..]])
                    .collect();
                splits.push(text.chunks(1).collect());
                for chunks in splits {
                    let mut parser = SseParser::new(line.len().min(8));
                    let mut found = Vec::new();
                    for chunk in &chunks {
                        parser.push(chunk);
                        while let Some(event) = parser.next_event() {
                            found.push(event.data);
                        }
                    }
                    let expected: &[&str] = if kept { &["ab", "ok"] } else { &["ok"] };
                    assert_eq!(found, expected, "{ending:?} {chunks:?}");
                }
            }
        }
    }

    #[test]
    fn an_id_with_nul_is_ignored() {
        let found = events(&[b"id: 1\0\ndata: a\n\n"]);
        assert_eq!(found[0].id, None);
        assert_eq!(found[0].last_event_id, "");
    }
}
