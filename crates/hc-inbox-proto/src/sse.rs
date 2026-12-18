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
#[derive(Debug, Default)]
pub struct SseParser {
    buf: Vec<u8>,
    /// The last line ended with a CR at the end of the buffer, so an LF that follows
    /// belongs to it.
    skip_lf: bool,
    last_event_id: String,
    id: Option<String>,
    event: Option<String>,
    data: Option<String>,
}

impl SseParser {
    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// The bytes of the line not yet complete, so a caller can bound it.
    pub fn pending(&self) -> usize {
        self.buf.len()
    }

    pub fn next_event(&mut self) -> Option<SseEvent> {
        while let Some(line) = self.next_line() {
            if line.is_empty() {
                let id = self.id.take();
                let event = self.event.take();
                if let Some(data) = self.data.take() {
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
                "data" => match &mut self.data {
                    Some(data) => {
                        data.push('\n');
                        data.push_str(value);
                    }
                    None => self.data = Some(value.to_string()),
                },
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
        if self.skip_lf && !self.buf.is_empty() {
            if self.buf[0] == b'\n' {
                self.buf.remove(0);
            }
            self.skip_lf = false;
        }
        let end = self
            .buf
            .iter()
            .position(|byte| matches!(byte, b'\r' | b'\n'))?;
        let terminator = match (self.buf[end], self.buf.get(end + 1)) {
            (b'\r', Some(b'\n')) => 2,
            (b'\r', None) => {
                self.skip_lf = true;
                1
            }
            _ => 1,
        };
        let line = String::from_utf8_lossy(&self.buf[..end]).into_owned();
        self.buf.drain(..end + terminator);
        Some(line)
    }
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
    fn an_id_with_nul_is_ignored() {
        let found = events(&[b"id: 1\0\ndata: a\n\n"]);
        assert_eq!(found[0].id, None);
        assert_eq!(found[0].last_event_id, "");
    }
}
