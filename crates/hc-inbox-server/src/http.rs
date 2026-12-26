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
use futures_util::Stream;
use hc_inbox_proto::{
    AnswerRequest, ErrorBody, Event, EventsQuery, Health, HealthQuery, LinearRequest, ListQuery,
    ListResponse, Message, PatchRequest, PublishRequest, ReplyRequest, json,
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
) -> Result<Sse<impl Stream<Item = Result<sse::Event, Infallible>>>, ApiError> {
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
                yield Ok(to_sse(&event));
            }
            if caught_up {
                last = last.max(newest);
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
            }
        }
    };
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

/// Sends the event as one `data` line: a payload keeps the whitespace it was published with,
/// and SSE would split its CR and LF into separate lines.
fn to_sse(event: &Event) -> sse::Event {
    let data = json::compact(&serde_json::to_string(event).expect("an event always serializes"));
    sse::Event::default()
        .id(event.seq.to_string())
        .event(event.event_name())
        .data(data)
}
