//! A client for the server's API over its local socket or TCP. [`Client`] is async (tokio);
//! [`blocking::Client`] runs it on its own single-threaded runtime.

use std::io;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::client::conn::http1;
use hyper::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HOST};
use hyper::{Method, Request};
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

#[derive(Debug, Clone)]
pub struct Client {
    endpoint: Endpoint,
}

impl Client {
    pub fn new(endpoint: Endpoint) -> Self {
        Self { endpoint }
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
        Ok(EventStream {
            body: self.send(request).await?,
            parser: SseParser::default(),
        })
    }

    async fn call<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<&impl Serialize>,
    ) -> Result<T> {
        let body = body.map(serde_json::to_vec).transpose()?;
        let request = self.request(method, path, body)?;
        let bytes = self.send(request).await?.collect().await?.to_bytes();
        Ok(serde_json::from_slice(&bytes)?)
    }

    fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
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
                Full::new(Bytes::from(body))
            }
            None => Full::default(),
        };
        Ok(builder.body(body)?)
    }

    async fn send(&self, request: Request<Full<Bytes>>) -> Result<Incoming> {
        let connect_error = |source| Error::Connect {
            endpoint: self.endpoint.to_string(),
            source,
        };
        let mut sender = match &self.endpoint {
            Endpoint::Local(path) => {
                let stream = crate::local::connect(path).await.map_err(connect_error)?;
                handshake(stream).await?
            }
            Endpoint::Tcp { authority, .. } => {
                let stream = TcpStream::connect(authority.as_str())
                    .await
                    .map_err(connect_error)?;
                handshake(stream).await?
            }
        };
        let response = sender.send_request(request).await?;
        let status = response.status();
        let body = response.into_body();
        if !status.is_success() {
            let bytes = body.collect().await?.to_bytes();
            return Err(error_from(status.as_u16(), &bytes));
        }
        Ok(body)
    }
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
    use super::*;

    #[test]
    fn message_path_escapes_the_id() {
        assert_eq!(
            message_path("msg_01J", "/answers"),
            "/v1/messages/msg_01J/answers"
        );
        assert_eq!(message_path("a/b c", ""), "/v1/messages/a%2Fb%20c");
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
