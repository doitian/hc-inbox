//! A client for the server's API over its local socket or TCP. [`Client`] is async (tokio);
//! [`blocking::Client`] runs it on its own single-threaded runtime.

use std::io;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::client::conn::http1;
use hyper::header::{ACCEPT, AUTHORIZATION, CONNECTION, CONTENT_TYPE, HOST};
use hyper::{Method, Request, Response, Version};
use hyper_util::rt::TokioIo;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::net::TcpStream;

use crate::api::{
    AnswerRequest, ErrorBody, Event, EventsQuery, Health, HealthQuery, LinearRequest, ListQuery,
    ListResponse, PatchRequest, PublishRequest, ReplyRequest,
};
use crate::endpoint::{Endpoint, EndpointError};
use crate::model::Message;
use crate::sse::SseParser;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Endpoint(#[from] EndpointError),
    #[error("cannot connect to the hc-inbox server at {endpoint}: {source}")]
    Connect { endpoint: String, source: io::Error },
    #[error("invalid request: {0}")]
    Request(#[from] hyper::http::Error),
    #[error("HTTP: {0}")]
    Http(#[from] hyper::Error),
    #[error("server answered {status}: {error}")]
    Api {
        status: u16,
        error: String,
        current: Option<Box<Message>>,
    },
    #[error("unexpected response: {0}")]
    Decode(#[from] serde_json::Error),
}

impl Error {
    pub fn status(&self) -> Option<u16> {
        match self {
            Error::Api { status, .. } => Some(*status),
            _ => None,
        }
    }

    /// Whether the request's `if_version` was stale; [`Error::current`] then has the message.
    pub fn is_conflict(&self) -> bool {
        self.status() == Some(409)
    }

    pub fn current(&self) -> Option<&Message> {
        match self {
            Error::Api { current, .. } => current.as_deref(),
            _ => None,
        }
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

const MAX_IDLE_CONNECTIONS: usize = 4;
const IDLE_CONNECTION_TTL: Duration = Duration::from_secs(30);

#[derive(Debug)]
struct IdleConnection {
    sender: http1::SendRequest<Full<Bytes>>,
    idle_since: Instant,
}

#[derive(Debug, Clone)]
pub struct Client {
    endpoint: Endpoint,
    pool: Arc<Mutex<Vec<IdleConnection>>>,
    idle_ttl: Duration,
}

impl Client {
    pub fn new(endpoint: Endpoint) -> Self {
        Self {
            endpoint,
            pool: Arc::new(Mutex::new(Vec::new())),
            idle_ttl: IDLE_CONNECTION_TTL,
        }
    }

    #[cfg(test)]
    fn with_idle_ttl(mut self, idle_ttl: Duration) -> Self {
        self.idle_ttl = idle_ttl;
        self
    }

    /// See [`Endpoint::from_env`].
    pub fn from_env() -> Result<Self> {
        Ok(Self::new(Endpoint::from_env()?))
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    pub async fn health(&self) -> Result<Health> {
        self.call(Method::GET, "/v1/health", None::<&()>).await
    }

    pub async fn health_wait(&self, query: &HealthQuery) -> Result<Health> {
        let query = serde_urlencoded::to_string(query).expect("a flat query always encodes");
        let path = if query.is_empty() {
            "/v1/health".to_string()
        } else {
            format!("/v1/health?{query}")
        };
        self.call(Method::GET, &path, None::<&()>).await
    }

    pub async fn publish(&self, request: &PublishRequest) -> Result<Message> {
        self.call(Method::POST, "/v1/messages", Some(request)).await
    }

    pub async fn list(&self, query: &ListQuery) -> Result<Vec<Message>> {
        let query = serde_urlencoded::to_string(query).expect("a flat query always encodes");
        let path = if query.is_empty() {
            "/v1/messages".to_string()
        } else {
            format!("/v1/messages?{query}")
        };
        let response: ListResponse = self.call(Method::GET, &path, None::<&()>).await?;
        Ok(response.messages)
    }

    pub async fn get(&self, id: &str) -> Result<Message> {
        self.call(Method::GET, &message_path(id, ""), None::<&()>)
            .await
    }

    /// Fails with a 409 [`Error::Api`] when `if_version` is stale.
    pub async fn patch(&self, id: &str, request: &PatchRequest) -> Result<Message> {
        self.call(Method::PATCH, &message_path(id, ""), Some(request))
            .await
    }

    pub async fn answer(&self, id: &str, request: &AnswerRequest) -> Result<Message> {
        self.call(Method::POST, &message_path(id, "/answers"), Some(request))
            .await
    }

    pub async fn reply(&self, id: &str, request: &ReplyRequest) -> Result<Message> {
        self.call(Method::POST, &message_path(id, "/replies"), Some(request))
            .await
    }

    pub async fn track_linear(&self, id: &str, request: &LinearRequest) -> Result<Message> {
        self.call(Method::POST, &message_path(id, "/linear"), Some(request))
            .await
    }

    pub async fn unlink_linear(&self, id: &str, request: &LinearRequest) -> Result<Message> {
        let query = serde_urlencoded::to_string(request).expect("a flat query always encodes");
        let base = message_path(id, "/linear");
        let path = if query.is_empty() {
            base
        } else {
            format!("{base}?{query}")
        };
        self.call(Method::DELETE, &path, None::<&()>).await
    }

    /// Follows the event stream. `after: Some(0)` replays every event first; `None` sends only
    /// new ones. To resume after a disconnect, pass the last `seq` received.
    pub async fn events(&self, after: Option<u64>) -> Result<EventStream> {
        self.events_with(&EventsQuery {
            after,
            ..Default::default()
        })
        .await
    }

    pub async fn events_with(&self, query: &EventsQuery) -> Result<EventStream> {
        let query = serde_urlencoded::to_string(query).expect("a flat query always encodes");
        let path = if query.is_empty() {
            "/v1/events".to_string()
        } else {
            format!("/v1/events?{query}")
        };
        let request = self.request(Method::GET, &path, None)?;
        let mut sender = self.connect().await?;
        let response = sender.send_request(request).await?;
        let status = response.status();
        let body = response.into_body();
        if !status.is_success() {
            let bytes = body.collect().await?.to_bytes();
            return Err(error_from(status.as_u16(), &bytes));
        }
        Ok(EventStream {
            body,
            parser: SseParser::default(),
        })
    }

    async fn call<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<&impl Serialize>,
    ) -> Result<T> {
        let body = body.map(serde_json::to_vec).transpose()?.map(Bytes::from);
        let (mut sender, reused) = self.checkout().await?;
        let request = self.request(method.clone(), path, body.clone())?;
        let response = match sender.try_send_request(request).await {
            Ok(response) => response,
            Err(err) => {
                let unsent = err.message().is_some();
                let err = err.into_error();
                let can_retry = reused
                    && (unsent || (method == Method::GET && is_reusable_connection_error(&err)));
                if can_retry {
                    drop(sender);
                    sender = self.connect().await?;
                    let request = self.request(method, path, body)?;
                    sender.send_request(request).await?
                } else {
                    return Err(err.into());
                }
            }
        };
        let status = response.status();
        let keep_alive = should_keep_alive(&response);
        let bytes = response.into_body().collect().await?.to_bytes();
        if keep_alive {
            self.checkin(sender);
        }
        if !status.is_success() {
            return Err(error_from(status.as_u16(), &bytes));
        }
        Ok(serde_json::from_slice(&bytes)?)
    }

    fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<Bytes>,
    ) -> Result<Request<Full<Bytes>>> {
        let host = match &self.endpoint {
            Endpoint::Tcp { authority, .. } => authority.as_str(),
            Endpoint::Local(_) => "localhost",
        };
        let mut builder = Request::builder()
            .method(method)
            .uri(path)
            .header(HOST, host)
            .header(ACCEPT, "application/json, text/event-stream");
        if let Endpoint::Tcp {
            token: Some(token), ..
        } = &self.endpoint
        {
            builder = builder.header(AUTHORIZATION, format!("Bearer {token}"));
        }
        let body = match body {
            Some(body) => {
                builder = builder.header(CONTENT_TYPE, "application/json");
                Full::new(body)
            }
            None => Full::default(),
        };
        Ok(builder.body(body)?)
    }

    async fn connect(&self) -> Result<http1::SendRequest<Full<Bytes>>> {
        let connect_error = |source| Error::Connect {
            endpoint: self.endpoint.to_string(),
            source,
        };
        match &self.endpoint {
            Endpoint::Local(path) => {
                let stream = crate::local::connect(path).await.map_err(connect_error)?;
                handshake(stream).await
            }
            Endpoint::Tcp { authority, .. } => {
                let stream = TcpStream::connect(authority.as_str())
                    .await
                    .map_err(connect_error)?;
                handshake(stream).await
            }
        }
    }

    async fn checkout(&self) -> Result<(http1::SendRequest<Full<Bytes>>, bool)> {
        let has_idle = {
            let now = Instant::now();
            let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
            pool.retain(|conn| {
                !conn.sender.is_closed()
                    && now.saturating_duration_since(conn.idle_since) < self.idle_ttl
            });
            !pool.is_empty()
        };
        if has_idle {
            // Let a previously parked runtime (e.g. blocking::Client) poll the I/O driver and
            // spawned connection tasks so peer-closed sockets are detected before sending.
            tokio::task::yield_now().await;
            tokio::task::yield_now().await;
        }
        while let Some(mut conn) = self.take_idle() {
            if conn.sender.is_closed() || conn.idle_since.elapsed() >= self.idle_ttl {
                continue;
            }
            if conn.sender.ready().await.is_ok() {
                return Ok((conn.sender, true));
            }
        }
        Ok((self.connect().await?, false))
    }

    fn take_idle(&self) -> Option<IdleConnection> {
        self.pool.lock().unwrap_or_else(|e| e.into_inner()).pop()
    }

    fn checkin(&self, sender: http1::SendRequest<Full<Bytes>>) {
        if sender.is_closed() || self.idle_ttl.is_zero() {
            return;
        }
        let now = Instant::now();
        let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        pool.retain(|conn| {
            !conn.sender.is_closed()
                && now.saturating_duration_since(conn.idle_since) < self.idle_ttl
        });
        if pool.len() < MAX_IDLE_CONNECTIONS {
            pool.push(IdleConnection {
                sender,
                idle_since: now,
            });
        }
    }
}

fn should_keep_alive<B>(response: &Response<B>) -> bool {
    let mut has_close = false;
    let mut has_keep_alive = false;
    for value in response.headers().get_all(CONNECTION) {
        if let Ok(text) = value.to_str() {
            for token in text.split(',') {
                let token = token.trim();
                if token.eq_ignore_ascii_case("close") {
                    has_close = true;
                } else if token.eq_ignore_ascii_case("keep-alive") {
                    has_keep_alive = true;
                }
            }
        }
    }
    if has_close {
        return false;
    }
    response.version() >= Version::HTTP_11 || has_keep_alive
}

fn is_reusable_connection_error(err: &hyper::Error) -> bool {
    if err.is_closed() || err.is_incomplete_message() || err.is_canceled() {
        return true;
    }
    let mut source: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(err);
    while let Some(cause) = source {
        if let Some(io_err) = cause.downcast_ref::<io::Error>() {
            return matches!(
                io_err.kind(),
                io::ErrorKind::BrokenPipe
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::NotConnected
            );
        }
        source = cause.source();
    }
    false
}

async fn handshake<S>(stream: S) -> Result<http1::SendRequest<Full<Bytes>>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (sender, connection) = http1::handshake(TokioIo::new(stream)).await?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    Ok(sender)
}

fn error_from(status: u16, bytes: &[u8]) -> Error {
    match serde_json::from_slice::<ErrorBody>(bytes) {
        Ok(body) => Error::Api {
            status,
            error: body.error,
            current: body.current,
        },
        Err(_) => Error::Api {
            status,
            error: String::from_utf8_lossy(bytes).trim().to_string(),
            current: None,
        },
    }
}

fn message_path(id: &str, suffix: &str) -> String {
    let mut path = String::from("/v1/messages/");
    for byte in id.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            path.push(byte as char);
        } else {
            path.push_str(&format!("%{byte:02X}"));
        }
    }
    path.push_str(suffix);
    path
}

/// The open event stream. It ends when the server closes it, for example when it shuts down.
#[derive(Debug)]
pub struct EventStream {
    body: Incoming,
    parser: SseParser,
}

impl EventStream {
    pub async fn next(&mut self) -> Option<Result<Event>> {
        loop {
            if let Some(event) = self.parser.next_event() {
                return Some(serde_json::from_str(&event.data).map_err(Error::from));
            }
            match self.body.frame().await? {
                Ok(frame) => {
                    if let Ok(data) = frame.into_data() {
                        self.parser.push(&data);
                    }
                }
                Err(err) => return Some(Err(err.into())),
            }
        }
    }
}

pub mod blocking {
    //! The same client, blocking. Don't call it from inside a tokio runtime.

    use std::sync::Arc;
    use std::time::Instant;

    use tokio::runtime::Runtime;

    use super::{Error, Result};
    use crate::api::{
        AnswerRequest, Event, EventsQuery, Health, HealthQuery, LinearRequest, ListQuery,
        PatchRequest, PublishRequest, ReplyRequest,
    };
    use crate::endpoint::Endpoint;
    use crate::model::Message;

    #[derive(Debug)]
    pub enum NextEvent {
        Event(Result<Event>),
        End,
        TimedOut,
    }

    #[derive(Debug, Clone)]
    pub struct Client {
        inner: super::Client,
        runtime: Arc<Runtime>,
    }

    impl Client {
        pub fn new(endpoint: Endpoint) -> std::io::Result<Self> {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_io()
                .enable_time()
                .build()?;
            Ok(Self {
                inner: super::Client::new(endpoint),
                runtime: Arc::new(runtime),
            })
        }

        pub fn from_env() -> Result<Self> {
            let endpoint = Endpoint::from_env()?;
            Self::new(endpoint.clone()).map_err(|source| Error::Connect {
                endpoint: endpoint.to_string(),
                source,
            })
        }

        pub fn endpoint(&self) -> &Endpoint {
            self.inner.endpoint()
        }

        pub fn health(&self) -> Result<Health> {
            self.runtime.block_on(self.inner.health())
        }

        pub fn health_wait(&self, query: &HealthQuery) -> Result<Health> {
            self.runtime.block_on(self.inner.health_wait(query))
        }

        pub fn publish(&self, request: &PublishRequest) -> Result<Message> {
            self.runtime.block_on(self.inner.publish(request))
        }

        pub fn list(&self, query: &ListQuery) -> Result<Vec<Message>> {
            self.runtime.block_on(self.inner.list(query))
        }

        pub fn get(&self, id: &str) -> Result<Message> {
            self.runtime.block_on(self.inner.get(id))
        }

        pub fn patch(&self, id: &str, request: &PatchRequest) -> Result<Message> {
            self.runtime.block_on(self.inner.patch(id, request))
        }

        pub fn answer(&self, id: &str, request: &AnswerRequest) -> Result<Message> {
            self.runtime.block_on(self.inner.answer(id, request))
        }

        pub fn reply(&self, id: &str, request: &ReplyRequest) -> Result<Message> {
            self.runtime.block_on(self.inner.reply(id, request))
        }

        pub fn track_linear(&self, id: &str, request: &LinearRequest) -> Result<Message> {
            self.runtime.block_on(self.inner.track_linear(id, request))
        }

        pub fn unlink_linear(&self, id: &str, request: &LinearRequest) -> Result<Message> {
            self.runtime.block_on(self.inner.unlink_linear(id, request))
        }

        pub fn events(&self, after: Option<u64>) -> Result<Events> {
            self.events_with(&EventsQuery {
                after,
                ..Default::default()
            })
        }

        pub fn events_with(&self, query: &EventsQuery) -> Result<Events> {
            let inner = self.runtime.block_on(self.inner.events_with(query))?;
            Ok(Events {
                inner,
                runtime: self.runtime.clone(),
            })
        }

        pub fn events_with_deadline(
            &self,
            query: &EventsQuery,
            deadline: Option<Instant>,
        ) -> Result<Option<Events>> {
            let inner = match deadline {
                Some(at) => {
                    let remaining = at.saturating_duration_since(Instant::now());
                    match self.runtime.block_on(async {
                        tokio::time::timeout(remaining, self.inner.events_with(query)).await
                    }) {
                        Ok(result) => result?,
                        Err(_) => return Ok(None),
                    }
                }
                None => self.runtime.block_on(self.inner.events_with(query))?,
            };
            Ok(Some(Events {
                inner,
                runtime: self.runtime.clone(),
            }))
        }
    }

    #[derive(Debug)]
    pub struct Events {
        inner: super::EventStream,
        runtime: Arc<Runtime>,
    }

    impl Events {
        pub fn next_until(&mut self, deadline: Option<Instant>) -> NextEvent {
            match deadline {
                Some(at) => {
                    let remaining = at.saturating_duration_since(Instant::now());
                    match self.runtime.block_on(async {
                        tokio::time::timeout(remaining, self.inner.next()).await
                    }) {
                        Ok(Some(event)) => NextEvent::Event(event),
                        Ok(None) => NextEvent::End,
                        Err(_) => NextEvent::TimedOut,
                    }
                }
                None => match self.runtime.block_on(self.inner.next()) {
                    Some(event) => NextEvent::Event(event),
                    None => NextEvent::End,
                },
            }
        }
    }

    impl Iterator for Events {
        type Item = Result<Event>;

        fn next(&mut self) -> Option<Self::Item> {
            self.runtime.block_on(self.inner.next())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::Notify;

    use super::*;

    const HEALTH_JSON: &str =
        r#"{"version":"test","last_seq":0,"counts":{"new":0,"triage":0,"pending":0,"done":0}}"#;

    async fn read_http_request<S: AsyncRead + Unpin>(stream: &mut S) -> Option<String> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        let header_end = loop {
            let n = stream.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let headers = String::from_utf8_lossy(&buf[..header_end]).into_owned();
        let content_length = headers
            .lines()
            .find_map(|line| {
                let (name, val) = line.split_once(':')?;
                name.trim()
                    .eq_ignore_ascii_case("content-length")
                    .then(|| val.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        while buf.len() < header_end + content_length {
            let n = stream.read(&mut chunk).await.ok()?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        Some(String::from_utf8_lossy(&buf).into_owned())
    }

    async fn write_json_response<S: AsyncWrite + Unpin>(
        stream: &mut S,
        status: &str,
        extra_headers: &str,
        body: &str,
    ) {
        let response = format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n{extra_headers}\r\n{body}",
            body.len()
        );
        stream.write_all(response.as_bytes()).await.unwrap();
    }

    #[test]
    fn message_path_escapes_the_id() {
        assert_eq!(
            message_path("msg_01J", "/answers"),
            "/v1/messages/msg_01J/answers"
        );
        assert_eq!(message_path("a/b c", ""), "/v1/messages/a%2Fb%20c");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn async_client_reuses_connection_and_reconnects_after_peer_close() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(AtomicUsize::new(0));
        let close_first = Arc::new(Notify::new());
        let first_closed = Arc::new(Notify::new());

        let accepts_srv = accepts.clone();
        let requests_srv = requests.clone();
        let close_first_srv = close_first.clone();
        let first_closed_srv = first_closed.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let conn_id = accepts_srv.fetch_add(1, Ordering::SeqCst) + 1;
                let requests_srv = requests_srv.clone();
                let close_first_srv = close_first_srv.clone();
                let first_closed_srv = first_closed_srv.clone();
                tokio::spawn(async move {
                    loop {
                        let req = if conn_id == 1 {
                            tokio::select! {
                                req = read_http_request(&mut stream) => req,
                                _ = close_first_srv.notified() => {
                                    drop(stream);
                                    first_closed_srv.notify_one();
                                    return;
                                }
                            }
                        } else {
                            read_http_request(&mut stream).await
                        };
                        let Some(req) = req else {
                            return;
                        };
                        requests_srv.fetch_add(1, Ordering::SeqCst);
                        if req.starts_with("GET /v1/messages/missing ") {
                            write_json_response(
                                &mut stream,
                                "404 Not Found",
                                "",
                                r#"{"error":"not found"}"#,
                            )
                            .await;
                        } else {
                            write_json_response(&mut stream, "200 OK", "", HEALTH_JSON).await;
                        }
                    }
                });
            }
        });

        let client = Client::new(Endpoint::Tcp {
            authority: addr.to_string(),
            token: None,
        });

        for _ in 0..3 {
            assert_eq!(client.health().await.unwrap().version, "test");
        }
        assert_eq!(client.get("missing").await.unwrap_err().status(), Some(404));
        assert_eq!(client.health().await.unwrap().version, "test");
        assert_eq!(accepts.load(Ordering::SeqCst), 1);
        assert_eq!(requests.load(Ordering::SeqCst), 5);

        // Close the pooled connection from the server side; next request must transparently reconnect.
        close_first.notify_one();
        first_closed.notified().await;

        assert_eq!(client.health().await.unwrap().version, "test");
        assert_eq!(client.health().await.unwrap().version, "test");
        assert_eq!(accepts.load(Ordering::SeqCst), 2);
        assert_eq!(requests.load(Ordering::SeqCst), 7);

        server.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn client_respects_connection_close_header() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let accepts_srv = accepts.clone();

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                accepts_srv.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    if read_http_request(&mut stream).await.is_some() {
                        write_json_response(
                            &mut stream,
                            "200 OK",
                            "connection: close\r\n",
                            HEALTH_JSON,
                        )
                        .await;
                    }
                });
            }
        });

        let client = Client::new(Endpoint::Tcp {
            authority: addr.to_string(),
            token: None,
        });
        assert_eq!(client.health().await.unwrap().version, "test");
        assert_eq!(client.health().await.unwrap().version, "test");
        assert_eq!(accepts.load(Ordering::SeqCst), 2);

        server.abort();
    }

    #[test]
    fn blocking_client_reuses_connection_and_reconnects_after_peer_close() {
        let server_rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(AtomicUsize::new(0));
        let close_first = Arc::new(Notify::new());
        let first_closed = Arc::new(Notify::new());

        let (addr_tx, addr_rx) = std::sync::mpsc::channel();
        let accepts_srv = accepts.clone();
        let requests_srv = requests.clone();
        let close_first_srv = close_first.clone();
        let first_closed_srv = first_closed.clone();
        server_rt.spawn(async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            addr_tx.send(listener.local_addr().unwrap()).unwrap();
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let conn_id = accepts_srv.fetch_add(1, Ordering::SeqCst) + 1;
                let requests_srv = requests_srv.clone();
                let close_first_srv = close_first_srv.clone();
                let first_closed_srv = first_closed_srv.clone();
                tokio::spawn(async move {
                    loop {
                        let req = if conn_id == 1 {
                            tokio::select! {
                                req = read_http_request(&mut stream) => req,
                                _ = close_first_srv.notified() => {
                                    drop(stream);
                                    first_closed_srv.notify_one();
                                    return;
                                }
                            }
                        } else {
                            read_http_request(&mut stream).await
                        };
                        let Some(req) = req else {
                            return;
                        };
                        requests_srv.fetch_add(1, Ordering::SeqCst);
                        if req.starts_with("POST /v1/messages ") {
                            assert!(req.contains("\"title\":\"after-close\""));
                            let msg_json = r#"{"id":"msg_1","version":1,"status":"pending","source":"api","title":"after-close","body":"","created":"2026-01-01T00:00:00Z","updated":"2026-01-01T00:00:00Z"}"#;
                            write_json_response(&mut stream, "201 Created", "", msg_json).await;
                        } else {
                            write_json_response(&mut stream, "200 OK", "", HEALTH_JSON).await;
                        }
                    }
                });
            }
        });
        let addr = addr_rx.recv().unwrap();

        let client = blocking::Client::new(Endpoint::Tcp {
            authority: addr.to_string(),
            token: None,
        })
        .unwrap();
        assert_eq!(client.health().unwrap().version, "test");
        assert_eq!(client.health().unwrap().version, "test");
        assert_eq!(accepts.load(Ordering::SeqCst), 1);
        assert_eq!(requests.load(Ordering::SeqCst), 2);

        // Close connection #1 while blocking::Client's runtime is parked between calls, then
        // wait briefly so the kernel delivers the FIN before checkout yields.
        close_first.notify_one();
        server_rt.block_on(first_closed.notified());
        std::thread::sleep(Duration::from_millis(50));

        let published = client
            .publish(&PublishRequest {
                title: "after-close".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(published.id, "msg_1");
        assert_eq!(client.health().unwrap().version, "test");
        assert_eq!(accepts.load(Ordering::SeqCst), 2);
        assert_eq!(requests.load(Ordering::SeqCst), 4);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn unix_local_client_reuses_connection_and_reconnects() {
        let dir = tempfile::Builder::new().prefix("hcip").tempdir().unwrap();
        let sock_path = dir.path().join("test.sock");
        let listener = tokio::net::UnixListener::bind(&sock_path).unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let close_first = Arc::new(Notify::new());
        let first_closed = Arc::new(Notify::new());

        let accepts_srv = accepts.clone();
        let close_first_srv = close_first.clone();
        let first_closed_srv = first_closed.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let conn_id = accepts_srv.fetch_add(1, Ordering::SeqCst) + 1;
                let close_first_srv = close_first_srv.clone();
                let first_closed_srv = first_closed_srv.clone();
                tokio::spawn(async move {
                    loop {
                        let req = if conn_id == 1 {
                            tokio::select! {
                                req = read_http_request(&mut stream) => req,
                                _ = close_first_srv.notified() => {
                                    drop(stream);
                                    first_closed_srv.notify_one();
                                    return;
                                }
                            }
                        } else {
                            read_http_request(&mut stream).await
                        };
                        if req.is_none() {
                            return;
                        }
                        write_json_response(&mut stream, "200 OK", "", HEALTH_JSON).await;
                    }
                });
            }
        });

        let client = Client::new(Endpoint::Local(sock_path));
        assert_eq!(client.health().await.unwrap().version, "test");
        assert_eq!(client.health().await.unwrap().version, "test");
        assert_eq!(accepts.load(Ordering::SeqCst), 1);

        close_first.notify_one();
        first_closed.notified().await;

        assert_eq!(client.health().await.unwrap().version, "test");
        assert_eq!(accepts.load(Ordering::SeqCst), 2);

        server.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cloned_client_handles_concurrent_requests_without_blocking() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let second_arrived = Arc::new(Notify::new());
        let accepts = Arc::new(AtomicUsize::new(0));

        let second_srv = second_arrived.clone();
        let accepts_srv = accepts.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let conn_id = accepts_srv.fetch_add(1, Ordering::SeqCst) + 1;
                let second_srv = second_srv.clone();
                tokio::spawn(async move {
                    if read_http_request(&mut stream).await.is_some() {
                        if conn_id == 1 {
                            second_srv.notified().await;
                        } else {
                            second_srv.notify_one();
                        }
                        write_json_response(&mut stream, "200 OK", "", HEALTH_JSON).await;
                    }
                });
            }
        });

        let client = Client::new(Endpoint::Tcp {
            authority: addr.to_string(),
            token: None,
        });
        let cloned = client.clone();
        let (a, b) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(client.health(), cloned.health())
        })
        .await
        .expect("concurrent requests must not serialize on a single connection");
        assert_eq!(a.unwrap().version, "test");
        assert_eq!(b.unwrap().version, "test");
        assert_eq!(accepts.load(Ordering::SeqCst), 2);

        server.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn post_dropped_without_response_is_not_replayed_async() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let posts = Arc::new(AtomicUsize::new(0));
        let accepts = Arc::new(AtomicUsize::new(0));

        let posts_srv = posts.clone();
        let accepts_srv = accepts.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                accepts_srv.fetch_add(1, Ordering::SeqCst);
                let posts_srv = posts_srv.clone();
                tokio::spawn(async move {
                    while let Some(req) = read_http_request(&mut stream).await {
                        if req.starts_with("POST /v1/messages ") {
                            posts_srv.fetch_add(1, Ordering::SeqCst);
                            drop(stream);
                            return;
                        }
                        write_json_response(&mut stream, "200 OK", "", HEALTH_JSON).await;
                    }
                });
            }
        });

        let client = Client::new(Endpoint::Tcp {
            authority: addr.to_string(),
            token: None,
        });
        assert_eq!(client.health().await.unwrap().version, "test");

        let err = client
            .publish(&PublishRequest {
                title: "do-not-replay".into(),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Http(_)), "unexpected error: {err:?}");
        assert_eq!(posts.load(Ordering::SeqCst), 1);
        assert_eq!(accepts.load(Ordering::SeqCst), 1);

        assert_eq!(client.health().await.unwrap().version, "test");
        assert_eq!(accepts.load(Ordering::SeqCst), 2);

        server.abort();
    }

    #[test]
    fn post_dropped_without_response_is_not_replayed_blocking() {
        let server_rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let posts = Arc::new(AtomicUsize::new(0));
        let accepts = Arc::new(AtomicUsize::new(0));
        let (addr_tx, addr_rx) = std::sync::mpsc::channel();

        let posts_srv = posts.clone();
        let accepts_srv = accepts.clone();
        server_rt.spawn(async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            addr_tx.send(listener.local_addr().unwrap()).unwrap();
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                accepts_srv.fetch_add(1, Ordering::SeqCst);
                let posts_srv = posts_srv.clone();
                tokio::spawn(async move {
                    while let Some(req) = read_http_request(&mut stream).await {
                        if req.starts_with("POST /v1/messages ") {
                            posts_srv.fetch_add(1, Ordering::SeqCst);
                            drop(stream);
                            return;
                        }
                        write_json_response(&mut stream, "200 OK", "", HEALTH_JSON).await;
                    }
                });
            }
        });
        let addr = addr_rx.recv().unwrap();

        let client = blocking::Client::new(Endpoint::Tcp {
            authority: addr.to_string(),
            token: None,
        })
        .unwrap();
        assert_eq!(client.health().unwrap().version, "test");

        let err = client
            .publish(&PublishRequest {
                title: "do-not-replay".into(),
                ..Default::default()
            })
            .unwrap_err();
        assert!(matches!(err, Error::Http(_)), "unexpected error: {err:?}");
        assert_eq!(posts.load(Ordering::SeqCst), 1);
        assert_eq!(accepts.load(Ordering::SeqCst), 1);

        assert_eq!(client.health().unwrap().version, "test");
        assert_eq!(accepts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn idle_pooled_connection_expires_and_recovers_from_silent_peer() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let hold_silent = Arc::new(Notify::new());

        let accepts_srv = accepts.clone();
        let hold_silent_srv = hold_silent.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let conn_id = accepts_srv.fetch_add(1, Ordering::SeqCst) + 1;
                let hold_silent_srv = hold_silent_srv.clone();
                tokio::spawn(async move {
                    if conn_id == 1 {
                        if read_http_request(&mut stream).await.is_some() {
                            write_json_response(&mut stream, "200 OK", "", HEALTH_JSON).await;
                        }
                        // Keep connection #1 open without ever responding or sending FIN/RST.
                        hold_silent_srv.notified().await;
                        drop(stream);
                        return;
                    }
                    while read_http_request(&mut stream).await.is_some() {
                        write_json_response(&mut stream, "200 OK", "", HEALTH_JSON).await;
                    }
                });
            }
        });

        let client = Client::new(Endpoint::Tcp {
            authority: addr.to_string(),
            token: None,
        })
        .with_idle_ttl(Duration::from_millis(60));

        assert_eq!(client.health().await.unwrap().version, "test");
        assert_eq!(accepts.load(Ordering::SeqCst), 1);

        tokio::time::sleep(Duration::from_millis(90)).await;

        let health = tokio::time::timeout(Duration::from_secs(2), client.health())
            .await
            .expect("expired silent connection must not stall the next request")
            .unwrap();
        assert_eq!(health.version, "test");
        assert_eq!(accepts.load(Ordering::SeqCst), 2);

        // Within the TTL, sequential requests still reuse the new connection.
        assert_eq!(client.health().await.unwrap().version, "test");
        assert_eq!(accepts.load(Ordering::SeqCst), 2);

        hold_silent.notify_one();
        server.abort();
    }

    /// Every instance of the pipe is taken until the server makes another 300ms later.
    #[cfg(windows)]
    #[test]
    fn the_blocking_client_waits_for_a_busy_pipe() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};

        let path = format!(r"\\.\pipe\hc-inbox-test-busy-{}", std::process::id());
        let server = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let (taken, busy) = std::sync::mpsc::channel();
        let pipe = path.clone();
        server.spawn(async move {
            let only = ServerOptions::new()
                .first_pipe_instance(true)
                .create(&pipe)
                .unwrap();
            let _holder = ClientOptions::new().open(&pipe).unwrap();
            only.connect().await.unwrap();
            taken.send(()).unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;

            let mut next = ServerOptions::new().create(&pipe).unwrap();
            next.connect().await.unwrap();
            let (mut request, mut chunk) = (Vec::new(), [0; 1024]);
            while !request.windows(4).any(|end| end == b"\r\n\r\n") {
                let read = next.read(&mut chunk).await.unwrap();
                assert_ne!(read, 0, "the request ended early");
                request.extend_from_slice(&chunk[..read]);
            }
            let body = r#"{"version":"busy","last_seq":0,"counts":{"new":0,"triage":0,"pending":0,"done":0}}"#;
            next.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
            while next.read(&mut chunk).await.is_ok_and(|read| read > 0) {}
        });
        busy.recv().unwrap();

        let client = blocking::Client::new(Endpoint::Local(path.into())).unwrap();
        assert_eq!(client.health().unwrap().version, "busy");
    }
}
