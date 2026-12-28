use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use futures_util::{SinkExt as _, StreamExt as _};
use hc_inbox_proto::{
    Address, AddressKind, Answer, Client, Endpoint, LinearRequest, ListQuery, PublishRequest,
    Question, Reply, Resolution, ReviewRequest, Status,
};
#[cfg(unix)]
use hc_inbox_server::config::NotifyConfig;
use hc_inbox_server::config::{FeedConfig, LinearConfig};
use hc_inbox_server::{Config, DeliveryTiming, FeedTiming, Server};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tokio_tungstenite::tungstenite::Message as WsFrame;

const LINEAR_API_TOKEN: &str = "lin_api_test_secret";

#[derive(Default)]
struct MockLinearState {
    created_issues: Vec<Value>,
    updated_issues: Vec<(String, Value)>,
    created_labels: Vec<Value>,
    attachments: Vec<Value>,
    documents: Vec<(String, Value)>,
    comments: Vec<(String, Value)>,
    issue_comments: HashMap<String, Vec<Value>>,
    doc_comments: HashMap<String, Vec<Value>>,
    auth_headers: Vec<String>,
    team_states_queries: usize,
    triage_state_id: String,
    canceled_state_id: String,
    reject_all_updates: bool,
}

impl MockLinearState {
    fn new() -> Self {
        Self {
            triage_state_id: "st-triage".into(),
            canceled_state_id: "st-canceled".into(),
            ..Default::default()
        }
    }
}

struct MockLinear {
    url: String,
    state: Arc<Mutex<MockLinearState>>,
    stop: oneshot::Sender<()>,
}

impl MockLinear {
    async fn start() -> Self {
        let state = Arc::new(Mutex::new(MockLinearState::new()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/graphql", post(handle_graphql))
            .with_state(state.clone());
        let (stop, stopped) = oneshot::channel();
        tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = stopped.await;
                })
                .await
                .unwrap();
        });
        Self {
            url: format!("http://{addr}/graphql"),
            state,
            stop,
        }
    }

    fn stop(self) {
        let _ = self.stop.send(());
    }
}

async fn handle_graphql(
    State(state): State<Arc<Mutex<MockLinearState>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let query = body["query"].as_str().unwrap_or_default();
    let vars = &body["variables"];

    let mut st = state.lock().unwrap();
    st.auth_headers.push(auth);

    if query.contains("ResolveProject") {
        return (
            StatusCode::OK,
            Json(json!({
                "data": {
                    "projects": {
                        "nodes": [
                            { "id": "proj-inbox", "name": "Agent Inbox", "slugId": "agent-inbox" },
                            { "id": "proj-gradual", "name": "Gradual", "slugId": "gradual" }
                        ]
                    }
                }
            })),
        );
    }

    if query.contains("ResolveTeam") {
        return (
            StatusCode::OK,
            Json(json!({
                "data": {
                    "teams": {
                        "nodes": [
                            { "id": "team-eng", "key": "ENG", "name": "Engineering" }
                        ]
                    }
                }
            })),
        );
    }

    if query.contains("ResolveContext") {
        let mut labels = vec![
            json!({ "id": "lbl-inbox", "name": "inbox", "isGroup": false, "team": null }),
            json!({ "id": "lbl-group", "name": "ci", "isGroup": true, "team": { "id": "team-eng" } }),
        ];
        for (i, created) in st.created_labels.iter().enumerate() {
            labels.push(json!({
                "id": format!("lbl-new-{}", i + 1),
                "name": created["name"],
                "isGroup": false,
                "team": { "id": created["teamId"] },
            }));
        }
        let mut data = json!({
            "team": {
                "id": "team-eng",
                "key": "ENG",
                "states": {
                    "nodes": [
                        { "id": st.triage_state_id, "name": "Triage", "type": "triage", "position": 0.0 },
                        { "id": "st-done", "name": "Done", "type": "completed", "position": 1.0 },
                        { "id": st.canceled_state_id, "name": "Canceled", "type": "canceled", "position": 2.0 }
                    ]
                }
            },
            "issueLabels": { "nodes": labels }
        });
        if query.contains("projects(") {
            data["projects"] = json!({
                "nodes": [
                    { "id": "proj-inbox", "name": "Agent Inbox", "slugId": "agent-inbox" },
                    { "id": "proj-gradual", "name": "Gradual", "slugId": "gradual" }
                ]
            });
        }
        return (StatusCode::OK, Json(json!({ "data": data })));
    }

    if query.contains("TeamStates") {
        st.team_states_queries += 1;
        return (
            StatusCode::OK,
            Json(json!({
                "data": {
                    "team": {
                        "states": {
                            "nodes": [
                                { "id": st.triage_state_id, "name": "Triage", "type": "triage", "position": 0.0 },
                                { "id": "st-done", "name": "Done", "type": "completed", "position": 1.0 },
                                { "id": st.canceled_state_id, "name": "Canceled", "type": "canceled", "position": 2.0 }
                            ]
                        }
                    }
                }
            })),
        );
    }

    if query.contains("CreateLabel") {
        let input = vars["input"].clone();
        let idx = st.created_labels.len() + 1;
        st.created_labels.push(input);
        return (
            StatusCode::OK,
            Json(json!({
                "data": {
                    "issueLabelCreate": {
                        "success": true,
                        "issueLabel": { "id": format!("lbl-new-{idx}") }
                    }
                }
            })),
        );
    }

    if query.contains("CreateIssue") {
        let input = vars["input"].clone();
        let idx = st.created_issues.len() + 1;
        let id = format!("iss-{idx}");
        let identifier = format!("ENG-{idx}");
        let url = format!("https://linear.app/example/issue/{identifier}");
        st.created_issues.push(input);
        return (
            StatusCode::OK,
            Json(json!({
                "data": {
                    "issueCreate": {
                        "success": true,
                        "issue": { "id": id, "identifier": identifier, "url": url }
                    }
                }
            })),
        );
    }

    if query.contains("AttachUrl") {
        st.attachments.push(vars["input"].clone());
        return (
            StatusCode::OK,
            Json(json!({ "data": { "attachmentCreate": { "success": true } } })),
        );
    }

    if query.contains("CreateDocument") {
        let idx = st.documents.len() + 1;
        let doc_id = format!("doc-{idx}");
        st.documents.push((doc_id.clone(), vars["input"].clone()));
        return (
            StatusCode::OK,
            Json(json!({
                "data": {
                    "documentCreate": {
                        "success": true,
                        "document": { "id": doc_id }
                    }
                }
            })),
        );
    }

    if query.contains("CreateComment") {
        let idx = st.comments.len() + 1;
        let comment_id = format!("cmt-{idx}");
        let input = vars["input"].clone();
        let issue_id = input["issueId"].as_str().unwrap_or_default().to_string();
        st.comments.push((comment_id.clone(), input.clone()));
        st.issue_comments.entry(issue_id).or_default().push(json!({
            "id": comment_id,
            "body": input["body"],
            "createdAt": format!("2026-12-22T00:00:{idx:02}Z"),
            "resolvedAt": null,
            "quotedText": null,
            "parent": null,
        }));
        return (
            StatusCode::OK,
            Json(json!({
                "data": {
                    "commentCreate": {
                        "success": true,
                        "comment": { "id": comment_id }
                    }
                }
            })),
        );
    }

    if query.contains("UpdateIssueState") {
        let id = vars["id"].as_str().unwrap_or_default().to_string();
        st.updated_issues.push((id, vars["input"].clone()));
        let wanted_state = vars["input"]["stateId"].as_str().unwrap_or_default();
        if st.reject_all_updates
            || (wanted_state != st.triage_state_id && wanted_state != st.canceled_state_id)
        {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "errors": [{ "message": format!("Entity not found: WorkflowState {wanted_state}") }]
                })),
            );
        }
        return (
            StatusCode::OK,
            Json(json!({ "data": { "issueUpdate": { "success": true } } })),
        );
    }

    if query.contains("IssueComments") {
        let id = vars["id"].as_str().unwrap_or_default();
        let nodes = st.issue_comments.get(id).cloned().unwrap_or_default();
        return (
            StatusCode::OK,
            Json(json!({
                "data": {
                    "issue": {
                        "comments": { "nodes": nodes }
                    }
                }
            })),
        );
    }

    if query.contains("DocumentComments") {
        let doc_id = vars["docId"].as_str().unwrap_or_default();
        let nodes = st.doc_comments.get(doc_id).cloned().unwrap_or_default();
        return (
            StatusCode::OK,
            Json(json!({
                "data": {
                    "comments": { "nodes": nodes }
                }
            })),
        );
    }

    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "errors": [{ "message": format!("unhandled query: {query}") }] })),
    )
}

struct MockWebhookFeed {
    url: String,
    tx: mpsc::UnboundedSender<(u64, String, String)>,
    acks: Arc<Mutex<Vec<u64>>>,
}

impl MockWebhookFeed {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel::<(u64, String, String)>();
        let acks = Arc::new(Mutex::new(Vec::new()));
        let acks_clone = acks.clone();

        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            ws.send(WsFrame::text(r#"{"event":"open"}"#)).await.unwrap();
            loop {
                tokio::select! {
                    Some((seq, channel, body)) = rx.recv() => {
                        let frame = json!({
                            "event": "message",
                            "seq": seq,
                            "id": format!("item-{seq}"),
                            "channel": channel,
                            "message": body,
                        });
                        if ws.send(WsFrame::text(frame.to_string())).await.is_err() {
                            break;
                        }
                    }
                    incoming = ws.next() => {
                        match incoming {
                            Some(Ok(WsFrame::Text(text))) => {
                                if text.as_str() == "ping" {
                                    let _ = ws.send(WsFrame::text("pong")).await;
                                } else if let Ok(v) = serde_json::from_str::<Value>(&text)
                                    && let Some(ack) = v["ack"].as_u64()
                                {
                                    acks_clone.lock().unwrap().push(ack);
                                }
                            }
                            None | Some(Err(_)) => break,
                            _ => {}
                        }
                    }
                }
            }
        });

        Self {
            url: format!("ws://{addr}/subscribe"),
            tx,
            acks,
        }
    }

    fn send(&self, seq: u64, channel: &str, payload: &Value) {
        self.tx
            .send((seq, channel.to_string(), payload.to_string()))
            .unwrap();
    }

    async fn wait_ack(&self, seq: u64) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !self.acks.lock().unwrap().contains(&seq) {
            assert!(Instant::now() < deadline, "timed out waiting for ack {seq}");
            sleep(Duration::from_millis(20)).await;
        }
    }
}

fn socket_in(dir: &Path) -> PathBuf {
    if cfg!(windows) {
        let name = dir.file_name().unwrap().to_str().unwrap();
        PathBuf::from(format!(r"\\.\pipe\hc-inbox-linear-{name}"))
    } else {
        dir.join("s.sock")
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn linear_tracks_reviews_extracts_answers_unlinks_and_retracks() {
    let dir = tempfile::Builder::new().prefix("hcil").tempdir().unwrap();
    let linear_mock = MockLinear::start().await;
    let webhook_feed = MockWebhookFeed::start().await;

    let deliveries_log = Arc::new(Mutex::new(Vec::<Value>::new()));
    let deliveries_log_clone = deliveries_log.clone();
    let delivery_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let delivery_addr = delivery_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let app = Router::new().route(
            "/hook",
            post(move |Json(body): Json<Value>| {
                deliveries_log_clone.lock().unwrap().push(body);
                async { StatusCode::OK }
            }),
        );
        let _ = axum::serve(delivery_listener, app).await;
    });

    let token_file = dir.path().join("linear-api-token");
    std::fs::write(&token_file, LINEAR_API_TOKEN).unwrap();
    let http_secret = dir.path().join("http-secret");
    std::fs::write(&http_secret, "secret").unwrap();
    #[cfg(unix)]
    let notify_marker = dir.path().join("notified.json");
    #[cfg(unix)]
    let notify_script = dir.path().join("notify.sh");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(
            &notify_script,
            format!("#!/bin/sh\ncat > {:?}\n", notify_marker),
        )
        .unwrap();
        std::fs::set_permissions(&notify_script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let plan_file = dir.path().join("plan.md");
    std::fs::write(&plan_file, "# Plan\n\n## Step 1\nShip it.\n").unwrap();

    let config = Config {
        socket: Some(socket_in(dir.path())),
        db: Some(dir.path().join("inbox.redb")),
        http_secret_file: Some(http_secret),
        hc: Some("/usr/bin/false".into()),
        hc_bot: Some("/usr/bin/false".into()),
        notify_after: Some(jiff::SignedDuration::from_millis(80)),
        notify_interval: Some(jiff::SignedDuration::from_millis(80)),
        #[cfg(unix)]
        notifies: vec![NotifyConfig {
            name: "marker".into(),
            when: Default::default(),
            command: Some(vec![notify_script.display().to_string()]),
            stdin: None,
            pushover: None,
        }],
        feeds: vec![FeedConfig {
            name: "webhooks".into(),
            url: webhook_feed.url.clone(),
            transport: hc_inbox_server::config::Transport::Websocket,
            token_env: None,
            token_file: None,
            title: Some("/title".into()),
            title_template: None,
            title_lines: None,
            body: None,
            body_template: None,
            url_template: None,
            id: None,
            cursor_field: None,
            split: None,
            ack: Some(true),
        }],
        linear: Some(LinearConfig {
            channel: "linear".into(),
            feed: Some("webhooks".into()),
            team: "ENG".into(),
            projects: vec!["Agent Inbox".into(), "Gradual".into()],
            labels: vec!["inbox".into()],
            token_file: Some(token_file),
            token_env: None,
            api_url: Some(linear_mock.url.clone()),
        }),
        ..Default::default()
    };

    let mut server = Server::bind(&config).await.unwrap();
    server.set_shutdown_grace(Duration::from_millis(200));
    server.set_feed_timing(FeedTiming {
        backoff: Duration::from_millis(50),
        max_backoff: Duration::from_millis(200),
        ping: Duration::from_secs(10),
        silence: Duration::from_secs(20),
    });
    server.set_delivery_timing(DeliveryTiming {
        backoff: Duration::from_millis(50),
        max_backoff: Duration::from_millis(200),
        attempts: 2,
        timeout: Duration::from_secs(5),
    });
    let socket = server.socket_path().to_path_buf();
    let (stop, stopped) = oneshot::channel();
    let server_task: JoinHandle<anyhow::Result<()>> = tokio::spawn(server.run(async {
        let _ = stopped.await;
    }));

    let client = Client::new(Endpoint::Local(socket));
    let health = client.health().await.unwrap();
    assert!(health.linear);
    assert_eq!(health.linear_projects, ["Agent Inbox", "Gradual"]);

    let sender_url = format!("http://{delivery_addr}/hook");
    let message = client
        .publish(&PublishRequest {
            title: "Review deployment plan".into(),
            body: "Please check rollback steps.".into(),
            url: Some("https://github.com/example/repo/pull/42".into()),
            sender: Some(Address::new(AddressKind::Http, &sender_url)),
            subscribers: vec![Address::user()],
            status: Some(Status::Pending),
            labels: vec!["ci".into(), "urgent".into()],
            questions: vec![Question {
                id: String::new(),
                prompt: "Roll back on 5xx?".into(),
                context: Some("Threshold is 2%.".into()),
                choices: vec!["Yes".into(), "Wait".into()],
                recommended: Some("Yes".into()),
                multi: false,
            }],
            review: Some(ReviewRequest::File {
                path: plan_file.display().to_string(),
                terminal: None,
            }),
            ..Default::default()
        })
        .await
        .unwrap();

    let tracked = client
        .track_linear(
            &message.id,
            &LinearRequest {
                if_version: Some(message.version),
                project: Some("Agent Inbox".into()),
            },
        )
        .await
        .unwrap();
    assert_eq!(tracked.status, Status::Pending);
    let linear_info = tracked.linear.as_ref().unwrap();
    assert_eq!(linear_info.identifier, "ENG-1");
    assert!(linear_info.linked);

    {
        let st = linear_mock.state.lock().unwrap();
        assert!(st.auth_headers.iter().all(|h| h == LINEAR_API_TOKEN));
        assert_eq!(st.created_issues.len(), 1);
        let issue_in = &st.created_issues[0];
        assert_eq!(issue_in["teamId"], "team-eng");
        assert_eq!(issue_in["stateId"], "st-triage");
        assert_eq!(issue_in["projectId"], "proj-inbox");
        assert_eq!(issue_in["title"], "Review deployment plan");
        assert_eq!(issue_in["description"], "Please check rollback steps.");
        assert_eq!(
            issue_in["labelIds"],
            json!(["lbl-inbox", "lbl-new-1", "lbl-new-2"])
        );
        assert_eq!(st.attachments.len(), 1);
        assert_eq!(
            st.attachments[0]["url"],
            "https://github.com/example/repo/pull/42"
        );
        assert_eq!(st.documents.len(), 1);
        assert_eq!(st.documents[0].1["title"], "plan.md");
        assert_eq!(st.comments.len(), 1);
        assert!(
            st.comments[0].1["body"]
                .as_str()
                .unwrap()
                .contains("Roll back on 5xx?")
        );
    }

    // Tracked pending message does not trigger notifications.
    sleep(Duration::from_millis(200)).await;
    #[cfg(unix)]
    assert!(!notify_marker.exists());

    // Unregistered Linear issue events on the linear channel don't become inbox messages;
    // events on other channels still do.
    webhook_feed.send(
        1,
        "linear",
        &json!({
            "action": "create",
            "type": "Issue",
            "data": { "id": "iss-other", "state": { "type": "triage" } }
        }),
    );
    webhook_feed.send(2, "ci", &json!({ "title": "CI green" }));
    webhook_feed.wait_ack(2).await;

    let feed_messages = client
        .list(&ListQuery {
            source: Some("feed:webhooks".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(feed_messages.len(), 1);
    assert_eq!(feed_messages[0].title, "CI green");

    // Round 1: Done with an unresolved document comment requests changes, replies, unlinks, and stays pending.
    {
        let mut st = linear_mock.state.lock().unwrap();
        st.doc_comments.insert(
            "doc-1".into(),
            vec![json!({
                "id": "dc-1",
                "body": "Add a canary step first",
                "createdAt": "2026-12-22T00:01:00Z",
                "resolvedAt": null,
                "quotedText": "## Step 1",
                "parent": null,
            })],
        );
    }
    webhook_feed.send(
        3,
        "linear",
        &json!({
            "action": "update",
            "type": "Issue",
            "data": { "id": "iss-1", "state": { "type": "completed" } }
        }),
    );
    webhook_feed.wait_ack(3).await;

    let after_changes = client.get(&message.id).await.unwrap();
    assert_eq!(after_changes.status, Status::Pending);
    assert!(!after_changes.linear.as_ref().unwrap().linked);

    let wait_deliveries = |count: usize| {
        let log = deliveries_log.clone();
        async move {
            let deadline = Instant::now() + Duration::from_secs(5);
            while log.lock().unwrap().len() < count {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for {count} deliveries"
                );
                sleep(Duration::from_millis(20)).await;
            }
        }
    };
    wait_deliveries(1).await;
    {
        let log = deliveries_log.lock().unwrap();
        let first: Reply = serde_json::from_value(log[0].clone()).unwrap();
        assert_eq!(first.resolution, None);
        assert!(
            first
                .text
                .as_deref()
                .unwrap()
                .contains("Add a canary step first")
        );
    }

    // Re-track reuses the existing ticket ENG-1, moves it back to Triage, and can update or clear project.
    let retracked = client
        .track_linear(
            &message.id,
            &LinearRequest {
                if_version: None,
                project: Some("Gradual".into()),
            },
        )
        .await
        .unwrap();
    assert_eq!(retracked.linear.as_ref().unwrap().identifier, "ENG-1");
    assert!(retracked.linear.as_ref().unwrap().linked);
    {
        let st = linear_mock.state.lock().unwrap();
        assert_eq!(st.created_issues.len(), 1, "reuses existing issue");
        assert_eq!(
            st.updated_issues.last().unwrap(),
            &(
                "iss-1".into(),
                json!({ "stateId": "st-triage", "projectId": "proj-gradual" })
            )
        );
    }
    let cleared = client
        .track_linear(
            &message.id,
            &LinearRequest {
                if_version: None,
                project: Some(String::new()),
            },
        )
        .await
        .unwrap();
    assert!(cleared.linear.as_ref().unwrap().linked);
    {
        let st = linear_mock.state.lock().unwrap();
        assert_eq!(
            st.updated_issues.last().unwrap(),
            &(
                "iss-1".into(),
                json!({ "stateId": "st-triage", "projectId": null })
            )
        );
    }

    // Round 2: Resolve the document comment, reply to question q1, and mark Done in Linear.
    {
        let mut st = linear_mock.state.lock().unwrap();
        st.doc_comments.insert(
            "doc-1".into(),
            vec![json!({
                "id": "dc-1",
                "body": "Add a canary step first",
                "createdAt": "2026-12-22T00:01:00Z",
                "resolvedAt": "2026-12-22T00:02:00Z",
                "quotedText": "## Step 1",
                "parent": null,
            })],
        );
        st.issue_comments.get_mut("iss-1").unwrap().push(json!({
            "id": "cmt-reply-1",
            "body": "1\nafter canary",
            "createdAt": "2026-12-22T00:02:30Z",
            "resolvedAt": null,
            "quotedText": null,
            "parent": { "id": "cmt-1" },
        }));
    }
    webhook_feed.send(
        4,
        "linear",
        &json!({
            "action": "update",
            "type": "Issue",
            "data": { "id": "iss-1", "state": { "type": "completed" } }
        }),
    );
    webhook_feed.wait_ack(4).await;

    let completed = client.get(&message.id).await.unwrap();
    assert_eq!(completed.status, Status::Done);
    assert_eq!(completed.resolution, Some(Resolution::Answered));
    assert!(!completed.linear.as_ref().unwrap().linked);
    assert_eq!(
        completed.answers,
        vec![Answer {
            question: "q1".into(),
            selected: vec!["Yes".into()],
            other: None,
            note: Some("after canary".into()),
        }]
    );

    wait_deliveries(3).await;
    {
        let log = deliveries_log.lock().unwrap();
        let final_reply: Reply = serde_json::from_value(log[2].clone()).unwrap();
        assert_eq!(final_reply.resolution, Some(Resolution::Answered));
        assert_eq!(final_reply.answers.len(), 1);
    }

    // Diff review + notify_on_linear + unlink + cancel behavior.
    let repo_dir = dir.path().join("repo");
    std::fs::create_dir(&repo_dir).unwrap();
    for args in [
        &["init"][..],
        &["config", "user.email", "test@example.com"][..],
        &["config", "user.name", "Test"][..],
    ] {
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&repo_dir)
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    }
    std::fs::write(repo_dir.join("lib.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();
    assert!(
        Command::new("git")
            .arg("-C")
            .arg(&repo_dir)
            .args(["add", "."])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .arg("-C")
            .arg(&repo_dir)
            .args(["commit", "-m", "init"])
            .status()
            .unwrap()
            .success()
    );
    std::fs::write(repo_dir.join("lib.rs"), "pub fn v() -> i32 { 2 }\n").unwrap();

    let diff_msg = client
        .publish(&PublishRequest {
            title: "Review diff".into(),
            sender: Some(Address::new(AddressKind::Http, &sender_url)),
            subscribers: vec![Address::user()],
            status: Some(Status::Pending),
            notify_on_linear: true,
            review: Some(ReviewRequest::Diff {
                repo: Some(repo_dir.display().to_string()),
                base: None,
                commit: None,
                pr: None,
                staged: false,
                unstaged: false,
                uncommitted: true,
                terminal: Some("t9".into()),
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(diff_msg.notify_on_linear);

    let diff_tracked = client
        .track_linear(&diff_msg.id, &LinearRequest::default())
        .await
        .unwrap();
    assert_eq!(diff_tracked.linear.as_ref().unwrap().identifier, "ENG-2");
    wait_deliveries(4).await;
    {
        let log = deliveries_log.lock().unwrap();
        let tracked_notice: Reply = serde_json::from_value(log[3].clone()).unwrap();
        assert_eq!(tracked_notice.in_reply_to, diff_msg.id);
        assert_eq!(tracked_notice.resolution, None);
        assert_eq!(
            tracked_notice.linear,
            Some(hc_inbox_proto::LinearIssue {
                id: "iss-2".into(),
                identifier: "ENG-2".into(),
                url: "https://linear.app/example/issue/ENG-2".into(),
                linked: true,
            })
        );
        assert!(
            tracked_notice
                .text
                .as_deref()
                .unwrap()
                .contains("Tracked in Linear as ENG-2")
        );
    }
    {
        let st = linear_mock.state.lock().unwrap();
        assert!(
            st.created_issues.last().unwrap().get("projectId").is_none(),
            "empty project by default"
        );
        let (_, doc) = st.documents.last().unwrap();
        assert_eq!(doc["title"], "uncommitted.patch");
        let content = doc["content"].as_str().unwrap();
        assert!(content.starts_with("```diff\n"), "{content}");
        assert!(content.contains("+pub fn v() -> i32 { 2 }"), "{content}");
    }

    // Unlink moves ENG-2 to Canceled; Linear's own canceled webhook does NOT dismiss the message.
    let unlinked = client
        .unlink_linear(
            &diff_msg.id,
            &LinearRequest {
                if_version: Some(diff_tracked.version),
                project: None,
            },
        )
        .await
        .unwrap();
    assert!(!unlinked.linear.as_ref().unwrap().linked);
    assert_eq!(unlinked.status, Status::Pending);
    {
        let st = linear_mock.state.lock().unwrap();
        assert_eq!(
            st.updated_issues.last().unwrap(),
            &("iss-2".into(), json!({ "stateId": "st-canceled" }))
        );
    }

    webhook_feed.send(
        5,
        "linear",
        &json!({
            "action": "update",
            "type": "Issue",
            "data": { "id": "iss-2", "state": { "type": "canceled" } }
        }),
    );
    webhook_feed.wait_ack(5).await;
    assert_eq!(
        client.get(&diff_msg.id).await.unwrap().status,
        Status::Pending
    );

    // Re-track ENG-2 (sends another tracking notice), then cancel it from Linear: now canceling dismisses the message.
    client
        .track_linear(&diff_msg.id, &LinearRequest::default())
        .await
        .unwrap();
    wait_deliveries(5).await;
    {
        let log = deliveries_log.lock().unwrap();
        let retrack_notice: Reply = serde_json::from_value(log[4].clone()).unwrap();
        assert_eq!(retrack_notice.resolution, None);
        assert!(retrack_notice.linear.as_ref().unwrap().linked);
    }
    webhook_feed.send(
        6,
        "linear",
        &json!({
            "action": "update",
            "type": "Issue",
            "data": { "id": "iss-2", "state": { "type": "canceled" } }
        }),
    );
    webhook_feed.wait_ack(6).await;

    let dismissed = client.get(&diff_msg.id).await.unwrap();
    assert_eq!(dismissed.status, Status::Done);
    assert_eq!(dismissed.resolution, Some(Resolution::Dismissed));
    wait_deliveries(6).await;
    {
        let log = deliveries_log.lock().unwrap();
        let cancel_reply: Reply = serde_json::from_value(log[5].clone()).unwrap();
        assert_eq!(cancel_reply.resolution, Some(Resolution::Dismissed));
        assert!(!cancel_reply.linear.as_ref().unwrap().linked);
    }

    let _ = stop.send(());
    timeout(Duration::from_secs(5), server_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    linear_mock.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn linear_caches_workflow_states_and_invalidates_on_stale_state() {
    let dir = tempfile::Builder::new().prefix("hcilc").tempdir().unwrap();
    let linear_mock = MockLinear::start().await;
    let token_file = dir.path().join("linear-api-token");
    std::fs::write(&token_file, LINEAR_API_TOKEN).unwrap();
    let db_path = dir.path().join("inbox.redb");

    let make_config = |sock_name: &str| Config {
        socket: Some(if cfg!(windows) {
            let name = dir.path().file_name().unwrap().to_str().unwrap();
            PathBuf::from(format!(r"\\.\pipe\hc-inbox-linear-{name}-{sock_name}"))
        } else {
            dir.path().join(sock_name)
        }),
        db: Some(db_path.clone()),
        hc: Some("/usr/bin/false".into()),
        hc_bot: Some("/usr/bin/false".into()),
        linear: Some(LinearConfig {
            channel: "linear".into(),
            feed: None,
            team: "ENG".into(),
            projects: Vec::new(),
            labels: Vec::new(),
            token_file: Some(token_file.clone()),
            token_env: None,
            api_url: Some(linear_mock.url.clone()),
        }),
        ..Default::default()
    };

    // First server run: ResolveContext warms the workflow state cache so unlink/retrack make zero TeamStates calls.
    let mut server1 = Server::bind(&make_config("s1.sock")).await.unwrap();
    server1.set_shutdown_grace(Duration::from_millis(200));
    let socket1 = server1.socket_path().to_path_buf();
    let (stop1, stopped1) = oneshot::channel();
    let task1: JoinHandle<anyhow::Result<()>> = tokio::spawn(server1.run(async {
        let _ = stopped1.await;
    }));

    let client1 = Client::new(Endpoint::Local(socket1));
    let msg = client1
        .publish(&PublishRequest {
            title: "Cache test".into(),
            status: Some(Status::Pending),
            ..Default::default()
        })
        .await
        .unwrap();

    client1
        .track_linear(&msg.id, &LinearRequest::default())
        .await
        .unwrap();
    client1
        .unlink_linear(&msg.id, &LinearRequest::default())
        .await
        .unwrap();
    client1
        .track_linear(&msg.id, &LinearRequest::default())
        .await
        .unwrap();
    assert_eq!(linear_mock.state.lock().unwrap().team_states_queries, 0);

    let _ = stop1.send(());
    timeout(Duration::from_secs(5), task1)
        .await
        .unwrap()
        .unwrap()
        .unwrap();

    // Second server run (cold cache): first unlink fetches TeamStates once, then retrack/unlink reuse it.
    let mut server2 = Server::bind(&make_config("s2.sock")).await.unwrap();
    server2.set_shutdown_grace(Duration::from_millis(200));
    let socket2 = server2.socket_path().to_path_buf();
    let (stop2, stopped2) = oneshot::channel();
    let task2: JoinHandle<anyhow::Result<()>> = tokio::spawn(server2.run(async {
        let _ = stopped2.await;
    }));

    let client2 = Client::new(Endpoint::Local(socket2));
    client2
        .unlink_linear(&msg.id, &LinearRequest::default())
        .await
        .unwrap();
    client2
        .track_linear(&msg.id, &LinearRequest::default())
        .await
        .unwrap();
    client2
        .unlink_linear(&msg.id, &LinearRequest::default())
        .await
        .unwrap();
    assert_eq!(linear_mock.state.lock().unwrap().team_states_queries, 1);

    // Rotate workflow state IDs upstream: retrack invalidates, refetches once, retries with the new ID, and caches it.
    {
        let mut st = linear_mock.state.lock().unwrap();
        st.triage_state_id = "st-triage-v2".into();
        st.canceled_state_id = "st-canceled-v2".into();
    }
    client2
        .track_linear(&msg.id, &LinearRequest::default())
        .await
        .unwrap();
    {
        let st = linear_mock.state.lock().unwrap();
        assert_eq!(st.team_states_queries, 2);
        assert_eq!(
            st.updated_issues.last().unwrap(),
            &("iss-1".into(), json!({ "stateId": "st-triage-v2" }))
        );
    }

    // Subsequent unlink already sees st-canceled-v2 in the refreshed cache without another TeamStates query.
    client2
        .unlink_linear(&msg.id, &LinearRequest::default())
        .await
        .unwrap();
    {
        let st = linear_mock.state.lock().unwrap();
        assert_eq!(st.team_states_queries, 2);
        assert_eq!(
            st.updated_issues.last().unwrap(),
            &("iss-1".into(), json!({ "stateId": "st-canceled-v2" }))
        );
    }

    // When states have NOT changed, an upstream mutation rejection does not retry UpdateIssueState.
    let updates_before = {
        let mut st = linear_mock.state.lock().unwrap();
        st.reject_all_updates = true;
        st.updated_issues.len()
    };
    let err = client2
        .track_linear(&msg.id, &LinearRequest::default())
        .await
        .unwrap_err();
    assert_eq!(err.status(), Some(502));
    {
        let st = linear_mock.state.lock().unwrap();
        assert_eq!(st.team_states_queries, 3);
        assert_eq!(st.updated_issues.len(), updates_before + 1);
    }

    let _ = stop2.send(());
    timeout(Duration::from_secs(5), task2)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    linear_mock.stop();
}
