use std::borrow::Cow;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{FromRequest, FromRequestParts, Path, Request, State};
use axum::http::header::{AUTHORIZATION, WWW_AUTHENTICATE};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{self, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use hc_inbox_proto::{
    AnswerRequest, ErrorBody, Event, EventBody, EventsQuery, Health, HealthQuery, LinearRequest,
    ListQuery, ListResponse, Message, PatchRequest, Payload, PublishRequest, ReplyRequest, json,
};
use subtle::ConstantTimeEq;
use tokio::sync::watch;

use crate::linear::{Linear, LinearError};
use crate::store::{Store, StoreError};

/// Events read from the database per batch while catching up.
const EVENT_BATCH: usize = 256;

#[derive(Clone)]
pub struct AppState {
    pub store: Arc<Store>,
    pub linear: Option<Arc<Linear>>,
    /// Turns true when the server shuts down, which ends the event streams.
    pub shutdown: watch::Receiver<bool>,
    /// SSE keep-alive comment interval; `None` on local IPC listeners.
    pub sse_keep_alive: Option<Duration>,
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/v1/messages", post(publish).get(list))
        .route("/v1/messages/{id}", get(get_message).patch(patch))
        .route("/v1/messages/{id}/answers", post(answer))
        .route("/v1/messages/{id}/replies", post(reply))
        .route(
            "/v1/messages/{id}/linear",
            post(track_linear).delete(unlink_linear),
        )
        .route("/v1/events", get(events))
        .route("/v1/health", get(health))
        .fallback(|| async { ApiError::new(StatusCode::NOT_FOUND, "no such route") })
        .with_state(state)
}

/// Requires `Authorization: Bearer <token>` on every route, the fallback included.
pub fn require_token(router: Router, token: Arc<str>) -> Router {
    router.layer(middleware::from_fn_with_state(token, check_token))
}

async fn check_token(State(token): State<Arc<str>>, request: Request, next: Next) -> Response {
    let given = request
        .headers()
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));
    match given {
        Some(given) if bool::from(given.as_bytes().ct_eq(token.as_bytes())) => {
            next.run(request).await
        }
        _ => {
            let mut response =
                ApiError::new(StatusCode::UNAUTHORIZED, "missing or wrong bearer token")
                    .into_response();
            response
                .headers_mut()
                .insert(WWW_AUTHENTICATE, "Bearer".parse().expect("a valid header"));
            response
        }
    }
}

#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    body: ErrorBody,
}

impl ApiError {
    fn new(status: StatusCode, error: impl Into<String>) -> Self {
        Self {
            status,
            body: ErrorBody {
                error: error.into(),
                current: None,
            },
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(self.body)).into_response()
    }
}

impl From<StoreError> for ApiError {
    fn from(err: StoreError) -> Self {
        let status = match &err {
            StoreError::NotFound(_) => StatusCode::NOT_FOUND,
            StoreError::Conflict { .. } => StatusCode::CONFLICT,
            StoreError::Purged { .. } => StatusCode::GONE,
            StoreError::Invalid(_) => StatusCode::UNPROCESSABLE_ENTITY,
            StoreError::Db(_) | StoreError::Data(_) => {
                tracing::error!("{err}");
                StatusCode::INTERNAL_SERVER_ERROR
            }
        };
        let mut error = ApiError::new(status, err.to_string());
        if let StoreError::Conflict { current, .. } = err {
            error.body.current = Some(current);
        }
        error
    }
}

impl From<LinearError> for ApiError {
    fn from(err: LinearError) -> Self {
        match err {
            LinearError::Store(store) => Self::from(store),
            LinearError::Invalid(reason) => ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, reason),
            LinearError::Upstream(_) => {
                tracing::warn!("{err}");
                ApiError::new(StatusCode::BAD_GATEWAY, err.to_string())
            }
        }
    }
}

impl From<JsonRejection> for ApiError {
    fn from(rejection: JsonRejection) -> Self {
        let status = match rejection {
            JsonRejection::MissingJsonContentType(_) => StatusCode::UNSUPPORTED_MEDIA_TYPE,
            _ => StatusCode::BAD_REQUEST,
        };
        ApiError::new(status, rejection.body_text())
    }
}

impl From<QueryRejection> for ApiError {
    fn from(rejection: QueryRejection) -> Self {
        ApiError::new(StatusCode::BAD_REQUEST, rejection.body_text())
    }
}

#[derive(FromRequest)]
#[from_request(via(axum::Json), rejection(ApiError))]
struct Body<T>(T);

#[derive(FromRequestParts)]
#[from_request(via(axum::extract::Query), rejection(ApiError))]
struct Query<T>(T);

/// Runs a store call off the async workers, since redb blocks on disk.
async fn blocking<T: Send + 'static>(
    state: &AppState,
    call: impl FnOnce(&Store) -> Result<T, StoreError> + Send + 'static,
) -> Result<T, ApiError> {
    let store = state.store.clone();
    tokio::task::spawn_blocking(move || call(&store))
        .await
        .map_err(|err| {
            tracing::error!("store task failed: {err}");
            ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        })?
        .map_err(ApiError::from)
}

async fn publish(
    State(state): State<AppState>,
    Body(request): Body<PublishRequest>,
) -> Result<(StatusCode, Json<Message>), ApiError> {
    let (message, created) = blocking(&state, move |store| store.publish(request)).await?;
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(message)))
}

async fn list(
    State(state): State<AppState>,
    Query(query): Query<ListQuery>,
) -> Result<Json<ListResponse>, ApiError> {
    let messages = blocking(&state, move |store| store.list(&query)).await?;
    Ok(Json(ListResponse { messages }))
}

async fn get_message(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Message>, ApiError> {
    Ok(Json(blocking(&state, move |store| store.get(&id)).await?))
}

async fn patch(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Body(request): Body<PatchRequest>,
) -> Result<Json<Message>, ApiError> {
    let message = blocking(&state, move |store| {
        store.patch(&id, request.if_version, request.ops)
    })
    .await?;
    Ok(Json(message))
}

async fn answer(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Body(request): Body<AnswerRequest>,
) -> Result<Json<Message>, ApiError> {
    Ok(Json(
        blocking(&state, move |store| store.answer(&id, request)).await?,
    ))
}

async fn reply(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Body(request): Body<ReplyRequest>,
) -> Result<Json<Message>, ApiError> {
    Ok(Json(
        blocking(&state, move |store| store.reply(&id, request)).await?,
    ))
}

async fn track_linear(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Body(request): Body<LinearRequest>,
) -> Result<Json<Message>, ApiError> {
    let linear = state.linear.as_ref().ok_or_else(|| {
        ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Linear integration is not configured on the server",
        )
    })?;
    Ok(Json(
        linear
            .track(&id, request.if_version, request.project.as_deref())
            .await?,
    ))
}

async fn unlink_linear(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(request): Query<LinearRequest>,
) -> Result<Json<Message>, ApiError> {
    let linear = state.linear.as_ref().ok_or_else(|| {
        ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Linear integration is not configured on the server",
        )
    })?;
    Ok(Json(linear.unlink(&id, request.if_version).await?))
}

async fn health(
    State(state): State<AppState>,
    Query(query): Query<HealthQuery>,
) -> Result<Json<Health>, ApiError> {
    query
        .validate()
        .map_err(|reason| ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, reason))?;

    let mut committed = state.store.subscribe();
    if query.is_long_poll() {
        let wait = Duration::from_secs(query.timeout.unwrap_or(HealthQuery::DEFAULT_TIMEOUT));
        let should_wait = {
            let current = *committed.borrow();
            query.should_wait(current.last_seq, &current.counts)
        };
        if should_wait && !wait.is_zero() && !*state.shutdown.borrow() {
            let mut shutdown = state.shutdown.clone();
            tokio::select! {
                _ = committed.wait_for(|s| !query.should_wait(s.last_seq, &s.counts)) => {}
                _ = tokio::time::sleep(wait) => {}
                _ = shutdown.wait_for(|stop| *stop) => {}
            }
        }
    }

    let snapshot = *committed.borrow();
    Ok(Json(Health {
        version: env!("CARGO_PKG_VERSION").to_string(),
        last_seq: snapshot.last_seq,
        counts: snapshot.counts,
        linear: state.linear.is_some(),
        linear_projects: state
            .linear
            .as_ref()
            .map(|l| l.projects().to_vec())
            .unwrap_or_default(),
    }))
}

/// Replays the events after `Last-Event-ID` (which a reconnecting client sends with its
/// original URL), else after `after`, from the database, then waits for
/// the next commit and reads again. The database is the only source, so a slow client misses
/// nothing and nothing arrives out of order.
async fn events(
    State(state): State<AppState>,
    Query(query): Query<EventsQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let filter = query
        .into_filter()
        .map_err(|reason| ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, reason))?;
    let mut committed = state.store.subscribe();
    let last_event_id = headers
        .get("last-event-id")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok());
    let mut last = last_event_id
        .or(query.after)
        .unwrap_or_else(|| committed.borrow().last_seq);
    let mut shutdown = state.shutdown.clone();
    let store = state.store.clone();

    let stream = async_stream::stream! {
        'stream: loop {
            if *shutdown.borrow() {
                break;
            }
            if committed.borrow().last_seq <= last {
                let target = last;
                let next = async {
                    committed
                        .wait_for(|state| state.last_seq > target)
                        .await
                        .is_ok()
                };
                let stop = async { shutdown.wait_for(|stop| *stop).await.map(|_| ()) };
                tokio::select! {
                    more = next => if !more { break },
                    _ = stop => break,
                }
                if *shutdown.borrow() {
                    break;
                }
            }
            let reader = store.clone();
            let after = last;
            let (batch, newest) = match tokio::task::spawn_blocking(move || reader.events_since(after, EVENT_BATCH)).await {
                Ok(Ok(read)) => read,
                Ok(Err(err)) => {
                    tracing::error!("read events: {err}");
                    break;
                }
                Err(err) => {
                    tracing::error!("event task failed: {err}");
                    break;
                }
            };
            let caught_up = batch.len() < EVENT_BATCH;
            for event in batch {
                if *shutdown.borrow() {
                    break 'stream;
                }
                last = event.seq;
                if !filter.matches(&event) {
                    continue;
                }
                let event = if filter.omit_payload {
                    event.without_payload()
                } else {
                    event
                };
                yield Ok::<_, Infallible>(to_sse(event));
            }
            if caught_up {
                last = last.max(newest);
            }
        }
    };
    let sse = Sse::new(stream);
    Ok(match state.sse_keep_alive {
        Some(interval) => sse
            .keep_alive(KeepAlive::new().interval(interval))
            .into_response(),
        None => sse.into_response(),
    })
}

/// Sends the event as one `data` line: a payload keeps the whitespace it was published with,
/// and SSE would split its CR and LF into separate lines. All other fields serialize compactly
/// via `serde_json::to_string`, so only a non-compact payload needs compacting.
fn to_sse(mut event: Event) -> sse::Event {
    if let EventBody::Message { message, .. } = &mut event.body
        && let Some(payload) = &mut message.payload
        && let Cow::Owned(compacted) = json::compact_cow(payload.get())
    {
        *payload = Payload::from_json(compacted).expect("compacted JSON stays valid");
    }
    let data = serde_json::to_string(&event).expect("an event always serializes");
    sse::Event::default()
        .id(event.seq.to_string())
        .event(event.event_name())
        .data(data)
}

#[cfg(test)]
mod tests {
    use futures_util::StreamExt as _;

    use super::*;

    fn state(store: Arc<Store>, shutdown: watch::Receiver<bool>) -> AppState {
        AppState {
            store,
            linear: None,
            shutdown,
            sse_keep_alive: None,
        }
    }

    #[tokio::test]
    async fn events_skips_database_read_when_no_new_events_exist() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(&dir.path().join("inbox.redb")).unwrap());
        store
            .publish(PublishRequest {
                title: "before".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(store.last_seq(), 1);
        assert_eq!(store.events_reads(), 0);

        let (stop, shutdown) = watch::channel(false);

        let response = events(
            State(state(store.clone(), shutdown.clone())),
            Query(EventsQuery::default()),
            HeaderMap::new(),
        )
        .await
        .unwrap();
        let mut live = response.into_body().into_data_stream();
        assert!(
            tokio::time::timeout(Duration::from_millis(50), live.next())
                .await
                .is_err(),
            "no event or keep-alive while idle"
        );
        assert_eq!(store.events_reads(), 0);

        let response = events(
            State(state(store.clone(), shutdown.clone())),
            Query(EventsQuery {
                after: Some(1),
                ..Default::default()
            }),
            HeaderMap::new(),
        )
        .await
        .unwrap();
        let mut caught_up = response.into_body().into_data_stream();
        assert!(
            tokio::time::timeout(Duration::from_millis(50), caught_up.next())
                .await
                .is_err()
        );
        assert_eq!(store.events_reads(), 0);

        store
            .publish(PublishRequest {
                title: "after".into(),
                ..Default::default()
            })
            .unwrap();
        let chunk = tokio::time::timeout(Duration::from_secs(2), live.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let text = String::from_utf8_lossy(&chunk);
        assert!(text.contains("id: 2\n"), "{text}");
        assert!(text.contains("\"title\":\"after\""), "{text}");
        assert_eq!(store.events_reads(), 1);

        let response = events(
            State(state(store.clone(), shutdown)),
            Query(EventsQuery {
                after: Some(0),
                ..Default::default()
            }),
            HeaderMap::new(),
        )
        .await
        .unwrap();
        let mut replay = response.into_body().into_data_stream();
        let chunk = tokio::time::timeout(Duration::from_secs(2), replay.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let text = String::from_utf8_lossy(&chunk);
        assert!(text.contains("id: 1\n"), "{text}");
        assert_eq!(store.events_reads(), 2);

        stop.send_replace(true);
    }

    #[tokio::test]
    async fn sse_events_compact_multiline_payloads_and_keep_compact_ones_intact() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(&dir.path().join("inbox.redb")).unwrap());
        let multiline = Payload::from_json(
            "{\r\n  \"msg\": \"hello world\",\n  \"big\": 18446744073709551617\n}",
        )
        .unwrap();
        store
            .publish(PublishRequest {
                title: "pretty payload".into(),
                payload: Some(multiline),
                ..Default::default()
            })
            .unwrap();
        let already_compact =
            Payload::from_json(r#"{"msg":"hello world","big":18446744073709551618}"#).unwrap();
        store
            .publish(PublishRequest {
                title: "compact payload".into(),
                payload: Some(already_compact),
                ..Default::default()
            })
            .unwrap();

        let (stop, shutdown) = watch::channel(false);
        let response = events(
            State(state(store, shutdown)),
            Query(EventsQuery {
                after: Some(0),
                ..Default::default()
            }),
            HeaderMap::new(),
        )
        .await
        .unwrap();
        let mut stream = response.into_body().into_data_stream();

        let mut parser = hc_inbox_proto::sse::SseParser::default();
        let mut decoded = Vec::new();
        while decoded.len() < 2 {
            let chunk = tokio::time::timeout(Duration::from_secs(2), stream.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            parser.push(&chunk);
            while let Some(ev) = parser.next_event() {
                assert!(!ev.data.contains('\n') && !ev.data.contains('\r'));
                decoded.push(ev.data);
            }
        }
        assert!(
            decoded[0].contains(r#""payload":{"msg":"hello world","big":18446744073709551617}"#),
            "{}",
            decoded[0]
        );
        assert!(
            decoded[1].contains(r#""payload":{"msg":"hello world","big":18446744073709551618}"#),
            "{}",
            decoded[1]
        );
        stop.send_replace(true);
    }
}
