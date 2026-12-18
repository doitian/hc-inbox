use serde::Deserialize;
use wasm_bindgen::JsValue;
use worker::js_sys::{Date as JsDate, Uint8Array};
use worker::worker_sys::WebSocketRequestResponsePair;
use worker::{
    Context, DurableObject, Env, Error, Headers, Method, Request, RequestInit, Response, Result,
    ScheduledTime, State, WebSocket, WebSocketIncomingMessage, WebSocketPair, console_error,
    console_warn, durable_object, event,
};

use crate::channel::{Channels, bearer, same_secret};
use crate::protocol::{
    Item, MAX_BODY, expiry_cutoff, item_id, message_frame, next_alarm_ms, open_frame, parse_ack,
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
    let declared = req
        .headers()
        .get("Content-Length")?
        .and_then(|length| length.trim().parse::<u64>().ok());
    if declared.is_some_and(|length| length > MAX_BODY as u64) {
        return Response::error("body too large", 413);
    }
    let body = req.bytes().await?;
    if body.len() > MAX_BODY {
        return Response::error("body too large", 413);
    }
    let headers = req.headers();
    let verified = channel.verify(
        &secret,
        |name| headers.get(name).ok().flatten(),
        &body,
        now_seconds(),
    );
    if let Err(refusal) = verified {
        return Response::error(refusal.as_str(), 401);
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

/// `CHANNELS` may be an object in `[vars]`, or a JSON string in a var or a secret.
fn channels(env: &Env) -> std::result::Result<Channels, String> {
    if let Ok(channels) = env.object_var::<Channels>(CHANNELS) {
        channels.check()?;
        return Ok(channels);
    }
    match env.var(CHANNELS) {
        Ok(json) => Channels::parse(&json.to_string()),
        Err(_) => Ok(Channels::default()),
    }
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
            let body = req.bytes().await?;
            let id = self.push(channel, &body).await?;
            return Ok(Response::from_json(&serde_json::json!({ "id": id }))?.with_status(202));
        }
        if path == "/subscribe" {
            return self.subscribe();
        }
        Response::error("not found", 404)
    }

    async fn websocket_message(
        &self,
        _ws: WebSocket,
        message: WebSocketIncomingMessage,
    ) -> Result<()> {
        if let WebSocketIncomingMessage::String(text) = message
            && let Some(seq) = parse_ack(&text)
        {
            self.state
                .storage()
                .sql()
                .exec("DELETE FROM items WHERE seq <= ?", vec![seq.into()])?;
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
    async fn push(&self, channel: &str, body: &[u8]) -> Result<String> {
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
            body: String::from_utf8_lossy(body).into_owned(),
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
        let frame = message_frame(&item);
        for socket in self.state.get_websockets() {
            if let Err(err) = socket.send_with_str(&frame) {
                console_warn!("sending item {} live: {err}", item.seq);
            }
        }
        if self.state.storage().get_alarm().await?.is_none() {
            self.set_alarm(item.time).await?;
        }
        Ok(item.id)
    }

    /// Accepts a hibernating subscriber and replays everything unacknowledged, in order.
    fn subscribe(&self) -> Result<Response> {
        let pair = WebSocketPair::new()?;
        self.state.accept_web_socket(&pair.server);
        pair.server.send_with_str(open_frame(now_seconds()))?;
        let items = self
            .state
            .storage()
            .sql()
            .exec(
                "SELECT seq, id, time, channel, body FROM items ORDER BY seq",
                None,
            )?
            .next::<Item>();
        for item in items {
            pair.server.send_with_str(message_frame(&item?))?;
        }
        Response::from_websocket(pair.client)
    }

    async fn set_alarm(&self, oldest: i64) -> Result<()> {
        let at = JsDate::new(&JsValue::from_f64(next_alarm_ms(oldest) as f64));
        self.state.storage().set_alarm(ScheduledTime::new(at)).await
    }
}
