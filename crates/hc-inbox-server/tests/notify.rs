//! Notifications, against a fake command that logs what it is given and a mock Pushover API.

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use hc_inbox_proto::{Client, Endpoint, Op, PatchRequest, PublishRequest, Status};
use hc_inbox_server::{Config, Server, notify};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep};

/// Logs each call as its arguments and its stdin, separated by US (0x1f), one call per line. The line is written at
/// once, so calls running together don't interleave.
const FAKE: &str = r#"#!/bin/sh
input=$(cat)
line=$(for arg; do printf '%s\037' "$arg"; done; printf '%s' "$input")
printf '%s\n' "$line" >> 'LOG'
"#;

struct Inbox {
    dir: tempfile::TempDir,
    socket: PathBuf,
    stop: oneshot::Sender<()>,
    task: JoinHandle<anyhow::Result<()>>,
}

impl Inbox {
    /// `config` may use `NOTIFY` for the fake command and `DIR` for the test's folder.
    async fn start(config: &str) -> Self {
        let dir = tempfile::Builder::new().prefix("hcn").tempdir().unwrap();
        let notify = dir.path().join("notify");
        std::fs::write(
            &notify,
            FAKE.replace("LOG", &dir.path().join("notify.log").display().to_string()),
        )
        .unwrap();
        std::fs::set_permissions(&notify, std::fs::Permissions::from_mode(0o755)).unwrap();
        let text = config
            .replace("NOTIFY", &notify.display().to_string())
            .replace("DIR", &dir.path().display().to_string());
        let mut config: Config = toml::from_str(&text).unwrap();
        config.socket = Some(dir.path().join("s.sock"));
        config.db = Some(dir.path().join("inbox.redb"));
        config.hc = Some("/bin/true".into());
        config.hc_bot = Some("/bin/true".into());
        let mut server = Server::bind(&config).await.unwrap();
        server.set_shutdown_grace(Duration::from_millis(300));
        let socket = server.socket_path().to_path_buf();
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(server.run(async {
            let _ = stopped.await;
        }));
        Self {
            dir,
            socket,
            stop,
            task,
        }
    }

    fn client(&self) -> Client {
        Client::new(Endpoint::Unix(self.socket.clone()))
    }

    fn calls(&self) -> Vec<(Vec<String>, String)> {
        let Ok(log) = std::fs::read_to_string(self.dir.path().join("notify.log")) else {
            return Vec::new();
        };
        log.lines()
            .map(|line| {
                let mut parts: Vec<String> = line.split('\u{1f}').map(str::to_owned).collect();
                let stdin = parts.pop().unwrap_or_default();
                (parts, stdin)
            })
            .collect()
    }

    async fn wait_for_calls(&self, count: usize) -> Vec<(Vec<String>, String)> {
        until(&format!("{count} notifications"), || {
            self.calls().len() >= count
        })
        .await;
        self.calls()
    }

    async fn stop(self) {
        let _ = self.stop.send(());
        self.task.await.unwrap().unwrap();
    }
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        sleep(Duration::from_millis(20)).await;
    }
}

fn publish(title: &str) -> PublishRequest {
    PublishRequest {
        title: title.into(),
        ..Default::default()
    }
}

#[tokio::test]
async fn a_command_runs_once_each_time_a_message_starts_waiting_for_the_user() {
    let inbox = Inbox::start(
        r#"
        [[notify]]
        name = "desktop"
        command = ["NOTIFY", "-title", "{{ source }}", "-message", "{{ title }}"]

        [[notify]]
        name = "urgent"
        command = ["NOTIFY", "urgent", "{{ id }}"]
        stdin = "{{ body }}"
        match = { label = "urgent" }
        "#,
    )
    .await;
    let client = inbox.client();

    let waiting = client.publish(&publish("Roll back?")).await.unwrap();
    assert_eq!(waiting.status, Status::Pending);
    let calls = inbox.wait_for_calls(1).await;
    assert_eq!(calls[0].0, ["-title", "api", "-message", "Roll back?"]);
    let sent: serde_json::Value = serde_json::from_str(&calls[0].1).unwrap();
    assert_eq!(sent["id"], waiting.id.as_str());

    let triaged = client
        .publish(&PublishRequest {
            subscribers: vec!["bot:triage".parse().unwrap()],
            labels: vec!["urgent".into()],
            body: "the deploy failed".into(),
            ..publish("Deploy failed")
        })
        .await
        .unwrap();
    assert_eq!(triaged.status, Status::Triage);
    let still_pending = client
        .patch(
            &waiting.id,
            &PatchRequest {
                if_version: waiting.version,
                ops: vec![
                    Op::SetStatus(Status::Pending),
                    Op::SetTitle("Roll back now?".into()),
                ],
            },
        )
        .await
        .unwrap();
    assert_eq!(still_pending.status, Status::Pending);
    client
        .patch(
            &triaged.id,
            &PatchRequest {
                if_version: triaged.version,
                ops: vec![Op::SetStatus(Status::Pending)],
            },
        )
        .await
        .unwrap();

    let calls = inbox.wait_for_calls(3).await;
    sleep(Duration::from_millis(300)).await;
    let calls_after = inbox.calls();
    assert_eq!(calls_after.len(), 3, "{calls_after:?}");
    let mut titles: Vec<&[String]> = calls[1..].iter().map(|(args, _)| &args[..]).collect();
    titles.sort();
    assert_eq!(
        titles,
        [
            &["-title", "api", "-message", "Deploy failed"].map(String::from)[..],
            &["urgent", &triaged.id].map(String::from)[..],
        ]
    );
    let urgent = calls.iter().find(|(args, _)| args[0] == "urgent").unwrap();
    assert_eq!(urgent.1, "the deploy failed");
    inbox.stop().await;
}

type Form = Vec<(String, String)>;

#[derive(Clone, Default)]
struct Pushover {
    forms: Arc<Mutex<Vec<Form>>>,
}

async fn pushover_api(State(api): State<Pushover>, body: String) -> (StatusCode, String) {
    let form: Form = serde_urlencoded::from_str(&body).unwrap();
    let bad_user = form
        .iter()
        .any(|(key, value)| key == "user" && value == "bad");
    api.forms.lock().unwrap().push(form);
    if bad_user {
        (
            StatusCode::BAD_REQUEST,
            r#"{"user":"invalid","errors":["user identifier is invalid"],"status":0}"#.into(),
        )
    } else {
        (StatusCode::OK, r#"{"status":1}"#.into())
    }
}

#[tokio::test]
async fn pushover_gets_the_secrets_and_the_rendered_fields() {
    let api = Pushover::default();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .route("/1/messages.json", post(pushover_api))
        .with_state(api.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("token"), "app-token\n").unwrap();
    std::fs::write(dir.path().join("user"), "user-key").unwrap();
    std::fs::write(dir.path().join("bad"), "bad").unwrap();
    let inbox = Inbox::start(&format!(
        r#"
        [[notify]]
        name = "phone"
        pushover = {{ token_file = "{dir}/token", user_file = "{dir}/user", api_url = "http://{addr}/1/messages.json", title = "hc-inbox: {{{{ source }}}}", priority = 1, sound = "siren" }}

        [[notify]]
        name = "broken"
        pushover = {{ token_file = "{dir}/token", user_file = "{dir}/bad", api_url = "http://{addr}/1/messages.json" }}
        "#,
        dir = dir.path().display(),
    ))
    .await;
    let message = inbox
        .client()
        .publish(&PublishRequest {
            url: Some("https://example.com/runs/1".into()),
            ..publish("Deploy failed")
        })
        .await
        .unwrap();
    until("two Pushover requests", || {
        api.forms.lock().unwrap().len() >= 2
    })
    .await;
    let forms = api.forms.lock().unwrap().clone();
    let phone = forms
        .iter()
        .find(|form| {
            form.iter()
                .any(|(key, value)| key == "user" && value == "user-key")
        })
        .unwrap();
    let mut phone = phone.clone();
    phone.sort();
    assert_eq!(
        phone,
        [
            ("message", "Deploy failed"),
            ("priority", "1"),
            ("sound", "siren"),
            ("title", "hc-inbox: api"),
            ("token", "app-token"),
            ("url", "https://example.com/runs/1"),
            ("user", "user-key"),
        ]
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
    );
    assert_eq!(
        inbox.client().get(&message.id).await.unwrap().status,
        Status::Pending
    );
    inbox.stop().await;
}

#[tokio::test]
async fn a_server_with_an_incomplete_method_does_not_start() {
    let dir = tempfile::tempdir().unwrap();
    let mut config: Config = toml::from_str(
        r#"
        [[notify]]
        name = "phone"
        pushover = { token_env = "HC_INBOX_TEST_UNSET_TOKEN", user_env = "HC_INBOX_TEST_UNSET_USER" }
        "#,
    )
    .unwrap();
    config.socket = Some(dir.path().join("s.sock"));
    config.db = Some(dir.path().join("inbox.redb"));
    let err = Server::bind(&config).await.err().unwrap();
    assert!(
        format!("{err:#}").contains("pushover needs token_file"),
        "{err:#}"
    );
}

#[tokio::test]
async fn a_slow_notifier_neither_holds_up_publishes_nor_runs_without_limit() {
    let inbox = Inbox::start(
        r#"
        [[notify]]
        name = "slow"
        command = ["/bin/sh", "-c", "echo started >> DIR/slow.log; exec sleep 10"]
        "#,
    )
    .await;
    let client = inbox.client();
    let started = Instant::now();
    let count = notify::QUEUE + notify::MAX_SENDS + 50;
    for n in 0..count {
        client.publish(&publish(&format!("m{n}"))).await.unwrap();
    }
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{count} publishes took {:?}",
        started.elapsed()
    );
    let running = || {
        std::fs::read_to_string(inbox.dir.path().join("slow.log"))
            .map(|log| log.lines().count())
            .unwrap_or(0)
    };
    until("the first notifications", || running() >= notify::MAX_SENDS).await;
    sleep(Duration::from_millis(500)).await;
    assert_eq!(running(), notify::MAX_SENDS);
    let stopping = Instant::now();
    inbox.stop().await;
    assert!(stopping.elapsed() < Duration::from_secs(5));
}
