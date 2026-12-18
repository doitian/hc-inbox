use futures_util::StreamExt as _;
use serde::{Deserialize, Serialize};
use wasm_bindgen::JsValue;
use worker::js_sys::{Date as JsDate, Reflect, Uint8Array};
use worker::worker_sys::WebSocketRequestResponsePair;
use worker::{
    Context, DurableObject, Env, Error, Headers, Method, Request, RequestInit, Response, Result,
    ScheduledTime, State, WebSocket, WebSocketIncomingMessage, WebSocketPair, console_error,
    console_warn, durable_object, event,
};

use crate::channel::{Binding, Channel, Channels, bearer, same_secret};
use crate::protocol::{
    Item, MAX_BODY, OPEN_FRAME, WINDOW_ITEMS, expiry_cutoff, item_id, message_frame, next_alarm_ms,
    parse_ack, window,
};

const INBOX: &str = "INBOX";
const CHANNELS: &str = "CHANNELS";
const SUBSCRIBE_TOKEN: &str = "SUBSCRIBE_TOKEN";

#[event(fetch)]
async fn fetch(req: Request, env: Env, _ctx: Context) -> Result<Response> {
    let path = req.path();
    if let Some(channel) = path.strip_prefix("/hook/") {
        let channel = channel.to_string();
        return hook(req, &env, &channel).await;
    }
    if path == "/subscribe" {
        return subscribe(req, &env).await;
    }
    Response::error("not found", 404)
}

async fn hook(mut req: Request, env: &Env, name: &str) -> Result<Response> {
    if req.method() != Method::Post {
        let headers = Headers::new();
        headers.set("Allow", "POST")?;
        return Ok(Response::error("method not allowed", 405)?.with_headers(headers));
    }
    let channels = match channels(env) {
        Ok(channels) => channels,
        Err(err) => {
            console_error!("{CHANNELS} is invalid: {err}");
            return Response::error("the worker is misconfigured", 500);
        }
    };
    let Some(channel) = channels.get(name) else {
        return Response::error("unknown channel", 404);
    };
    let Some(secret) = secret(env, channel.secret_name()) else {
        console_error!(
            "channel {name}: the secret {} is not set",
            channel.secret_name()
        );
        return Response::error("the worker is misconfigured", 500);
    };
    let headers = req.headers().clone();
    let verify = |body: &[u8]| {
        channel.verify(
            &secret,
            |name| headers.get(name).ok().flatten(),
            body,
            now_seconds(),
        )
    };
    // A bearer token doesn't depend on the body, so it is checked before reading any.
    let early = matches!(channel, Channel::Bearer { .. });
    if early && let Err(refusal) = verify(&[]) {
        return Response::error(refusal.as_str(), 401);
    }
    let declared = headers
        .get("Content-Length")?
        .and_then(|length| length.trim().parse::<u64>().ok());
    if declared.is_some_and(|length| length > MAX_BODY as u64) {
        return Response::error("body too large", 413);
    }
    let Some(body) = read_body(&mut req).await? else {
        return Response::error("body too large", 413);
    };
    if !early && let Err(refusal) = verify(&body) {
        return Response::error(refusal.as_str(), 401);
    }
    if std::str::from_utf8(&body).is_err() {
        return Response::error("the body must be UTF-8 text", 415);
    }
    let mut init = RequestInit::new();
    init.with_method(Method::Post)
        .with_body(Some(Uint8Array::from(body.as_slice()).into()));
    let push = Request::new_with_init(&format!("https://inbox/push/{name}"), &init)?;
    inbox(env)?.fetch_with_request(push).await
}

async fn subscribe(req: Request, env: &Env) -> Result<Response> {
    let Some(token) = secret(env, SUBSCRIBE_TOKEN) else {
        console_error!("the secret {SUBSCRIBE_TOKEN} is not set");
        return Response::error("the worker is misconfigured", 500);
    };
    let authorization = req.headers().get("Authorization")?.unwrap_or_default();
    if !bearer(&authorization).is_some_and(|given| same_secret(given, &token)) {
        return Response::error("unauthorized", 401);
    }
    let upgrade = req.headers().get("Upgrade")?.unwrap_or_default();
    if !upgrade.eq_ignore_ascii_case("websocket") {
        return Response::error("expected a WebSocket upgrade", 426);
    }
    inbox(env)?.fetch_with_request(req).await
}

/// The body, read until it ends or passes [`MAX_BODY`]: `None` then.
async fn read_body(req: &mut Request) -> Result<Option<Vec<u8>>> {
    if req.inner().body().is_none() {
        return Ok(Some(Vec::new()));
    }
    let mut stream = req.stream()?;
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if body.len() + chunk.len() > MAX_BODY {
            return Ok(None);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Some(body))
}

/// `CHANNELS` may be an object in `[vars]`, or a JSON string in a var or a secret.
fn channels(env: &Env) -> std::result::Result<Channels, String> {
    let value = Reflect::get(env.as_ref(), &JsValue::from_str(CHANNELS))
        .map_err(|err| format!("reading {CHANNELS}: {err:?}"))?;
    let binding = if value.is_undefined() || value.is_null() {
        Binding::Unset
    } else if let Some(json) = value.as_string() {
        Binding::Json(json)
    } else {
        Binding::Object(
            env.object_var::<Channels>(CHANNELS)
                .map_err(|err| err.to_string()),
        )
    };
    binding.channels()
}

fn secret(env: &Env, name: &str) -> Option<String> {
    let value = env.var(name).ok()?.to_string();
    (!value.is_empty()).then_some(value)
}

fn inbox(env: &Env) -> Result<worker::Stub> {
    env.durable_object(INBOX)?.get_by_name("inbox")
}

fn now_ms() -> i64 {
    worker::Date::now().as_millis() as i64
}

fn now_seconds() -> i64 {
    now_ms() / 1000
}

/// What a subscriber socket keeps across hibernation.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Subscription {
    /// The highest sequence number sent on this socket.
    sent: i64,
}

impl Subscription {
    fn of(socket: &WebSocket) -> Result<Self> {
        Ok(socket.deserialize_attachment()?.unwrap_or_default())
    }
}

/// Every channel's queue, in one object, so a single subscription and one sequence of acks
/// cover them all.
#[durable_object]
pub struct Inbox {
    state: State,
}

impl DurableObject for Inbox {
    fn new(state: State, _env: Env) -> Self {
        let created = state.storage().sql().exec(
            "CREATE TABLE IF NOT EXISTS items (
                seq INTEGER PRIMARY KEY AUTOINCREMENT,
                id TEXT NOT NULL,
                time INTEGER NOT NULL,
                channel TEXT NOT NULL,
                body TEXT NOT NULL
            )",
            None,
        );
        if let Err(err) = created {
            console_error!("creating the items table: {err}");
        }
        match WebSocketRequestResponsePair::new("ping", "pong") {
            Ok(pair) => state.set_websocket_auto_response(&pair),
            Err(err) => console_error!("setting the ping auto-response: {err:?}"),
        }
        Self { state }
    }

    async fn fetch(&self, mut req: Request) -> Result<Response> {
        let path = req.path();
        if let Some(channel) = path.strip_prefix("/push/") {
            // `text()` would drop a leading byte order mark; the body is kept exactly.
            let Ok(body) = String::from_utf8(req.bytes().await?) else {
                return Response::error("the body must be UTF-8 text", 415);
            };
            let id = self.push(channel, body).await?;
            return Ok(Response::from_json(&serde_json::json!({ "id": id }))?.with_status(202));
        }
        if path == "/subscribe" {
            return self.subscribe();
        }
        Response::error("not found", 404)
    }

    async fn websocket_message(
        &self,
        ws: WebSocket,
        message: WebSocketIncomingMessage,
    ) -> Result<()> {
        if let WebSocketIncomingMessage::String(text) = message
            && let Some(seq) = parse_ack(&text)
        {
            // An ack covers only what this subscriber was sent.
            let seq = seq.min(Subscription::of(&ws)?.sent);
            self.state
                .storage()
                .sql()
                .exec("DELETE FROM items WHERE seq <= ?", vec![seq.into()])?;
            self.pump(&ws)?;
        }
        Ok(())
    }

    async fn websocket_close(
        &self,
        ws: WebSocket,
        code: usize,
        reason: String,
        _was_clean: bool,
    ) -> Result<()> {
        // 1005 and 1006 only report a close without a code; they can't be sent.
        let code = u16::try_from(code)
            .ok()
            .filter(|code| !matches!(code, 1005 | 1006));
        let _ = ws.close(code.or(Some(1000)), Some(reason));
        Ok(())
    }

    async fn websocket_error(&self, _ws: WebSocket, error: Error) -> Result<()> {
        console_warn!("subscriber socket error: {error}");
        Ok(())
    }

    async fn alarm(&self) -> Result<Response> {
        let sql = self.state.storage().sql();
        sql.exec(
            "DELETE FROM items WHERE time < ?",
            vec![expiry_cutoff(now_seconds()).into()],
        )?;
        #[derive(Deserialize)]
        struct Oldest {
            time: Option<i64>,
        }
        let oldest: Oldest = sql
            .exec("SELECT MIN(time) AS time FROM items", None)?
            .one()?;
        if let Some(time) = oldest.time {
            self.set_alarm(time).await?;
        }
        Response::empty()
    }
}

impl Inbox {
    async fn push(&self, channel: &str, body: String) -> Result<String> {
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).map_err(|err| Error::RustError(err.to_string()))?;
        #[derive(Deserialize)]
        struct Inserted {
            seq: i64,
        }
        let mut item = Item {
            seq: 0,
            id: item_id(random),
            time: now_seconds(),
            channel: channel.to_string(),
            body,
        };
        let inserted: Inserted = self
            .state
            .storage()
            .sql()
            .exec(
                "INSERT INTO items (id, time, channel, body) VALUES (?, ?, ?, ?) RETURNING seq",
                vec![
                    item.id.as_str().into(),
                    item.time.into(),
                    item.channel.as_str().into(),
                    item.body.as_str().into(),
                ],
            )?
            .one()?;
        item.seq = inserted.seq;
        for socket in self.state.get_websockets() {
            if let Err(err) = self.pump(&socket) {
                console_warn!("sending item {} live: {err}", item.seq);
            }
        }
        if self.state.storage().get_alarm().await?.is_none() {
            self.set_alarm(item.time).await?;
        }
        Ok(item.id)
    }

    /// Accepts a hibernating subscriber and starts replaying everything unacknowledged.
    fn subscribe(&self) -> Result<Response> {
        let pair = WebSocketPair::new()?;
        self.state.accept_web_socket(&pair.server);
        pair.server.serialize_attachment(Subscription { sent: 0 })?;
        pair.server.send_with_str(OPEN_FRAME)?;
        self.pump(&pair.server)?;
        Response::from_websocket(pair.client)
    }

    /// Sends `socket` the next items after those it was sent, in order, as far as its window
    /// allows. Called on connect, on every ack and on every new item, so new items never pass
    /// older ones still waiting for room.
    fn pump(&self, socket: &WebSocket) -> Result<()> {
        let mut subscription = Subscription::of(socket)?;
        let sql = self.state.storage().sql();
        #[derive(Deserialize)]
        struct InFlight {
            items: i64,
            bytes: Option<i64>,
        }
        let in_flight: InFlight = sql
            .exec(
                "SELECT COUNT(*) AS items, SUM(length(CAST(body AS BLOB))) AS bytes
                 FROM items WHERE seq <= ?",
                vec![subscription.sent.into()],
            )?
            .one()?;
        let in_flight_items = usize::try_from(in_flight.items).unwrap_or(0);
        let room = WINDOW_ITEMS.saturating_sub(in_flight_items);
        if room == 0 {
            return Ok(());
        }
        #[derive(Deserialize)]
        struct Next {
            seq: i64,
            size: i64,
        }
        let next: Vec<Next> = sql
            .exec(
                "SELECT seq, length(CAST(body AS BLOB)) AS size FROM items
                 WHERE seq > ? ORDER BY seq LIMIT ?",
                vec![subscription.sent.into(), (room as i64).into()],
            )?
            .to_array()?;
        let sizes: Vec<usize> = next
            .iter()
            .map(|n| usize::try_from(n.size).unwrap_or(0))
            .collect();
        let count = window(
            in_flight_items,
            usize::try_from(in_flight.bytes.unwrap_or(0)).unwrap_or(0),
            &sizes,
        );
        let Some(last) = count.checked_sub(1).map(|i| next[i].seq) else {
            return Ok(());
        };
        let items = sql
            .exec(
                "SELECT seq, id, time, channel, body FROM items
                 WHERE seq > ? AND seq <= ? ORDER BY seq",
                vec![subscription.sent.into(), last.into()],
            )?
            .next::<Item>();
        let mut result = Ok(());
        for item in items {
            let item = item?;
            if let Err(err) = socket.send_with_str(message_frame(&item)) {
                result = Err(err);
                break;
            }
            subscription.sent = item.seq;
        }
        socket.serialize_attachment(&subscription)?;
        result
    }

    async fn set_alarm(&self, oldest: i64) -> Result<()> {
        let at = JsDate::new(&JsValue::from_f64(next_alarm_ms(oldest) as f64));
        self.state.storage().set_alarm(ScheduledTime::new(at)).await
    }
}
