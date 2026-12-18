use hc_inbox_proto::{Answer, AnswerRequest, Message, Op, Resolution, Status};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::json;

use crate::app::{App, Connection, Effect, Mode};
use crate::review::{Decision, ReviewEvent, Verdict};
use crate::worker::{Agent, Job, Request, Update};

fn message(id: &str, updated: &str, extra: serde_json::Value) -> Message {
    let mut value = json!({
        "id": id, "version": 1, "status": "pending", "source": "cli", "title": format!("title {id}"),
        "created": "2026-01-02T03:00:00Z", "updated": updated
    });
    value
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    serde_json::from_value(value).unwrap()
}

fn rollback() -> Message {
    message(
        "m1",
        "2026-01-02T03:04:00Z",
        json!({
            "version": 4,
            "body": "The deploy failed.",
            "questions": [
                { "id": "q1", "prompt": "Roll back?", "choices": ["Roll back", "Wait"], "recommended": "Wait" },
                { "id": "q2", "prompt": "Why?" }
            ]
        }),
    )
}

fn app_with(messages: Vec<Message>) -> App {
    let mut app = App::new(false);
    app.update(Update::Connected(messages));
    app
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn ctrl(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
}

fn press(app: &mut App, keys: &str) -> Option<Effect> {
    let mut last = None;
    for c in keys.chars() {
        last = app.handle_key(key(match c {
            '\n' => KeyCode::Enter,
            '\x1b' => KeyCode::Esc,
            c => KeyCode::Char(c),
        }));
    }
    last
}

fn job(effect: Option<Effect>) -> Job {
    match effect {
        Some(Effect::Job(job)) => job,
        other => panic!("expected a job, got {other:?}"),
    }
}

fn answer_request(effect: Option<Effect>) -> AnswerRequest {
    match job(effect).request {
        Request::Answer(request) => request,
        other => panic!("expected an answer, got {other:?}"),
    }
}

fn screen(app: &App) -> String {
    let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
    terminal
        .draw(|frame| crate::ui::render(frame, app))
        .unwrap();
    let buffer = terminal.backend().buffer();
    (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn only_pending_messages_show_until_toggled() {
    let mut app = app_with(vec![
        message("old", "2026-01-02T03:01:00Z", json!({})),
        message("done", "2026-01-02T03:03:00Z", json!({ "status": "done" })),
        message("new", "2026-01-02T03:02:00Z", json!({})),
    ]);
    let ids = |app: &App| -> Vec<String> { app.visible().iter().map(|m| m.id.clone()).collect() };
    assert_eq!(ids(&app), ["new", "old"]);
    press(&mut app, "a");
    assert_eq!(ids(&app), ["done", "new", "old"]);
}

#[test]
fn j_k_and_ctrl_j_ctrl_k_move_the_selection() {
    let mut app = app_with(vec![
        message("a", "2026-01-02T03:03:00Z", json!({})),
        message("b", "2026-01-02T03:02:00Z", json!({})),
        message("c", "2026-01-02T03:01:00Z", json!({})),
    ]);
    assert_eq!(app.selected().unwrap().id, "a");
    press(&mut app, "j");
    app.handle_key(ctrl('j'));
    assert_eq!(app.selected().unwrap().id, "c");
    press(&mut app, "j");
    assert_eq!(app.selected().unwrap().id, "c", "stays on the last");
    app.handle_key(ctrl('k'));
    assert_eq!(app.selected().unwrap().id, "b");
    press(&mut app, "k");
    assert_eq!(app.selected().unwrap().id, "a");
}

#[test]
fn the_selection_follows_its_message_and_falls_to_the_next() {
    let mut app = app_with(vec![
        message("a", "2026-01-02T03:03:00Z", json!({})),
        message("b", "2026-01-02T03:02:00Z", json!({})),
        message("c", "2026-01-02T03:01:00Z", json!({})),
    ]);
    press(&mut app, "j");
    let newer = message("z", "2026-01-02T04:00:00Z", json!({}));
    app.update(Update::Event(Box::new(event(newer))));
    assert_eq!(
        app.selected().unwrap().id,
        "b",
        "a new message doesn't move it"
    );
    let done = message(
        "b",
        "2026-01-02T04:01:00Z",
        json!({ "version": 2, "status": "done" }),
    );
    app.update(Update::Event(Box::new(event(done))));
    assert_eq!(
        app.selected().unwrap().id,
        "c",
        "the next one takes its place in z, a, c"
    );
}

fn event(message: Message) -> hc_inbox_proto::Event {
    serde_json::from_value(json!({
        "seq": 1,
        "change": { "at": "2026-01-02T03:04:05Z", "version": message.version, "event": "created" },
        "message": message,
    }))
    .unwrap()
}

#[test]
fn an_older_version_never_replaces_a_newer_one() {
    let mut app = app_with(vec![message(
        "a",
        "2026-01-02T03:03:00Z",
        json!({ "version": 3, "title": "new" }),
    )]);
    let stale = message(
        "a",
        "2026-01-02T03:01:00Z",
        json!({ "version": 2, "title": "old" }),
    );
    app.update(Update::Event(Box::new(event(stale))));
    assert_eq!(app.selected().unwrap().title, "new");
}

#[test]
fn enter_picks_a_choice_then_takes_an_optional_note() {
    let mut app = app_with(vec![rollback()]);
    assert_eq!(press(&mut app, "\n").map(|_| ()), None);
    let Mode::Choose(choose) = &app.mode else {
        panic!("expected the choices, got {:?}", app.mode);
    };
    assert_eq!(choose.cursor, 1, "starts on the recommended choice");
    press(&mut app, "k\nafter 5pm");
    let request = answer_request(press(&mut app, "\n"));
    assert_eq!(request.if_version, Some(4));
    assert!(!request.done, "q2 is still open");
    assert_eq!(
        request.answers,
        [Answer {
            question: "q1".into(),
            selected: vec!["Roll back".into()],
            other: None,
            note: Some("after 5pm".into()),
        }]
    );
    assert_eq!(app.mode, Mode::Normal);
}

#[test]
fn the_last_open_question_finishes_the_message_with_free_text() {
    let mut answered = rollback();
    answered.answers = vec![Answer {
        question: "q1".into(),
        selected: vec!["Wait".into()],
        other: None,
        note: None,
    }];
    let mut app = app_with(vec![answered]);
    press(&mut app, "\n");
    assert!(matches!(app.mode, Mode::Text { .. }), "q2 has no choices");
    assert!(
        press(&mut app, "\n").is_none(),
        "empty free text sends nothing"
    );
    press(&mut app, "the build is red");
    app.handle_key(ctrl('w'));
    let request = answer_request(press(&mut app, "pink\n"));
    assert!(request.done);
    assert_eq!(request.answers[0].question, "q2");
    assert_eq!(
        request.answers[0].other.as_deref(),
        Some("the build is pink")
    );
    assert!(request.answers[0].selected.is_empty());
}

#[test]
fn other_on_a_choice_question_is_free_text_and_escape_cancels() {
    let mut app = app_with(vec![rollback()]);
    press(&mut app, "\nj\x1b");
    assert_eq!(app.mode, Mode::Normal);
    press(&mut app, "\njj");
    let request = answer_request(press(&mut app, "\nneither\n"));
    assert_eq!(request.answers[0].other.as_deref(), Some("neither"));
    assert!(request.answers[0].selected.is_empty());
}

#[test]
fn a_multi_select_question_takes_every_choice_picked() {
    let mut app = app_with(vec![message(
        "m",
        "2026-01-02T03:04:00Z",
        json!({ "questions": [{ "id": "q1", "prompt": "Which?", "choices": ["A", "B", "C"], "multi": true }] }),
    )]);
    press(&mut app, "\n jj ");
    let request = answer_request(press(&mut app, "\n\n"));
    assert_eq!(request.answers[0].selected, ["A", "C"]);
    assert_eq!(request.answers[0].note, None);
    assert!(request.done);
}

#[test]
fn enter_without_an_open_question_says_so() {
    let mut app = app_with(vec![message("m", "2026-01-02T03:04:00Z", json!({}))]);
    assert!(press(&mut app, "\n").is_none());
    assert!(app.notice.as_ref().unwrap().text.contains("No question"));
}

#[test]
fn d_finishes_and_x_dismisses_with_the_known_version() {
    let mut app = app_with(vec![rollback()]);
    let done = job(press(&mut app, "d"));
    assert_eq!(
        done.request,
        Request::Answer(AnswerRequest {
            if_version: Some(4),
            answers: Vec::new(),
            done: true,
        })
    );
    let dismissed = job(press(&mut app, "x"));
    let Request::Patch(patch) = dismissed.request else {
        panic!("x patches");
    };
    assert_eq!(patch.if_version, 4);
    assert_eq!(
        patch.ops,
        [
            Op::SetStatus(Status::Done),
            Op::SetResolution(Resolution::Dismissed)
        ]
    );
}

#[test]
fn d_on_a_done_message_does_nothing() {
    let mut app = app_with(vec![message(
        "m",
        "2026-01-02T03:04:00Z",
        json!({ "status": "done" }),
    )]);
    press(&mut app, "a");
    assert!(press(&mut app, "d").is_none());
    assert!(app.notice.as_ref().unwrap().error);
}

fn agents() -> Vec<Agent> {
    serde_json::from_value(json!([
        { "address": "t1", "agent": "claude-code", "where": "hc-inbox" },
        { "address": "t2", "agent": "pi", "where": "website" }
    ]))
    .unwrap()
}

fn forward_ops(effect: Option<Effect>) -> Vec<Op> {
    match job(effect).request {
        Request::Patch(patch) => patch.ops,
        other => panic!("expected a patch, got {other:?}"),
    }
}

#[test]
fn f_forwards_to_the_agent_picked_or_the_address_typed() {
    let mut app = app_with(vec![rollback()]);
    assert!(matches!(press(&mut app, "f"), Some(Effect::LoadAgents)));
    app.update(Update::Agents(Ok(agents())));
    press(&mut app, "web");
    let ops = forward_ops(press(&mut app, "\n"));
    assert_eq!(
        ops,
        [
            Op::AddRecipient("hc:t2".parse().unwrap()),
            Op::SetStatus(Status::Done),
            Op::SetResolution(Resolution::Forwarded),
        ]
    );

    press(&mut app, "f");
    app.update(Update::Agents(Ok(agents())));
    app.handle_key(ctrl('j'));
    assert_eq!(
        forward_ops(press(&mut app, "\n"))[0],
        Op::AddRecipient("hc:t2".parse().unwrap())
    );

    press(&mut app, "f");
    app.update(Update::Agents(Err("no hc".into())));
    assert_eq!(
        forward_ops(press(&mut app, "bot:triage\n"))[0],
        Op::AddRecipient("bot:triage".parse().unwrap())
    );
}

#[test]
fn j_and_k_are_typed_in_the_forward_filter() {
    let mut app = app_with(vec![rollback()]);
    press(&mut app, "f");
    press(&mut app, "jk");
    let Mode::Forward(forward) = &app.mode else {
        panic!("still forwarding");
    };
    assert_eq!(forward.query, "jk");
}

#[test]
fn r_starts_a_review_and_again_stops_waiting() {
    let mut app = app_with(vec![message(
        "m",
        "2026-01-02T03:04:00Z",
        json!({ "review": { "kind": "file", "path": "/plan.md" } }),
    )]);
    let Some(Effect::Review { message, cancel }) = press(&mut app, "r") else {
        panic!("r reviews");
    };
    assert_eq!(message.id, "m");
    assert!(app.is_reviewing("m"));
    assert!(press(&mut app, "r").is_none());
    assert!(cancel.load(std::sync::atomic::Ordering::Relaxed));
    assert!(!app.is_reviewing("m"));
}

#[test]
fn r_refuses_a_diff_request_without_a_terminal() {
    let mut app = app_with(vec![message(
        "m",
        "2026-01-02T03:04:00Z",
        json!({ "review": { "kind": "diff", "repo": "/work/app", "base": "main" } }),
    )]);
    assert!(press(&mut app, "r").is_none());
    let notice = app.notice.clone().unwrap();
    assert!(notice.error);
    assert!(notice.text.contains("needs a terminal"), "{}", notice.text);
    assert!(!app.is_reviewing("m"));
}

#[test]
fn r_needs_a_request_or_a_body() {
    let mut app = app_with(vec![message("m", "2026-01-02T03:04:00Z", json!({}))]);
    assert!(press(&mut app, "r").is_none());
    let mut app = app_with(vec![message(
        "m",
        "2026-01-02T03:04:00Z",
        json!({ "body": "a long plan" }),
    )]);
    assert!(matches!(press(&mut app, "r"), Some(Effect::Review { .. })));
}

#[test]
fn a_review_that_reports_nothing_marks_the_message_done_once_open() {
    let mut app = app_with(vec![rollback()]);
    press(&mut app, "r");
    let effect = app.update(Update::Review(ReviewEvent::Opened {
        id: "m1".into(),
        waits: false,
        notice: None,
    }));
    assert_eq!(
        answer_request(effect),
        AnswerRequest {
            if_version: Some(4),
            answers: Vec::new(),
            done: true
        }
    );
    assert!(!app.is_reviewing("m1"));
}

#[test]
fn a_file_review_decision_becomes_the_answer() {
    let decided = |verdict, feedback: Option<&str>, direct| {
        let mut app = app_with(vec![rollback()]);
        press(&mut app, "r");
        let opened = app.update(Update::Review(ReviewEvent::Opened {
            id: "m1".into(),
            waits: true,
            notice: None,
        }));
        assert!(opened.is_none(), "a file review waits for its decision");
        app.update(Update::Review(ReviewEvent::Decided {
            id: "m1".into(),
            decision: Decision {
                decision: verdict,
                feedback: feedback.map(str::to_string),
            },
            direct,
        }))
        .map(|effect| job(Some(effect)).request)
    };
    assert!(matches!(
        decided(Verdict::Annotated, Some("1. fix"), true),
        Some(Request::Answer(AnswerRequest { done: true, .. }))
    ));
    assert!(matches!(
        decided(Verdict::Approved, None, false),
        Some(Request::Answer(AnswerRequest { done: true, .. }))
    ));
    let Some(Request::Reply { reply, finish }) = decided(Verdict::Approved, Some("nit"), false)
    else {
        panic!("an approval with notes replies");
    };
    assert!(finish);
    assert_eq!(reply.text.as_deref(), Some("nit"));
    let Some(Request::Reply { finish, .. }) = decided(Verdict::Annotated, Some("fix"), false)
    else {
        panic!("requested changes reply");
    };
    assert!(!finish, "the message stays pending");
    assert_eq!(decided(Verdict::Dismissed, None, false), None);
}

#[test]
fn a_launch_the_user_stopped_waiting_for_changes_nothing() {
    let mut app = app_with(vec![rollback()]);
    press(&mut app, "rr");
    let effect = app.update(Update::Review(ReviewEvent::Opened {
        id: "m1".into(),
        waits: false,
        notice: None,
    }));
    assert!(effect.is_none());
    assert_eq!(
        app.notice.as_ref().unwrap().text,
        "Stopped waiting for the review"
    );
}

#[test]
fn a_decision_after_the_user_stopped_waiting_is_ignored() {
    let mut app = app_with(vec![rollback()]);
    press(&mut app, "rr");
    let effect = app.update(Update::Review(ReviewEvent::Decided {
        id: "m1".into(),
        decision: Decision {
            decision: Verdict::Approved,
            feedback: None,
        },
        direct: false,
    }));
    assert!(effect.is_none());
}

#[test]
fn a_conflict_shows_the_current_message() {
    let mut app = app_with(vec![rollback()]);
    let mut current = rollback();
    current.version = 5;
    current.title = "changed".into();
    app.update(Update::Rejected {
        label: "Dismissed".into(),
        error: "409".into(),
        current: Some(Box::new(current)),
    });
    assert_eq!(app.selected().unwrap().title, "changed");
    assert!(
        app.notice
            .as_ref()
            .unwrap()
            .text
            .contains("changed meanwhile")
    );
}

#[test]
fn the_screen_shows_the_list_detail_and_questions() {
    let mut app = app_with(vec![
        rollback(),
        message(
            "m2",
            "2026-01-02T03:00:00Z",
            json!({ "body": "line one\nline two" }),
        ),
    ]);
    let shown = screen(&app);
    assert!(shown.contains("Pending (2)"), "{shown}");
    assert!(shown.contains("?2 title m1"), "{shown}");
    assert!(shown.contains("▶ q1: Roll back?"), "{shown}");
    assert!(shown.contains("• Wait  (recommended)"), "{shown}");
    press(&mut app, "j");
    let shown = screen(&app);
    assert!(shown.contains("line two"), "{shown}");
}

#[test]
fn control_characters_in_messages_are_escaped() {
    let app = app_with(vec![message(
        "m",
        "2026-01-02T03:04:00Z",
        json!({ "title": "evil\u{1b}[2J", "body": "bell\u{7}" }),
    )]);
    let shown = screen(&app);
    assert!(shown.contains("evil\\u{1b}[2J"), "{shown}");
    assert!(shown.contains("bell\\u{7}"), "{shown}");
}

#[test]
fn prompts_draw_over_the_screen() {
    let mut app = app_with(vec![rollback()]);
    press(&mut app, "\n");
    let shown = screen(&app);
    assert!(shown.contains("Other…"), "{shown}");
    press(&mut app, "\x1b?");
    assert!(screen(&app).contains("forward to an hc agent or bot"));
}

#[test]
fn a_lost_connection_shows_in_the_footer() {
    let mut app = App::new(false);
    assert!(screen(&app).contains("Connecting"));
    app.update(Update::Disconnected("refused".into()));
    assert_eq!(app.connection, Connection::Lost("refused".into()));
    assert!(screen(&app).contains("Not connected: refused"));
}
