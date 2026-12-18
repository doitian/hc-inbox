//! A client for the server's API over its Unix socket or TCP. [`Client`] is async (tokio);
//! [`blocking::Client`] runs it on its own single-threaded runtime.

use std::io;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::client::conn::http1;
use hyper::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HOST};
use hyper::{Method, Request, Response};
use hyper_util::rt::TokioIo;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::net::{TcpStream, UnixStream};

use crate::api::{
    AnswerRequest, ErrorBody, Event, Health, ListQuery, ListResponse, PatchRequest, PublishRequest,
    ReplyRequest,
};
use crate::endpoint::{Endpoint, EndpointError};
use crate::model::Message;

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
        let path = match after {
            Some(seq) => format!("/v1/events?after={seq}"),
            None => "/v1/events".to_string(),
        };
        let request = self.request(Method::GET, &path, None)?;
        let response = self.send(request).await?;
        if !response.status().is_success() {
            return Err(error_from(response).await);
        }
        Ok(EventStream {
            body: response.into_body(),
            buf: Vec::new(),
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
        let response = self.send(request).await?;
        if !response.status().is_success() {
            return Err(error_from(response).await);
        }
        let bytes = response.into_body().collect().await?.to_bytes();
        Ok(serde_json::from_slice(&bytes)?)
    }

    fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
    ) -> Result<Request<Full<Bytes>>> {
        let host = match &self.endpoint {
            Endpoint::Unix(_) => "localhost",
            Endpoint::Tcp { authority, .. } => authority.as_str(),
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
            Endpoint::Unix(path) => {
                let stream = UnixStream::connect(path).await.map_err(connect_error)?;
                handshake(stream).await?
            }
            Endpoint::Tcp { authority, .. } => {
                let stream = TcpStream::connect(authority.as_str())
                    .await
                    .map_err(connect_error)?;
                handshake(stream).await?
            }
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

async fn error_from(response: Response<Incoming>) -> Error {
    let status = response.status();
    let bytes = match response.into_body().collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(err) => return Error::Http(err),
    };
    match serde_json::from_slice::<ErrorBody>(&bytes) {
        Ok(body) => Error::Api {
            status: status.as_u16(),
            error: body.error,
            current: body.current,
        },
        Err(_) => Error::Api {
            status: status.as_u16(),
            error: String::from_utf8_lossy(&bytes).trim().to_string(),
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
    buf: Vec<u8>,
}

impl EventStream {
    pub async fn next(&mut self) -> Option<Result<Event>> {
        loop {
            while let Some(block) = take_block(&mut self.buf) {
                if let Some(data) = block_data(&block) {
                    return Some(serde_json::from_str(&data).map_err(Error::from));
                }
            }
            match self.body.frame().await? {
                Ok(frame) => {
                    if let Ok(data) = frame.into_data() {
                        self.buf.extend(data.iter().filter(|byte| **byte != b'\r'));
                    }
                }
                Err(err) => return Some(Err(err.into())),
            }
        }
    }
}

fn take_block(buf: &mut Vec<u8>) -> Option<String> {
    let end = buf.windows(2).position(|pair| pair == b"\n\n")?;
    let block = String::from_utf8_lossy(&buf[..end]).into_owned();
    buf.drain(..end + 2);
    Some(block)
}

fn block_data(block: &str) -> Option<String> {
    let mut data: Option<String> = None;
    for line in block.lines() {
        if let Some(value) = line.strip_prefix("data:") {
            let value = value.strip_prefix(' ').unwrap_or(value);
            match &mut data {
                Some(data) => {
                    data.push('\n');
                    data.push_str(value);
                }
                None => data = Some(value.to_string()),
            }
        }
    }
    data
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
    fn sse_blocks_join_data_lines_and_skip_comments() {
        let mut buf =
            b": keep-alive\n\nid: 3\nevent: updated\ndata: {\"a\":\ndata: 1}\n\npartial".to_vec();
        let first = take_block(&mut buf).unwrap();
        assert_eq!(block_data(&first), None);
        let second = take_block(&mut buf).unwrap();
        assert_eq!(block_data(&second).as_deref(), Some("{\"a\":\n1}"));
        assert_eq!(take_block(&mut buf), None);
        assert_eq!(buf, b"partial");
    }

    #[test]
    fn message_path_escapes_the_id() {
        assert_eq!(
            message_path("msg_01J", "/answers"),
            "/v1/messages/msg_01J/answers"
        );
        assert_eq!(message_path("a/b c", ""), "/v1/messages/a%2Fb%20c");
    }
}
