//! The frames between the worker and its subscriber, and when queued items expire.

use serde::{Deserialize, Serialize};

/// The largest webhook body the worker accepts.
pub const MAX_BODY: usize = 512 << 10;

/// Unacknowledged items are deleted after this long.
pub const RETENTION_SECONDS: i64 = 14 * 24 * 60 * 60;

/// The largest sequence number SQLite storage hands to JavaScript exactly.
pub const MAX_SEQ: i64 = (1 << 53) - 1;

/// At most this many items are sent to a subscriber and not yet acknowledged; the rest follow
/// as acknowledgements arrive, so a reconnect after a long outage queues a bounded amount.
pub const WINDOW_ITEMS: usize = 64;

/// And at most this many body bytes, unless a single item is larger.
pub const WINDOW_BYTES: usize = 4 * MAX_BODY;

/// How many of the next unsent items, given by their body sizes in order, fit in a
/// subscriber's window beside the `in_flight` items of `in_flight_bytes` already sent.
pub fn window(in_flight: usize, in_flight_bytes: usize, next: &[usize]) -> usize {
    let (mut items, mut bytes) = (in_flight, in_flight_bytes);
    let mut count = 0;
    for &size in next {
        if items >= WINDOW_ITEMS || (items > 0 && bytes + size > WINDOW_BYTES) {
            break;
        }
        items += 1;
        bytes += size;
        count += 1;
    }
    count
}

/// One queued webhook, as stored and as sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    pub seq: i64,
    pub id: String,
    /// When the worker received it, in Unix seconds.
    pub time: i64,
    pub channel: String,
    pub body: String,
}

pub const OPEN_FRAME: &str = r#"{"event":"open"}"#;

pub fn message_frame(item: &Item) -> String {
    #[derive(Serialize)]
    struct Frame<'a> {
        event: &'static str,
        seq: i64,
        id: &'a str,
        time: i64,
        channel: &'a str,
        message: &'a str,
    }
    serde_json::to_string(&Frame {
        event: "message",
        seq: item.seq,
        id: &item.id,
        time: item.time,
        channel: &item.channel,
        message: &item.body,
    })
    .expect("a frame of strings and integers serializes")
}

/// The sequence number of an `{"ack": n}` frame; anything else is `None`.
pub fn parse_ack(text: &str) -> Option<i64> {
    #[derive(Deserialize)]
    struct Ack {
        ack: serde_json::Number,
    }
    let seq = serde_json::from_str::<Ack>(text).ok()?.ack.as_u64()?;
    Some(i64::try_from(seq).unwrap_or(i64::MAX).min(MAX_SEQ))
}

/// Items received before this time, in Unix seconds, have expired.
pub fn expiry_cutoff(now: i64) -> i64 {
    now - RETENTION_SECONDS
}

/// When the oldest item left, received at `oldest`, expires: the next alarm, in Unix
/// milliseconds.
pub fn next_alarm_ms(oldest: i64) -> i64 {
    (oldest + RETENTION_SECONDS + 1) * 1000
}

/// A random item id: 128 bits as lowercase hex.
pub fn item_id(random: [u8; 16]) -> String {
    random.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    #[test]
    fn a_message_frame_carries_the_body_as_a_string() {
        let item = Item {
            seq: 7,
            id: "abc".into(),
            time: 1_800_000_000,
            channel: "ci".into(),
            body: r#"{"n": 12345678901234567890}"#.into(),
        };
        let frame: Value = serde_json::from_str(&message_frame(&item)).unwrap();
        assert_eq!(
            frame,
            json!({
                "event": "message",
                "seq": 7,
                "id": "abc",
                "time": 1_800_000_000,
                "channel": "ci",
                "message": "{\"n\": 12345678901234567890}",
            })
        );
        let open: Value = serde_json::from_str(OPEN_FRAME).unwrap();
        assert_eq!(open, json!({ "event": "open" }));
    }

    #[test]
    fn the_largest_escaped_body_fits_the_subscriber_frame_limit() {
        let item = Item {
            seq: i64::MAX,
            id: item_id([0xff; 16]),
            time: i64::MAX,
            channel: "c".repeat(64),
            body: "\u{1}".repeat(MAX_BODY),
        };
        assert!(message_frame(&item).len() <= MAX_BODY * 6 + (64 << 10));
    }

    #[test]
    fn acks_are_read_from_ack_frames_only() {
        assert_eq!(parse_ack(r#"{"ack":3}"#), Some(3));
        assert_eq!(parse_ack(r#"{"ack": 0}"#), Some(0));
        assert_eq!(parse_ack(r#"{"ack":-4}"#), None);
        assert_eq!(parse_ack(r#"{"ack":18446744073709551615}"#), Some(MAX_SEQ));
        assert_eq!(parse_ack(r#"{"ack":1.5}"#), None);
        assert_eq!(parse_ack(r#"{"ack":"3"}"#), None);
        assert_eq!(parse_ack("ping"), None);
        assert_eq!(parse_ack(r#"{"seq":3}"#), None);
    }

    #[test]
    fn the_window_bounds_items_and_bytes_in_flight() {
        assert_eq!(window(0, 0, &[1; 100]), WINDOW_ITEMS);
        assert_eq!(window(WINDOW_ITEMS - 3, 0, &[1; 10]), 3);
        assert_eq!(window(WINDOW_ITEMS, 0, &[1]), 0);
        assert_eq!(window(0, 0, &[MAX_BODY; 6]), 4);
        assert_eq!(window(1, 3 * MAX_BODY + 1, &[MAX_BODY]), 0);
        assert_eq!(window(1, 3 * MAX_BODY, &[MAX_BODY, 1]), 1);
        assert_eq!(window(1, 3 * MAX_BODY, &[MAX_BODY - 1, 1]), 2);
        assert_eq!(window(0, 0, &[WINDOW_BYTES + 1, 1]), 1);
        assert_eq!(window(0, 0, &[]), 0);
    }

    #[test]
    fn items_expire_after_fourteen_days() {
        let received = 1_800_000_000;
        let alarm = next_alarm_ms(received);
        assert!(received < expiry_cutoff(alarm / 1000));
        assert!(received >= expiry_cutoff(alarm / 1000 - 1));
        assert_eq!(alarm, (received + 14 * 86_400 + 1) * 1000);
    }

    #[test]
    fn item_ids_are_hex() {
        assert_eq!(item_id([0; 16]), "0".repeat(32));
        assert_eq!(item_id([0xab; 16]).len(), 32);
    }
}
