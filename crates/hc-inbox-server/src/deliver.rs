//! Delivers queued messages and replies to their `hc`, `bot` and `http` addresses, retrying failures with backoff.
//!
//! The queue is the `deliveries` table, so nothing is lost across a restart. Deliveries to one address go one at a
//! time and in order, so a bot hears of a message before the user's reply to it.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::future::Future;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use hc_inbox_proto::{AddressKind, terminal};
use hmac::{Hmac, Mac};
use jiff::Timestamp;
use serde_json::value::RawValue;
use sha2::Sha256;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::watch;
use tokio::task::JoinSet;

use crate::config::{Config, HC_ENV};
use crate::store::{Delivery, Outcome, Store};

/// Signs an `http` delivery: `sha256=` and the hex HMAC-SHA256 of `timestamp + "." + body`.
pub const SIGNATURE_HEADER: &str = "x-hc-inbox-signature";
/// The Unix time in seconds at which the delivery was signed.
pub const TIMESTAMP_HEADER: &str = "x-hc-inbox-timestamp";
/// The id of the message the delivery is about.
pub const MESSAGE_HEADER: &str = "x-hc-inbox-message";

/// Errors are cut to this many characters in the history.
const MAX_ERROR: usize = 500;

/// An inbox line typed into a terminal is kept to this many bytes: a program argument is limited (128 KiB on Linux),
/// and the receiver reads the whole message with `hc-inbox-cli show`.
const MAX_TYPED: usize = 16 * 1024;
/// The keys a delivery too long to type still carries: enough to fetch the rest, and how a reply finished the message.
const ENVELOPE_KEYS: &[&str] = &[
    "id",
    "version",
    "status",
    "resolution",
    "forwarded",
    "in_reply_to",
    "linear",
    "reply_to",
];
/// The first wait before trying again to record an attempt the database refused.
const RECORD_BACKOFF: Duration = Duration::from_secs(1);
const MAX_RECORD_BACKOFF: Duration = Duration::from_secs(60);
/// A shortened delivery keeps this many characters of `body` and `text`.
const MAX_TYPED_FIELD: usize = 2000;

/// hc error kinds that trying again can't fix.
const FINAL_HC_ERRORS: &[&str] = &["not_found"];

/// How deliveries are retried.
#[derive(Debug, Clone, Copy)]
pub struct DeliveryTiming {
    /// The wait after the first failure, doubled after each further one.
    pub backoff: Duration,
    pub max_backoff: Duration,
    /// Attempts before a delivery is given up.
    pub attempts: u32,
    /// How long one attempt may take. `hc send` waits up to a minute for a person's unfinished draft, and
    /// `hc-bot send` may start the bot.
    pub timeout: Duration,
}

impl Default for DeliveryTiming {
    fn default() -> Self {
        Self {
            backoff: Duration::from_secs(5),
            max_backoff: Duration::from_secs(600),
            attempts: 10,
            timeout: Duration::from_secs(180),
        }
    }
}

impl DeliveryTiming {
    /// The wait after `failures` failed attempts.
    fn delay(&self, failures: u32) -> Duration {
        let doublings = failures.saturating_sub(1).min(30);
        self.backoff
            .saturating_mul(1 << doublings)
            .min(self.max_backoff)
    }
}

/// What delivers: the programs and the HTTP client.
pub(crate) struct Deliverer {
    hc: PathBuf,
    hc_bot: PathBuf,
    /// Passed on to hc-bot when the configuration names the hc program.
    hc_for_bot: Option<OsString>,
    http: reqwest::Client,
    secret: Option<String>,
    timing: DeliveryTiming,
}

/// Why an attempt failed, and whether trying again could help.
#[derive(Debug)]
pub(crate) struct Failure {
    pub(crate) error: String,
    permanent: bool,
}

impl Failure {
    fn retry(error: impl Into<String>) -> Self {
        Self {
            error: error.into(),
            permanent: false,
        }
    }

    fn permanent(error: impl Into<String>) -> Self {
        Self {
            error: error.into(),
            permanent: true,
        }
    }
}

impl Deliverer {
    pub(crate) fn new(config: &Config) -> Result<Self> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(30))
            .timeout(Duration::from_secs(60))
            .user_agent(concat!("hc-inbox-server/", env!("CARGO_PKG_VERSION")))
            .build()
            .context("build the deliveries' HTTP client")?;
        let hc = config.hc_program()?;
        Ok(Self {
            hc_for_bot: config.hc.is_some().then(|| hc.clone().into_os_string()),
            hc,
            hc_bot: config.hc_bot_program()?,
            http,
            secret: config.http_secret()?,
            timing: DeliveryTiming::default(),
        })
    }

    pub(crate) fn http(&self) -> &reqwest::Client {
        &self.http
    }

    pub(crate) fn set_timing(&mut self, timing: DeliveryTiming) {
        self.timing = timing;
    }

    /// Succeeds with the warning a program printed while it still delivered, such as hc-bot's about a blocked bot.
    async fn send(&self, delivery: &Delivery) -> Result<Option<String>, Failure> {
        let address = delivery.to.address.as_deref().unwrap_or_default();
        match delivery.to.kind {
            AddressKind::Hc => {
                let text = typed_inbox_line(&delivery.body, &delivery.message, delivery.reply);
                let mut command = Command::new(&self.hc);
                command.args(["send", "--json", "--", address, &text]);
                run(command, None).await
            }
            AddressKind::Bot => {
                let mut command = Command::new(&self.hc_bot);
                command.args(["send", address, "-"]);
                if let Some(hc) = &self.hc_for_bot {
                    command.env(HC_ENV, hc);
                }
                let body = typed(&delivery.body, &delivery.message, delivery.reply);
                run(command, Some(&body)).await
            }
            AddressKind::Http => self.post(address, delivery).await.map(|()| None),
            AddressKind::User => Ok(None),
        }
    }

    async fn post(&self, url: &str, delivery: &Delivery) -> Result<(), Failure> {
        let url = reqwest::Url::parse(url)
            .ok()
            .filter(|url| matches!(url.scheme(), "http" | "https"))
            .ok_or_else(|| Failure::permanent(format!("{url:?} is not an http(s) URL")))?;
        let secret = self.secret.as_deref().ok_or_else(|| {
            Failure::permanent(
                "no key to sign http deliveries: set http_secret_file, or the variable named by http_secret_env",
            )
        })?;
        let timestamp = Timestamp::now().as_second().to_string();
        let response = self
            .http
            .post(url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(TIMESTAMP_HEADER, &timestamp)
            .header(
                SIGNATURE_HEADER,
                signature(secret, &timestamp, &delivery.body),
            )
            .header(MESSAGE_HEADER, &delivery.message)
            .body(delivery.body.clone())
            .send()
            .await
            .map_err(|err| Failure::retry(format!("POST: {err}")))?;
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        if status.is_redirection() {
            return Err(Failure::permanent(format!(
                "POST answered {status}: deliveries don't follow redirects, so give the address it redirects to"
            )));
        }
        let error = format!("POST answered {status}");
        if status.is_client_error() && !matches!(status.as_u16(), 408 | 425 | 429) {
            Err(Failure::permanent(error))
        } else {
            Err(Failure::retry(error))
        }
    }
}

/// `sha256=` and the hex HMAC-SHA256, keyed by `secret`, of `timestamp + "." + body`.
pub fn signature(secret: &str, timestamp: &str, body: &str) -> String {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC takes a key of any length");
    mac.update(timestamp.as_bytes());
    mac.update(b".");
    mac.update(body.as_bytes());
    let digest = mac.finalize().into_bytes();
    let mut hex = String::with_capacity(7 + digest.len() * 2);
    hex.push_str("sha256=");
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex
}

/// Runs a delivery program, writing `stdin` to it. It fails with what the program printed, and succeeds with what the
/// program printed on stderr anyway.
pub(crate) async fn run(
    mut command: Command,
    stdin: Option<&str>,
) -> Result<Option<String>, Failure> {
    let program = command
        .as_std()
        .get_program()
        .to_string_lossy()
        .into_owned();
    command
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn().map_err(|err| {
        let error = format!("cannot run {program}: {err}");
        match err.kind() {
            std::io::ErrorKind::ArgumentListTooLong => Failure::permanent(error),
            _ => Failure::retry(error),
        }
    })?;
    let pipe = child.stdin.take();
    let write = async move {
        let (Some(text), Some(mut pipe)) = (stdin, pipe) else {
            return Ok(());
        };
        match pipe.write_all(text.as_bytes()).await {
            Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
            written => written,
        }
    };
    // The input is written while the output is read, so a program that writes before it reads doesn't block, and one
    // that closes its stdin without reading it is judged by its exit status.
    let (written, output) = tokio::join!(write, child.wait_with_output());
    let output = output.map_err(|err| Failure::retry(format!("{program}: {err}")))?;
    written.map_err(|err| Failure::retry(format!("{program}: writing the message: {err}")))?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    if output.status.success() {
        let warning = stderr.trim();
        return Ok((!warning.is_empty()).then(|| truncate(warning.to_owned())));
    }
    Err(match error_message(stderr.trim()) {
        Some((message, Some(kind))) if FINAL_HC_ERRORS.contains(&kind.as_str()) => {
            Failure::permanent(message)
        }
        Some((message, _)) => Failure::retry(message),
        None => Failure::retry(format!("{program} failed: {}", output.status)),
    })
}

/// The message and kind of hc's JSON error (`{"error": {"kind": …, "message": …}}`), else the text as it is.
fn error_message(stderr: &str) -> Option<(String, Option<String>)> {
    if stderr.is_empty() {
        return None;
    }
    let error = serde_json::from_str::<serde_json::Value>(stderr)
        .ok()
        .and_then(|value| value.get("error").cloned());
    let text = |key: &str| {
        error
            .as_ref()
            .and_then(|error| error.get(key))
            .and_then(|value| value.as_str())
            .map(str::to_owned)
    };
    let message = text("message").unwrap_or_else(|| stderr.to_owned());
    Some((truncate(message), text("kind")))
}

fn fit_or_format(json: Cow<'_, str>, as_inbox_line: bool) -> Option<Cow<'_, str>> {
    if as_inbox_line {
        terminal::inbox_line_bounded(&json, MAX_TYPED).map(Cow::Owned)
    } else if terminal::inbox_line_fits(&json, MAX_TYPED) {
        Some(json)
    } else {
        None
    }
}

/// The JSON to type into a terminal, so its inbox line fits in [`MAX_TYPED`]. `body` itself when it fits; else marked
/// `"truncated": true`, first without its `payload` and with `body` and `text` cut, and if that is still too long
/// (a long title, question or answer), only the keys that identify it: the receiver fetches the rest. The keys are
/// read as raw JSON, so a payload that only decodes as raw JSON (a number beyond `f64`) can't lose them, and the
/// message's id (`in_reply_to` for a reply) is always kept.
fn typed<'a>(body: &'a str, message: &str, reply: bool) -> Cow<'a, str> {
    typed_delivery(body, message, reply, false)
}

/// Like [`typed`], returning the formatted inbox line directly so `hc` deliveries don't format twice.
fn typed_inbox_line(body: &str, message: &str, reply: bool) -> String {
    typed_delivery(body, message, reply, true).into_owned()
}

fn typed_delivery<'a>(
    body: &'a str,
    message: &str,
    reply: bool,
    as_inbox_line: bool,
) -> Cow<'a, str> {
    if let Some(ready) = fit_or_format(Cow::Borrowed(body), as_inbox_line) {
        return ready;
    }
    let mut fields: BTreeMap<String, Box<RawValue>> =
        serde_json::from_str(body).unwrap_or_default();
    fields.remove("payload");
    let id = if reply { "in_reply_to" } else { "id" };
    fields
        .entry(id.into())
        .or_insert_with(|| serde_json::value::to_raw_value(message).expect("a string serializes"));
    for key in ["body", "text"] {
        if let Some(value) = fields.get_mut(key)
            && let Ok(mut text) = serde_json::from_str::<String>(value.get())
            && let Some((cut, _)) = text.char_indices().nth(MAX_TYPED_FIELD)
        {
            text.truncate(cut);
            text.push('…');
            *value = serde_json::value::to_raw_value(&text).expect("a string serializes");
        }
    }
    fields.insert("truncated".into(), raw("true"));
    let shortened = serde_json::to_string(&fields).expect("raw JSON serializes");
    if let Some(ready) = fit_or_format(Cow::Owned(shortened), as_inbox_line) {
        return ready;
    }
    let mut envelope: BTreeMap<String, Box<RawValue>> = fields
        .into_iter()
        .filter(|(key, value)| {
            ENVELOPE_KEYS.contains(&key.as_str())
                && terminal::inbox_line_fits(value.get(), MAX_TYPED)
        })
        .collect();
    envelope
        .entry(id.into())
        .or_insert_with(|| serde_json::value::to_raw_value(message).expect("a string serializes"));
    envelope.insert("truncated".into(), raw("true"));
    let envelope = serde_json::to_string(&envelope).expect("raw JSON serializes");
    if as_inbox_line {
        Cow::Owned(terminal::inbox_line(&envelope))
    } else {
        Cow::Owned(envelope)
    }
}

fn raw(json: &str) -> Box<RawValue> {
    RawValue::from_string(json.to_owned()).expect("valid JSON")
}

fn truncate(mut text: String) -> String {
    if let Some((cut, _)) = text.char_indices().nth(MAX_ERROR) {
        text.truncate(cut);
        text.push('…');
    }
    text
}

/// Delivers until `stopped` turns true. It reads the queue at startup and whenever new deliveries
/// are queued, an in-flight attempt finishes, or a retry timer fires; an attempt in progress when
/// the server stops ends without a record and is retried after the next start.
pub(crate) async fn run_queue(
    deliverer: Arc<Deliverer>,
    store: Arc<Store>,
    stopped: watch::Receiver<bool>,
) {
    run_queue_with(deliverer, store, stopped, || {}).await;
}

async fn run_queue_with(
    deliverer: Arc<Deliverer>,
    store: Arc<Store>,
    mut stopped: watch::Receiver<bool>,
    mut on_inspect: impl FnMut(),
) {
    let mut enqueued = store.subscribe_deliveries();
    let mut busy: HashSet<String> = HashSet::new();
    let mut attempts: JoinSet<String> = JoinSet::new();
    loop {
        if *stopped.borrow() {
            break;
        }
        enqueued.borrow_and_update();
        on_inspect();
        let queue = {
            let store = store.clone();
            tokio::task::spawn_blocking(move || store.deliveries()).await
        };
        let queue = match queue {
            Ok(Ok(queue)) => queue,
            Ok(Err(err)) => {
                tracing::error!("read the delivery queue: {err}");
                Vec::new()
            }
            Err(err) => {
                tracing::error!("delivery queue task failed: {err}");
                Vec::new()
            }
        };
        let now = Timestamp::now();
        let mut next_due: Option<Timestamp> = None;
        for delivery in heads(queue) {
            let target = delivery.to.to_string();
            if busy.contains(&target) {
                continue;
            }
            if delivery.due > now {
                next_due = Some(next_due.map_or(delivery.due, |next| next.min(delivery.due)));
                continue;
            }
            busy.insert(target.clone());
            attempts.spawn(attempt(
                deliverer.clone(),
                store.clone(),
                delivery,
                target,
                stopped.clone(),
            ));
        }
        let wait = next_due.map(|due| {
            let left = due.duration_since(now);
            Duration::try_from(left).unwrap_or_default()
        });
        tokio::select! {
            Some(done) = attempts.join_next(), if !attempts.is_empty() => {
                if let Ok(target) = done {
                    busy.remove(&target);
                }
            }
            changed = enqueued.changed() => {
                if changed.is_err() {
                    break;
                }
            }
            _ = sleep(wait) => {}
            _ = stopped.wait_for(|stop| *stop) => break,
        }
    }
    while attempts.join_next().await.is_some() {}
}

async fn sleep(wait: Option<Duration>) {
    match wait {
        Some(wait) => tokio::time::sleep(wait).await,
        None => std::future::pending().await,
    }
}

/// The oldest delivery of each address.
fn heads(queue: Vec<Delivery>) -> Vec<Delivery> {
    let mut seen = HashSet::new();
    queue
        .into_iter()
        .filter(|delivery| seen.insert(delivery.to.to_string()))
        .collect()
}

async fn attempt(
    deliverer: Arc<Deliverer>,
    store: Arc<Store>,
    delivery: Delivery,
    target: String,
    mut stopped: watch::Receiver<bool>,
) -> String {
    let timing = deliverer.timing;
    let result = tokio::select! {
        result = tokio::time::timeout(timing.timeout, deliverer.send(&delivery)) => result,
        _ = stopped.wait_for(|stop| *stop) => return target,
    };
    let outcome = match result {
        Ok(Ok(warning)) => {
            match warning {
                Some(warning) => tracing::warn!(
                    message = delivery.message,
                    to = target,
                    "delivered, with a warning: {warning}"
                ),
                None => tracing::info!(message = delivery.message, to = target, "delivered"),
            }
            Outcome::Delivered
        }
        Ok(Err(failure)) => failed(&delivery, &target, failure, &timing),
        Err(_) => failed(
            &delivery,
            &target,
            Failure::retry(format!("no answer in {:?}", timing.timeout)),
            &timing,
        ),
    };
    let seq = delivery.seq;
    let record = || {
        let store = store.clone();
        let outcome = outcome.clone();
        async move {
            match tokio::task::spawn_blocking(move || store.record_attempt(seq, outcome)).await {
                Ok(recorded) => recorded.map_err(|err| err.to_string()),
                Err(err) => Err(format!("the task failed: {err}")),
            }
        }
    };
    persist(record, RECORD_BACKOFF, &mut stopped).await;
    target
}

/// Records an attempt, trying again with backoff while the database refuses, as when the disk is full. The address
/// stays busy meanwhile, so the delivery isn't sent again before its outcome is stored. A stop gives up: the delivery
/// is then still queued as before the attempt, and is sent again after the next start.
async fn persist<F, Fut>(mut record: F, backoff: Duration, stopped: &mut watch::Receiver<bool>)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    let mut wait = backoff;
    loop {
        match record().await {
            Ok(()) => return,
            Err(err) => {
                tracing::error!("record a delivery attempt: {err}; trying again in {wait:?}")
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = stopped.wait_for(|stop| *stop) => return,
        }
        wait = (wait * 2).min(MAX_RECORD_BACKOFF);
    }
}

fn failed(delivery: &Delivery, target: &str, failure: Failure, timing: &DeliveryTiming) -> Outcome {
    let attempt = delivery.attempt + 1;
    let retry_at = (!failure.permanent && attempt < timing.attempts).then(|| {
        Timestamp::now()
            .checked_add(timing.delay(attempt))
            .unwrap_or(Timestamp::MAX)
    });
    match retry_at {
        Some(at) => tracing::warn!(
            message = delivery.message,
            to = target,
            attempt,
            "{}; retrying at {at}",
            failure.error
        ),
        None => tracing::warn!(
            message = delivery.message,
            to = target,
            attempt,
            "{}; giving up",
            failure.error
        ),
    }
    Outcome::Failed {
        error: failure.error,
        retry_at,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_up_to_the_cap() {
        let timing = DeliveryTiming::default();
        let delays: Vec<u64> = (1..=9).map(|n| timing.delay(n).as_secs()).collect();
        assert_eq!(delays, [5, 10, 20, 40, 80, 160, 320, 600, 600]);
        assert_eq!(timing.delay(200).as_secs(), 600);
    }

    #[test]
    fn signature_is_the_hmac_of_timestamp_dot_body() {
        assert_eq!(
            signature("Jefe", "1700000000", r#"{"a":1}"#),
            "sha256=fa5f6481efc59da48b19c9dc10196c9953e5651f8304b3a318b6b87d70272e0a"
        );
    }

    #[test]
    fn long_typed_messages_lose_their_payload_and_long_text() {
        let short = r#"{"id":"msg_1","payload":{"a":1}}"#;
        assert_eq!(typed(short, "msg_1", false), short);

        let long = serde_json::json!({
            "id": "msg_1",
            "version": 3,
            "title": "t",
            "body": "b".repeat(5000),
            "payload": { "blob": "x".repeat(MAX_TYPED) },
        })
        .to_string();
        let typed: serde_json::Value = serde_json::from_str(&typed(&long, "msg_1", false)).unwrap();
        assert_eq!(typed["id"], "msg_1");
        assert_eq!(typed["version"], 3);
        assert_eq!(typed["truncated"], true);
        assert!(typed.get("payload").is_none());
        assert_eq!(
            typed["body"].as_str().unwrap().chars().count(),
            MAX_TYPED_FIELD + 1
        );
    }

    #[test]
    fn a_long_title_or_answer_falls_back_to_what_identifies_it() {
        let message = serde_json::json!({
            "id": "msg_1",
            "version": 3,
            "status": "triage",
            "forwarded": true,
            "title": "t".repeat(140 * 1024),
            "questions": [{ "id": "q1", "prompt": "p".repeat(10) }],
        })
        .to_string();
        let line = terminal::inbox_line(&typed(&message, "msg_1", false));
        assert!(line.len() <= MAX_TYPED, "{} bytes", line.len());
        let shown: serde_json::Value =
            serde_json::from_str(line.strip_prefix(terminal::INBOX_PREFIX).unwrap()).unwrap();
        assert_eq!(
            shown,
            serde_json::json!({
                "id": "msg_1", "version": 3, "status": "triage", "forwarded": true, "truncated": true
            })
        );

        let reply = serde_json::json!({
            "in_reply_to": "msg_1",
            "from": { "kind": "user" },
            "resolution": "answered",
            "answers": [{ "question": "q1", "other": "<$".repeat(40 * 1024) }],
            "reply_to": "hc-inbox-cli reply msg_1 --text …",
        })
        .to_string();
        let line = terminal::inbox_line(&typed(&reply, "msg_1", true));
        assert!(line.len() <= MAX_TYPED, "{} bytes", line.len());
        let shown: serde_json::Value =
            serde_json::from_str(line.strip_prefix(terminal::INBOX_PREFIX).unwrap()).unwrap();
        assert_eq!(shown["in_reply_to"], "msg_1");
        assert_eq!(shown["reply_to"], "hc-inbox-cli reply msg_1 --text …");
        assert_eq!(shown["resolution"], "answered");
        assert_eq!(shown["truncated"], true);
        assert!(shown.get("answers").is_none());
    }

    #[test]
    fn a_payload_only_raw_json_decodes_keeps_what_identifies_the_message() {
        let payload = format!("{{\"huge\":1e400,\"pad\":\"{}\"}}", "p".repeat(20 * 1024));
        assert!(serde_json::from_str::<serde_json::Value>(&payload).is_err());
        let title = "t".repeat(20 * 1024);
        let message = format!(
            "{{\"id\":\"msg_1\",\"version\":2,\"title\":\"{title}\",\"payload\":{payload}}}"
        );
        let shown = |line: String| -> serde_json::Value {
            assert!(line.len() <= MAX_TYPED, "{} bytes", line.len());
            serde_json::from_str(line.strip_prefix(terminal::INBOX_PREFIX).unwrap()).unwrap()
        };
        assert_eq!(
            shown(terminal::inbox_line(&typed(&message, "msg_1", false))),
            serde_json::json!({ "id": "msg_1", "version": 2, "truncated": true })
        );

        let small = format!("{{\"id\":\"msg_1\",\"body\":\"b\",\"payload\":{payload}}}");
        assert_eq!(
            shown(terminal::inbox_line(&typed(&small, "msg_1", false))),
            serde_json::json!({ "id": "msg_1", "body": "b", "truncated": true })
        );

        assert_eq!(
            shown(terminal::inbox_line(&typed(
                &"x".repeat(MAX_TYPED),
                "msg_9",
                true
            ))),
            serde_json::json!({ "in_reply_to": "msg_9", "truncated": true })
        );
    }

    #[test]
    fn typed_inbox_line_matches_typed_at_exact_limit_and_truncation_tiers() {
        let overhead = terminal::INBOX_PREFIX.len() + r#"{"id":"msg_1","t":""}"#.len();
        let exact = format!(
            r#"{{"id":"msg_1","t":"{}"}}"#,
            "a".repeat(MAX_TYPED - overhead)
        );
        assert_eq!(terminal::inbox_line(&exact).len(), MAX_TYPED);
        assert_eq!(typed(&exact, "msg_1", false), exact);
        assert_eq!(
            typed_inbox_line(&exact, "msg_1", false),
            terminal::inbox_line(&exact)
        );

        let one_over = format!(
            r#"{{"id":"msg_1","t":"{}"}}"#,
            "a".repeat(MAX_TYPED - overhead + 1)
        );
        assert_eq!(
            typed_inbox_line(&one_over, "msg_1", false),
            terminal::inbox_line(&typed(&one_over, "msg_1", false))
        );
        let parsed: serde_json::Value =
            serde_json::from_str(&typed(&one_over, "msg_1", false)).unwrap();
        assert_eq!(
            parsed,
            serde_json::json!({ "id": "msg_1", "truncated": true })
        );

        let escaped_over = format!(
            r#"{{"id":"msg_1","t":"{}"}}"#,
            "<".repeat((MAX_TYPED - overhead) / 6 + 1)
        );
        assert!(escaped_over.len() < MAX_TYPED);
        assert!(terminal::inbox_line(&escaped_over).len() > MAX_TYPED);
        let line = typed_inbox_line(&escaped_over, "msg_1", false);
        assert!(line.len() <= MAX_TYPED);
        assert_eq!(
            line,
            terminal::inbox_line(&typed(&escaped_over, "msg_1", false))
        );
        let parsed: serde_json::Value =
            serde_json::from_str(line.strip_prefix(terminal::INBOX_PREFIX).unwrap()).unwrap();
        assert_eq!(
            parsed,
            serde_json::json!({ "id": "msg_1", "truncated": true })
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_warning_from_a_program_that_delivered_is_kept() {
        let mut warns = Command::new("/bin/sh");
        warns.args(["-c", "echo 'hc-bot: warning: triage is blocked' >&2"]);
        assert_eq!(
            run(warns, None).await.unwrap(),
            Some("hc-bot: warning: triage is blocked".into())
        );
        let mut quiet = Command::new("/bin/sh");
        quiet.args(["-c", "cat >/dev/null"]);
        assert_eq!(run(quiet, Some("{}")).await.unwrap(), None);
        let mut fails = Command::new("/bin/sh");
        fails.args(["-c", "echo nope >&2; exit 1"]);
        assert_eq!(run(fails, None).await.unwrap_err().error, "nope");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_program_that_ignores_or_answers_before_reading_its_input_is_judged_by_its_exit() {
        let large = "x".repeat(1024 * 1024);
        let mut closes = Command::new("/bin/sh");
        closes.args(["-c", "exec 0<&-; sleep 0.1; echo done"]);
        assert_eq!(run(closes, Some(&large)).await.unwrap(), None);
        let mut chatty = Command::new("/bin/sh");
        chatty.args(["-c", "head -c 300000 /dev/zero >&2; cat >/dev/null"]);
        assert!(run(chatty, Some(&large)).await.unwrap().is_some());
        let mut closes_and_fails = Command::new("/bin/sh");
        closes_and_fails.args(["-c", "exec 0<&-; echo nope >&2; exit 1"]);
        assert_eq!(
            run(closes_and_fails, Some(&large)).await.unwrap_err().error,
            "nope"
        );
    }

    #[tokio::test]
    async fn a_refused_record_is_tried_again_and_a_stop_ends_it() {
        let tries = std::sync::atomic::AtomicU32::new(0);
        let (_stop, mut stopped) = watch::channel(false);
        persist(
            || {
                let n = tries.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async move {
                    if n < 2 {
                        Err("disk full".to_owned())
                    } else {
                        Ok(())
                    }
                }
            },
            Duration::from_millis(1),
            &mut stopped,
        )
        .await;
        assert_eq!(tries.load(std::sync::atomic::Ordering::SeqCst), 3);

        let (stop, mut stopped) = watch::channel(false);
        stop.send_replace(true);
        let tries = std::sync::atomic::AtomicU32::new(0);
        persist(
            || {
                tries.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async { Err("disk full".to_owned()) }
            },
            Duration::from_secs(60),
            &mut stopped,
        )
        .await;
        assert_eq!(tries.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn hc_errors_are_read_from_json() {
        assert_eq!(
            error_message(r#"{"error":{"kind":"not_found","message":"no terminal t9"}}"#),
            Some(("no terminal t9".into(), Some("not_found".into())))
        );
        assert_eq!(error_message("plain"), Some(("plain".into(), None)));
        assert_eq!(error_message(""), None);
        assert_eq!(truncate("é".repeat(600)).chars().count(), MAX_ERROR + 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_queue_wakes_only_on_enqueues_attempt_completions_retries_and_shutdown() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use hc_inbox_proto::{Address, AnswerRequest, Op, PublishRequest};

        let dir = tempfile::tempdir().unwrap();
        let fake_hc = dir.path().join("hc");
        let fail_flag = dir.path().join("fail_once");
        std::fs::write(&fail_flag, "1").unwrap();
        std::fs::write(
            &fake_hc,
            format!(
                "#!/bin/sh\nif [ -f '{0}' ]; then rm -f '{0}'; echo busy >&2; exit 1; fi\nexit 0\n",
                fail_flag.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_hc, std::fs::Permissions::from_mode(0o755)).unwrap();

        let store = Arc::new(Store::open(&dir.path().join("inbox.redb")).unwrap());
        let mut deliverer = Deliverer::new(&Config {
            hc: Some(fake_hc),
            hc_bot: Some("/usr/bin/false".into()),
            ..Default::default()
        })
        .unwrap();
        deliverer.set_timing(DeliveryTiming {
            backoff: Duration::from_millis(60),
            max_backoff: Duration::from_millis(200),
            attempts: 3,
            timeout: Duration::from_secs(5),
        });

        let inspections = Arc::new(AtomicUsize::new(0));
        let (stop, stopped) = watch::channel(false);
        let worker = tokio::spawn({
            let deliverer = Arc::new(deliverer);
            let store = store.clone();
            let inspections = inspections.clone();
            async move {
                run_queue_with(deliverer, store, stopped, move || {
                    inspections.fetch_add(1, Ordering::SeqCst);
                })
                .await;
            }
        });

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while inspections.load(Ordering::SeqCst) < 1 {
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        for n in 0..3 {
            let (msg, _) = store
                .publish(PublishRequest {
                    title: format!("notice {n}"),
                    ..Default::default()
                })
                .unwrap();
            store
                .patch(&msg.id, 1, vec![Op::SetTitle(format!("edited {n}"))])
                .unwrap();
            store
                .answer(
                    &msg.id,
                    AnswerRequest {
                        dismiss: true,
                        ..Default::default()
                    },
                )
                .unwrap();
        }
        store.purge(Timestamp::MAX).unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(
            inspections.load(Ordering::SeqCst),
            1,
            "unrelated commits must not wake the delivery worker"
        );

        let (msg, _) = store
            .publish(PublishRequest {
                title: "deliver me".into(),
                subscribers: vec![Address::new(AddressKind::Hc, "t1")],
                ..Default::default()
            })
            .unwrap();
        while !store.deliveries().unwrap().is_empty() {
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
        store
            .publish(PublishRequest {
                title: "another notice".into(),
                ..Default::default()
            })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;

        assert_eq!(
            store.get(&msg.id).unwrap().history.len(),
            3,
            "created + failed attempt + succeeded retry"
        );
        assert_eq!(
            inspections.load(Ordering::SeqCst),
            5,
            "startup + enqueue + first attempt done + retry timer + second attempt done"
        );

        stop.send_replace(true);
        tokio::time::timeout(Duration::from_secs(5), worker)
            .await
            .unwrap()
            .unwrap();
    }
}
