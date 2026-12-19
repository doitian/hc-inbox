//! A client for the server's API over its local socket, TCP or another machine's
//! `hc-inbox-cli api` (see [`crate::remote`]). [`Client`] is async (tokio); [`blocking::Client`]
//! runs it on its own single-threaded runtime.

use std::collections::VecDeque;
use std::io;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
pub use hyper::Method;
use hyper::body::Incoming;
use hyper::client::conn::http1;
use hyper::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HOST};
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::net::TcpStream;

use crate::api::{
    AnswerRequest, ErrorBody, Event, Health, ListQuery, ListResponse, PatchRequest, PublishRequest,
    ReplyRequest,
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
    #[error("cannot reach the hc-inbox server on {machine}: {error}")]
    Remote { machine: String, error: String },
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

    /// Follows the event stream. `after: Some(0)` replays every event first; `None` sends only
    /// new ones. To resume after a disconnect, pass the last `seq` received.
    pub async fn events(&self, after: Option<u64>) -> Result<EventStream> {
        if let Endpoint::Machine { .. } = &self.endpoint {
            // Reaches the machine now, so a client that can't is told at once, as a stream's is.
            let last_seq = self.health().await?.last_seq;
            let after = after.unwrap_or(last_seq);
            return Ok(EventStream::Poll {
                client: self.clone(),
                after,
                ready: VecDeque::new(),
            });
        }
        let path = match after {
            Some(seq) => format!("/v1/events?after={seq}"),
            None => "/v1/events".to_string(),
        };
        let request = self.request(Method::GET, &path, None)?;
        let response = self.send(request).await?;
        if !response.status().is_success() {
            let status = response.status().as_u16();
            let bytes = response.into_body().collect().await?.to_bytes();
            return Err(error_from(status, &bytes));
        }
        Ok(EventStream::Sse {
            body: response.into_body(),
            parser: SseParser::default(),
        })
    }

    /// One request as given, answered with its status and body, whatever the status.
    pub async fn raw(
        &self,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
    ) -> Result<(u16, Bytes)> {
        if let Endpoint::Machine { hc, name } = &self.endpoint {
            let envelope = crate::remote::call(hc, name, method.as_str(), path, body).await?;
            return Ok((envelope.status, Bytes::from(envelope.body)));
        }
        let request = self.request(method, path, body)?;
        let response = self.send(request).await?;
        let status = response.status().as_u16();
        Ok((status, response.into_body().collect().await?.to_bytes()))
    }

    async fn call<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<&impl Serialize>,
    ) -> Result<T> {
        let body = body.map(serde_json::to_vec).transpose()?;
        let (status, bytes) = self.raw(method, path, body).await?;
        if !(200..300).contains(&status) {
            return Err(error_from(status, &bytes));
        }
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
            Endpoint::Local(_) | Endpoint::Machine { .. } => "localhost",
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

    async fn send(&self, request: Request<Full<Bytes>>) -> Result<Response<Incoming>> {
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
            Endpoint::Machine { .. } => unreachable!("raw runs these through hc"),
        };
        Ok(sender.send_request(request).await?)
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

pub(crate) fn error_from(status: u16, bytes: &[u8]) -> Error {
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
/// From another machine it is polled, one `hc exec` at a time, and ends only on an error.
#[derive(Debug)]
pub enum EventStream {
    Sse {
        body: Incoming,
        parser: SseParser,
    },
    Poll {
        client: Client,
        after: u64,
        ready: VecDeque<Event>,
    },
}

impl EventStream {
    pub async fn next(&mut self) -> Option<Result<Event>> {
        match self {
            EventStream::Sse { .. } => {
                let data = self.next_raw().await?;
                Some(data.and_then(|data| serde_json::from_str(&data).map_err(Error::from)))
            }
            EventStream::Poll {
                client,
                after,
                ready,
            } => loop {
                if let Some(event) = ready.pop_front() {
                    *after = event.seq;
                    return Some(Ok(event));
                }
                let Endpoint::Machine { hc, name } = &client.endpoint else {
                    unreachable!("only another machine's events are polled");
                };
                match crate::remote::poll_events(hc, name, *after).await {
                    Ok(events) => ready.extend(events),
                    Err(err) => return Some(Err(err)),
                }
            },
        }
    }

    /// The next event's JSON as the server wrote it. Only a server's own stream has it.
    pub async fn next_raw(&mut self) -> Option<Result<String>> {
        let EventStream::Sse { body, parser } = self else {
            return Some(Err(Error::Remote {
                machine: "another machine".into(),
                error: "its events are polled, not streamed".into(),
            }));
        };
        loop {
            if let Some(event) = parser.next_event() {
                return Some(Ok(event.data));
            }
            match body.frame().await? {
                Ok(frame) => {
                    if let Ok(data) = frame.into_data() {
                        parser.push(&data);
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

    use tokio::runtime::Runtime;

    use super::{Error, Result};
    use crate::api::{
        AnswerRequest, Event, Health, ListQuery, PatchRequest, PublishRequest, ReplyRequest,
    };
    use crate::endpoint::Endpoint;
    use crate::model::Message;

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

        pub fn raw(
            &self,
            method: super::Method,
            path: &str,
            body: Option<Vec<u8>>,
        ) -> Result<(u16, bytes::Bytes)> {
            self.runtime.block_on(self.inner.raw(method, path, body))
        }

        pub fn events(&self, after: Option<u64>) -> Result<Events> {
            let inner = self.runtime.block_on(self.inner.events(after))?;
            Ok(Events {
                inner,
                runtime: self.runtime.clone(),
            })
        }
    }

    #[derive(Debug)]
    pub struct Events {
        inner: super::EventStream,
        runtime: Arc<Runtime>,
    }

    impl Events {
        /// See [`super::EventStream::next_raw`].
        pub fn next_raw(&mut self) -> Option<Result<String>> {
            self.runtime.block_on(self.inner.next_raw())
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
