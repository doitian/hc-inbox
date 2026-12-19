//! Notifications, against a fake command that logs what it is given and a mock Pushover API.
//!
//! The fake is a shell script, so these run on Unix only; what they cover doesn't depend on the platform.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use hc_inbox_proto::{Client, Endpoint, Op, PatchRequest, PublishRequest, Status};
use hc_inbox_server::{Config, Server};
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
        Self::start_in(
            tempfile::Builder::new().prefix("hcn").tempdir().unwrap(),
            config,
        )
        .await
    }

    /// Stops the server and starts another on the same database.
    async fn restart(self, config: &str) -> Self {
        let _ = self.stop.send(());
        self.task.await.unwrap().unwrap();
        Self::start_in(self.dir, config).await
    }

    async fn start_in(dir: tempfile::TempDir, config: &str) -> Self {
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
        Client::new(Endpoint::Local(self.socket.clone()))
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

const TIMING: &str = r#"
notify_after = "400ms"
notify_interval = "1500ms"
"#;

fn digest(stdin: &str) -> (u64, u64, Vec<String>) {
    let digest: serde_json::Value = serde_json::from_str(stdin).unwrap();
    let titles = digest["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| message["title"].as_str().unwrap().to_owned())
        .collect();
    (
        digest["count"].as_u64().unwrap(),
        digest["new"].as_u64().unwrap(),
        titles,
    )
}

#[tokio::test]
async fn messages_pending_long_enough_are_told_of_together_once_an_interval_across_methods() {
    let inbox = Inbox::start(&format!(
        r#"{TIMING}
        [[notify]]
        name = "desktop"
        command = ["NOTIFY", "desktop", "{{{{ count }}}}"]

        [[notify]]
        name = "urgent"
        command = ["NOTIFY", "urgent"]
        stdin = "{{{{ count }}}}:{{% for m in messages %}}{{{{ m.id }}}};{{% endfor %}}"
        match = {{ label = "urgent" }}
        "#
    ))
    .await;
    let client = inbox.client();

    let started = Instant::now();
    let first = client.publish(&publish("Roll back?")).await.unwrap();
    assert_eq!(first.status, Status::Pending);
    let handled = client.publish(&publish("Answered in time")).await.unwrap();
    client
        .patch(
            &handled.id,
            &PatchRequest {
                if_version: handled.version,
                ops: vec![Op::SetStatus(Status::Done)],
            },
        )
        .await
        .unwrap();
    let triaged = client
        .publish(&PublishRequest {
            subscribers: vec!["bot:triage".parse().unwrap()],
            labels: vec!["urgent".into()],
            ..publish("Deploy failed")
        })
        .await
        .unwrap();
    assert_eq!(triaged.status, Status::Triage);

    let calls = inbox.wait_for_calls(1).await;
    let sent_first = Instant::now();
    assert!(started.elapsed() >= Duration::from_millis(400));
    assert_eq!(calls[0].0, ["desktop", "1"]);
    assert_eq!(digest(&calls[0].1), (1, 1, vec!["Roll back?".to_owned()]));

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
    client.publish(&publish("Merge?")).await.unwrap();

    inbox.wait_for_calls(2).await;
    let sent_second = Instant::now();
    assert!(
        sent_second - sent_first >= Duration::from_millis(1000),
        "{:?}",
        sent_second - sent_first
    );
    let calls = inbox.wait_for_calls(3).await;
    assert!(
        sent_second.elapsed() >= Duration::from_millis(1000),
        "the interval is shared by both methods: {:?}",
        sent_second.elapsed()
    );
    let desktop = calls[1..]
        .iter()
        .find(|(args, _)| args[0] == "desktop")
        .unwrap();
    assert_eq!(desktop.0, ["desktop", "3"]);
    let (count, new, mut titles) = digest(&desktop.1);
    titles.sort();
    assert_eq!((count, new), (3, 2));
    assert_eq!(titles, ["Deploy failed", "Merge?"]);
    let urgent = calls.iter().find(|(args, _)| args[0] == "urgent").unwrap();
    assert_eq!(urgent.1, format!("1:{};", triaged.id));

    sleep(Duration::from_millis(2000)).await;
    assert_eq!(inbox.calls().len(), 3, "{:?}", inbox.calls());
    inbox.stop().await;
}

#[tokio::test]
async fn messages_still_pending_after_a_restart_are_told_of_again() {
    let config = format!(
        r#"{TIMING}
        [[notify]]
        name = "desktop"
        command = ["NOTIFY"]
        "#
    );
    let inbox = Inbox::start(&config).await;
    inbox
        .client()
        .publish(&publish("Roll back?"))
        .await
        .unwrap();
    inbox.wait_for_calls(1).await;
    let inbox = inbox.restart(&config).await;
    let calls = inbox.wait_for_calls(2).await;
    assert_eq!(digest(&calls[1].1), (1, 1, vec!["Roll back?".to_owned()]));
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
        r#"{TIMING}
        [[notify]]
        name = "phone"
        pushover = {{ token_file = "{dir}/token", user_file = "{dir}/user", api_url = "http://{addr}/1/messages.json", title = "hc-inbox: {{{{ messages[0].source }}}}", priority = 1, sound = "siren" }}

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
            ("message", "1 message waits for you\n- Deploy failed"),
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
async fn a_slow_notifier_neither_holds_up_publishes_nor_runs_twice_at_once() {
    let inbox = Inbox::start(
        r#"
        notify_after = "0s"
        notify_interval = "0s"

        [[notify]]
        name = "slow"
        command = ["/bin/sh", "-c", "echo started >> DIR/slow.log; exec sleep 10"]
        "#,
    )
    .await;
    let client = inbox.client();
    let started = Instant::now();
    for n in 0..200 {
        client.publish(&publish(&format!("m{n}"))).await.unwrap();
    }
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "200 publishes took {:?}",
        started.elapsed()
    );
    let running = || {
        std::fs::read_to_string(inbox.dir.path().join("slow.log"))
            .map(|log| log.lines().count())
            .unwrap_or(0)
    };
    until("the notification", || running() >= 1).await;
    sleep(Duration::from_millis(500)).await;
    assert_eq!(running(), 1);
    let stopping = Instant::now();
    inbox.stop().await;
    assert!(stopping.elapsed() < Duration::from_secs(5));
}
