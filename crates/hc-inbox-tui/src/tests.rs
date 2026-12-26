use hc_inbox_proto::{Answer, AnswerRequest, Message, Op, Resolution, Status};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use serde_json::json;

use crate::app::{Answering, App, Connection, Effect, Focus, Mode, Tab, mention};
use crate::review::{Decision, ReviewEvent, Verdict};
use crate::worker::{Agent, Job, Request, SendFailed, Update};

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
            '\t' => KeyCode::Tab,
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

fn confirm_close(app: &mut App, keys: &str) -> Option<Effect> {
    assert!(
        press(app, keys).is_none(),
        "nothing sent before confirmation"
    );
    assert!(screen(app).contains("y confirm"), "{}", screen(app));
    press(app, "y")
}

fn answer_request(effect: Option<Effect>) -> AnswerRequest {
    match job(effect).request {
        Request::Answer(request) => request,
        other => panic!("expected an answer, got {other:?}"),
    }
}

fn screen(app: &App) -> String {
    screen_sized(app, 100, 30)
}

fn screen_sized(app: &App, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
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
fn tabs_separate_pending_tracking_and_all_and_switch_with_tab() {
    let mut app = app_with(vec![
        message("old", "2026-01-02T03:01:00Z", json!({})),
        message("done", "2026-01-02T03:05:00Z", json!({ "status": "done" })),
        message(
            "tracked_pending",
            "2026-01-02T03:04:00Z",
            json!({
                "linear": { "id": "i1", "identifier": "ENG-1", "url": "https://linear.app/i1", "linked": true }
            }),
        ),
        message(
            "tracked_triage",
            "2026-01-02T03:03:00Z",
            json!({
                "status": "triage",
                "linear": { "id": "i2", "identifier": "ENG-2", "url": "https://linear.app/i2", "linked": true }
            }),
        ),
        message("new", "2026-01-02T03:02:00Z", json!({})),
    ]);
    let ids = |app: &App| -> Vec<String> { app.visible().iter().map(|m| m.id.clone()).collect() };
    assert_eq!(app.tab, Tab::Pending);
    assert_eq!(ids(&app), ["new", "old"]);

    press(&mut app, "\t");
    assert_eq!(app.tab, Tab::Tracking);
    assert_eq!(ids(&app), ["tracked_pending", "tracked_triage"]);

    press(&mut app, "\t");
    assert_eq!(app.tab, Tab::All);
    assert_eq!(
        ids(&app),
        ["done", "tracked_pending", "tracked_triage", "new", "old"]
    );

    press(&mut app, "\t");
    assert_eq!(app.tab, Tab::Pending);

    app.handle_key(key(KeyCode::BackTab));
    assert_eq!(app.tab, Tab::All);
    app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT));
    assert_eq!(app.tab, Tab::Tracking);

    press(&mut app, "aa");
    assert_eq!(app.tab, Tab::Pending);
    press(&mut app, "a");
    assert_eq!(app.tab, Tab::Tracking);
    press(&mut app, "A");
    assert_eq!(app.tab, Tab::Pending);
    app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::SHIFT));
    assert_eq!(app.tab, Tab::All);
    app.handle_key(KeyEvent::new(KeyCode::Char('A'), KeyModifiers::SHIFT));
    assert_eq!(app.tab, Tab::Tracking);
    app.handle_key(ctrl('a'));
    assert_eq!(app.tab, Tab::Tracking, "modified letters stay inert");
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
fn copy_prompt_uses_the_selected_id_without_copying_message_contents() {
    let mut app = app_with(vec![
        message("first", "2026-01-02T03:02:00Z", json!({})),
        message("here", "2026-01-02T03:01:00Z", json!({})),
    ]);
    assert!(screen(&app).contains("ctrl-y copy prompt"));
    press(&mut app, "j");
    let Some(Effect::CopyPrompt(prompt)) = app.handle_key(ctrl('y')) else {
        panic!("expected a prompt");
    };
    assert!(
        prompt.contains("`hc-inbox-cli show here --json`"),
        "{prompt}"
    );
    assert!(!prompt.contains("title here"));

    let mut app = app_with(vec![message(
        "msg_123",
        "2026-01-02T03:00:00Z",
        json!({"status":"done","title":"private","body":"private","payload":{"value":"private"}}),
    )]);
    assert!(app.handle_key(ctrl('y')).is_none());
    assert!(screen(&app).contains("Select a message"));
    press(&mut app, "\t\tp");
    let Some(Effect::CopyPrompt(prompt)) = app.handle_key(ctrl('y')) else {
        panic!("done messages also have an agent prompt");
    };
    assert!(prompt.contains("show msg_123 --json"));
    assert!(!prompt.contains("private"));
}

#[test]
fn copying_cannot_confirm_a_close_or_embed_commands_from_an_id() {
    let mut app = app_with(vec![rollback()]);
    press(&mut app, "d");
    assert!(app.handle_key(ctrl('y')).is_none());
    assert!(screen(&app).contains("y confirm"));

    let mut app = app_with(vec![message("bad;cmd", "2026-01-02T03:00:00Z", json!({}))]);
    assert!(app.handle_key(ctrl('y')).is_none());
    assert!(screen(&app).contains("Cannot copy prompt"));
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

fn form(app: &App) -> &Answering {
    match &app.mode {
        Mode::Answer(form) => form,
        other => panic!("expected the answer form, got {other:?}"),
    }
}

/// What the server does with `request` to `message`, told to the app as the job's result.
fn save(app: &mut App, mut message: Message, request: &AnswerRequest) -> Message {
    message.record_answers(&request.answers).unwrap();
    message.version += 1;
    if request.done {
        message.status = Status::Done;
    }
    let ticket = match &app.mode {
        Mode::Answer(form) => form.sending,
        _ => None,
    };
    app.update(Update::Saved {
        label: "Answered".into(),
        message: Box::new(message.clone()),
        ticket,
    });
    message
}

fn choices(id: &str, count: usize) -> Message {
    let questions: Vec<_> = (1..=count)
        .map(
            |n| json!({ "id": format!("q{n}"), "prompt": format!("Q{n}?"), "choices": ["A", "B"] }),
        )
        .collect();
    message(
        id,
        "2026-01-02T03:04:00Z",
        json!({ "questions": questions }),
    )
}

#[test]
fn enter_sends_the_choice_with_its_note_then_moves_to_the_next_open_question() {
    let mut app = app_with(vec![rollback()]);
    assert_eq!(press(&mut app, "\n").map(|_| ()), None);
    assert_eq!(
        form(&app).entry().cursor,
        1,
        "starts on the recommended choice"
    );
    assert!(press(&mut app, "1\tafter 5pm, also do option 2").is_none());
    let request = answer_request(press(&mut app, "\n"));
    assert_eq!(request.if_version, Some(4));
    assert!(!request.done, "q2 is still open");
    assert_eq!(
        request.answers,
        [Answer {
            question: "q1".into(),
            selected: vec!["Roll back".into()],
            other: None,
            note: Some("after 5pm, also do option 2".into()),
        }]
    );
    assert!(
        press(&mut app, "jx\n").is_none(),
        "keys wait for the answer to be saved"
    );
    let saved = save(&mut app, rollback(), &request);
    let answering = form(&app);
    assert_eq!(answering.current, 1);
    assert_eq!(answering.focus, Focus::Other, "q2 has no choices");
    assert_eq!(answering.version, 5);
    let request = answer_request(press(&mut app, "because of option 1\n"));
    assert_eq!(
        request.answers[0].other.as_deref(),
        Some("because of option 1")
    );
    assert_eq!(request.if_version, Some(5));
    assert!(request.done);
    save(&mut app, saved, &request);
    assert_eq!(app.mode, Mode::Normal);
}

#[test]
fn tab_moves_between_the_choices_and_the_note_which_takes_any_key() {
    let mut app = app_with(vec![rollback()]);
    press(&mut app, "\n\tj k");
    assert_eq!(form(&app).focus, Focus::Note);
    app.handle_key(key(KeyCode::Up));
    assert_eq!(form(&app).entry().cursor, 0, "arrows still move the choice");
    press(&mut app, "\t");
    assert_eq!(form(&app).focus, Focus::Choices);
    assert_eq!(form(&app).entry().note, "j k");
    let request = answer_request(press(&mut app, "\n"));
    assert_eq!(request.answers[0].selected, ["Roll back"]);
    assert_eq!(request.answers[0].note.as_deref(), Some("j k"));

    let mut app = app_with(vec![rollback()]);
    press(&mut app, "\n\tx\x1b");
    assert_eq!(form(&app).focus, Focus::Choices, "esc leaves the note");
    press(&mut app, "\x1b");
    assert_eq!(app.mode, Mode::Normal);
}

#[test]
fn pasting_into_a_text_box_inserts_the_text_instead_of_its_keys() {
    let mut app = app_with(vec![rollback()]);
    press(&mut app, "\n\t");
    app.handle_paste(
        "first line\r\nsecond line\rthird\tfourth\u{2028}fifth\u{2029}sixth\u{85}seventh\x07",
    );
    assert_eq!(
        form(&app).entry().note,
        "first line second line third fourth fifth sixth seventh"
    );
    assert!(matches!(app.mode, Mode::Answer(_)));
    let request = answer_request(press(&mut app, "\n"));
    assert_eq!(
        request.answers[0].note.as_deref(),
        Some("first line second line third fourth fifth sixth seventh")
    );
    app.handle_paste("late");
    assert_eq!(
        form(&app).entry().note,
        "first line second line third fourth fifth sixth seventh",
        "pasting waits for the server to save the answer"
    );

    let mut app = app_with(vec![rollback()]);
    press(&mut app, "\n");
    app.handle_paste("ignored while choosing");
    assert_eq!(form(&app).entry().other, "");
    assert_eq!(form(&app).entry().note, "");
    press(&mut app, "j ");
    app.handle_paste("other\nanswer");
    assert_eq!(form(&app).entry().other, "other answer");
    assert_eq!(form(&app).focus, Focus::Other);

    let mut app = app_with(vec![rollback()]);
    press(&mut app, "\n");
    press(&mut app, "j ");
    app.handle_paste("\n");
    assert_eq!(form(&app).entry().other, " ");
    assert!(
        press(&mut app, "\n").is_none(),
        "blank other text cannot send"
    );
    assert_eq!(form(&app).focus, Focus::Other);

    let mut app = app_with(vec![rollback()]);
    press(&mut app, "\n");
    app.handle_key(key(KeyCode::Right));
    app.handle_paste("free\ntext");
    assert_eq!(form(&app).entry().other, "free text");
}

#[test]
fn pasting_into_the_chat_box_or_forward_filter_does_not_send() {
    let mut app = open_chat();
    press(&mut app, "@tri\n");
    app.handle_paste("line one\nline two");
    assert_eq!(chat(&app).text, "line one line two");
    assert_eq!(chat(&app).recipients, ["bot:triage".parse().unwrap()]);

    let mut app = app_with(vec![rollback()]);
    assert!(matches!(press(&mut app, "f"), Some(Effect::LoadAgents)));
    app.update(Update::Agents(Ok(chat_agents())));
    app.handle_paste("fix\r\nlogin");
    let Mode::Forward(forward) = &app.mode else {
        panic!("still forwarding");
    };
    assert_eq!(forward.query, "fix login");

    let mut app = app_with(vec![rollback()]);
    app.handle_paste("qx\nd");
    assert_eq!(
        app.mode,
        Mode::Normal,
        "pasting in the list acts on no keys"
    );
    assert_eq!(app.selected().unwrap().status, Status::Pending);
}

#[test]
fn left_and_right_move_between_questions_and_keep_what_was_typed() {
    let mut app = app_with(vec![rollback()]);
    press(&mut app, "\n");
    app.handle_key(key(KeyCode::Left));
    assert_eq!(form(&app).current, 0, "stops at the first");
    app.handle_key(key(KeyCode::Right));
    assert_eq!(form(&app).current, 1);
    press(&mut app, "half");
    app.handle_key(key(KeyCode::Right));
    assert_eq!(form(&app).current, 1, "stops at the last");
    assert_eq!(form(&app).entry().other, "half", "still typing");
    app.handle_key(key(KeyCode::Left));
    assert_eq!(form(&app).focus, Focus::Choices);
    app.handle_key(key(KeyCode::Right));
    assert_eq!(form(&app).entry().other, "half");
}

#[test]
fn a_skipped_question_comes_back_after_the_ones_after_it() {
    let mut app = app_with(vec![choices("m", 3)]);
    press(&mut app, "\n");
    app.handle_key(key(KeyCode::Right));
    let request = answer_request(press(&mut app, "\n"));
    assert_eq!(request.answers[0].question, "q2");
    assert!(!request.done);
    let message = save(&mut app, choices("m", 3), &request);
    assert_eq!(form(&app).current, 2);
    let request = answer_request(press(&mut app, "\n"));
    assert!(!request.done, "q1 was skipped");
    let message = save(&mut app, message, &request);
    assert_eq!(form(&app).current, 0, "wraps to q1");
    let request = answer_request(press(&mut app, "j\n"));
    assert_eq!(request.answers[0].selected, ["B"]);
    assert!(request.done);
    save(&mut app, message, &request);
    assert_eq!(app.mode, Mode::Normal);
}

#[test]
fn an_answer_already_given_shows_and_can_be_changed() {
    let mut answered = rollback();
    answered.answers = vec![Answer {
        question: "q1".into(),
        selected: vec!["Wait".into()],
        other: None,
        note: Some("until 5pm".into()),
    }];
    let mut app = app_with(vec![answered.clone()]);
    press(&mut app, "\n");
    assert_eq!(form(&app).current, 1, "opens on the open question");
    assert_eq!(form(&app).answered, [true, false]);
    app.handle_key(key(KeyCode::Left));
    assert_eq!(form(&app).entry().cursor, 1);
    assert_eq!(form(&app).entry().note, "until 5pm");
    let request = answer_request(press(&mut app, "k\n"));
    assert_eq!(request.answers[0].selected, ["Roll back"]);
    assert_eq!(request.answers[0].note.as_deref(), Some("until 5pm"));
    assert!(!request.done, "q2 is still open");
    save(&mut app, answered.clone(), &request);
    assert_eq!(form(&app).current, 1);

    answered.answers.push(Answer {
        question: "q2".into(),
        selected: Vec::new(),
        other: Some("red build".into()),
        note: None,
    });
    let mut app = app_with(vec![answered]);
    press(&mut app, "\n");
    assert_eq!(
        form(&app).current,
        0,
        "every question is answered: opens on the first"
    );
    let request = answer_request(press(&mut app, "\n"));
    assert!(
        request.done,
        "changing the last answer finishes the message"
    );
}

#[test]
fn changing_a_choice_to_other_drops_the_choice() {
    let mut answered = rollback();
    answered.answers = vec![Answer {
        question: "q1".into(),
        selected: vec!["Wait".into()],
        other: None,
        note: None,
    }];
    let mut app = app_with(vec![answered]);
    press(&mut app, "\n");
    app.handle_key(key(KeyCode::Left));
    assert!(press(&mut app, "oapply 1, but not yet").is_none());
    app.handle_key(key(KeyCode::Up));
    assert_eq!(
        form(&app).focus,
        Focus::Choices,
        "leaving Other… leaves its text"
    );
    app.handle_key(key(KeyCode::Down));
    let request = answer_request(press(&mut app, "\n"));
    assert!(request.answers[0].selected.is_empty());
    assert_eq!(
        request.answers[0].other.as_deref(),
        Some("apply 1, but not yet")
    );
}

#[test]
fn a_multi_select_answer_keeps_its_other_text_wherever_the_cursor_is() {
    let mut app = app_with(vec![message(
        "m",
        "2026-01-02T03:04:00Z",
        json!({
            "questions": [{ "id": "q1", "prompt": "Which?", "choices": ["A", "B"], "multi": true }],
            "answers": [{ "question": "q1", "selected": ["A"], "other": "and C" }]
        }),
    )]);
    press(&mut app, "\n");
    assert_eq!(form(&app).entry().cursor, 2, "starts on Other…");
    let request = answer_request(press(&mut app, "k \n"));
    assert_eq!(request.answers[0].selected, ["A", "B"]);
    assert_eq!(request.answers[0].other.as_deref(), Some("and C"));
}

#[test]
fn digits_toggle_multi_select_choices_without_sending() {
    let mut message = rollback();
    message.questions[0].multi = true;
    let mut app = app_with(vec![message]);
    assert!(press(&mut app, "\n12109").is_none());
    assert_eq!(
        form(&app).entry().cursor,
        0,
        "0 and unavailable digits do not move"
    );
    assert!(app.handle_key(ctrl('1')).is_none());
    assert!(app.handle_key(ctrl('o')).is_none());
    assert_eq!(form(&app).focus, Focus::Choices);
    let request = answer_request(press(&mut app, "oand option 1 tomorrow\n"));
    assert_eq!(request.answers[0].selected, ["Wait"]);
    assert_eq!(
        request.answers[0].other.as_deref(),
        Some("and option 1 tomorrow")
    );
}

#[test]
fn an_answer_is_sent_against_the_version_its_prompt_opened_on() {
    let mut app = app_with(vec![rollback()]);
    press(&mut app, "\n");
    let mut answered_elsewhere = rollback();
    answered_elsewhere.version = 5;
    answered_elsewhere.answers = vec![Answer {
        question: "q1".into(),
        selected: vec!["Wait".into()],
        other: None,
        note: None,
    }];
    app.update(Update::Event(Box::new(event(answered_elsewhere.clone()))));
    assert_eq!(form(&app).current, 0, "the prompt stays where it was");
    let request = answer_request(press(&mut app, "k\n"));
    assert_eq!(
        request.if_version,
        Some(4),
        "the stale draft conflicts instead of replacing the other answer"
    );
    app.update(Update::Saved {
        label: "Answered".into(),
        message: Box::new(answered_elsewhere),
        ticket: None,
    });
    assert!(
        form(&app).sending.is_some(),
        "a save of another job is not this one's"
    );
    app.update(Update::Rejected {
        label: "Answered".into(),
        error: "409".into(),
        current: None,
        ticket: form(&app).sending,
    });
    assert_eq!(app.mode, Mode::Normal);
    assert!(app.notice.as_ref().unwrap().error);

    let mut app = app_with(vec![rollback()]);
    press(&mut app, "f");
    let mut newer = rollback();
    newer.version = 5;
    app.update(Update::Event(Box::new(event(newer))));
    assert!(press(&mut app, "bot:triage\n\n").is_none());
    assert!(screen(&app).contains("Message changed; nothing sent"));
}

#[test]
fn a_result_for_an_earlier_form_leaves_a_reopened_one_alone() {
    let mut app = app_with(vec![rollback()]);
    let first = job(press(&mut app, "\n\n"));
    press(&mut app, "\x1b");
    let second = answer_request(press(&mut app, "\n\n"));
    let sending = form(&app).sending;
    assert_ne!(first.ticket, sending);
    app.update(first.clone().unsent("409".into()));
    assert_eq!(
        form(&app).sending,
        sending,
        "the earlier refusal is not this one's"
    );
    let Request::Answer(request) = &first.request else {
        panic!("expected an answer");
    };
    let mut saved = rollback();
    saved.record_answers(&request.answers).unwrap();
    saved.version += 1;
    app.update(Update::Saved {
        label: "Answered".into(),
        message: Box::new(saved),
        ticket: first.ticket,
    });
    assert_eq!(
        form(&app).current,
        0,
        "the earlier save does not advance it"
    );
    assert_eq!(form(&app).sending, sending);
    save(&mut app, rollback(), &second);
    assert_eq!(form(&app).current, 1);
}

#[test]
fn an_answer_that_could_not_be_queued_closes_the_form_with_the_error() {
    let mut app = app_with(vec![rollback()]);
    let answer = job(press(&mut app, "\n\n"));
    app.update(answer.unsent("the request thread stopped".into()));
    assert_eq!(app.mode, Mode::Normal);
    let notice = app.notice.as_ref().unwrap();
    assert!(notice.error);
    assert!(
        notice.text.contains("the request thread stopped"),
        "{notice:?}"
    );
}

#[test]
fn escape_while_sending_closes_the_form() {
    let mut app = app_with(vec![rollback()]);
    let request = answer_request(press(&mut app, "\n\n"));
    press(&mut app, "\x1b");
    assert_eq!(app.mode, Mode::Normal);
    save(&mut app, rollback(), &request);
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
    assert_eq!(form(&app).focus, Focus::Other, "q2 has no choices");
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
fn skipping_a_blank_free_text_question_finishes_with_the_answers_given() {
    let mut answered = rollback();
    answered.version = 3;
    answered.answers = vec![Answer {
        question: "q1".into(),
        selected: vec!["Wait".into()],
        other: None,
        note: None,
    }];
    let mut app = app_with(vec![answered]);
    press(&mut app, "\n");
    assert_eq!(form(&app).focus, Focus::Other, "q2 has no choices");
    press(&mut app, "   ");
    assert!(screen(&app).contains("enter finish"), "{}", screen(&app));
    let request = answer_request(confirm_close(&mut app, "\n"));
    assert_eq!(request.if_version, Some(3));
    assert!(request.done);
    assert_eq!(request.answers.len(), 1, "the saved q1 answer goes with it");
    assert_eq!(request.answers[0].question, "q1");
    assert_eq!(request.answers[0].selected, ["Wait"]);
}

#[test]
fn blank_questions_are_skipped_in_turn_until_none_is_left_open() {
    let msg = message(
        "m",
        "2026-01-02T03:04:00Z",
        json!({
            "questions": [
                { "id": "q1", "prompt": "Why?" },
                { "id": "q2", "prompt": "Which?", "choices": ["A", "B"] },
                { "id": "q3", "prompt": "Anything else?" }
            ]
        }),
    );
    let mut app = app_with(vec![msg.clone()]);
    press(&mut app, "\n");
    assert!(screen(&app).contains("enter skip"), "{}", screen(&app));
    assert!(press(&mut app, "\n").is_none(), "q1 is skipped");
    assert_eq!(form(&app).current, 1);
    press(&mut app, "\x1b");
    press(&mut app, "\n");
    assert_eq!(form(&app).current, 0, "skips last only for the open form");
    assert!(press(&mut app, "\n").is_none(), "q1 is skipped again");
    assert_eq!(form(&app).current, 1);
    assert!(screen(&app).contains("enter send"), "{}", screen(&app));
    let request = answer_request(press(&mut app, "\n"));
    assert!(!request.done, "q3 is still open");
    let saved = save(&mut app, msg, &request);
    assert_eq!(form(&app).current, 2, "the skipped q1 does not come back");
    assert!(screen(&app).contains("enter finish"), "{}", screen(&app));
    let request = answer_request(confirm_close(&mut app, "\n"));
    assert!(request.done, "the last blank question finishes the message");
    assert_eq!(request.answers.len(), 1, "the saved q2 answer goes with it");
    assert_eq!(request.answers[0].question, "q2");
    save(&mut app, saved, &request);
    assert_eq!(app.mode, Mode::Normal);
}

#[test]
fn clearing_a_saved_free_text_answer_does_not_erase_it() {
    let msg = message(
        "m",
        "2026-01-02T03:04:00Z",
        json!({
            "version": 2,
            "questions": [{ "id": "q1", "prompt": "Why?" }],
            "answers": [{ "question": "q1", "selected": [], "other": "earlier" }]
        }),
    );
    let mut app = app_with(vec![msg.clone()]);
    press(&mut app, "\n");
    assert_eq!(form(&app).entry().other, "earlier");
    app.handle_key(ctrl('u'));
    let request = answer_request(press(&mut app, "\n"));
    assert!(request.done);
    assert_eq!(request.answers.len(), 1, "the saved answer is resent");
    assert_eq!(request.answers[0].other.as_deref(), Some("earlier"));
    let saved = save(&mut app, msg, &request);
    assert_eq!(saved.answers[0].other.as_deref(), Some("earlier"));
    assert_eq!(app.mode, Mode::Normal);
}

#[test]
fn skipping_every_blank_question_in_a_row_finishes_the_message() {
    let msg = message(
        "m",
        "2026-01-02T03:04:00Z",
        json!({
            "questions": [
                { "id": "q1", "prompt": "Why?" },
                { "id": "q2", "prompt": "Anything else?" }
            ]
        }),
    );
    let mut app = app_with(vec![msg.clone()]);
    press(&mut app, "\n");
    assert!(press(&mut app, "\n").is_none());
    assert_eq!(form(&app).current, 1);
    let request = answer_request(confirm_close(&mut app, "\n"));
    assert!(request.done);
    assert!(request.answers.is_empty());
    save(&mut app, msg, &request);
    assert_eq!(app.mode, Mode::Normal);
}

#[test]
fn a_terminal_review_finishes_with_the_saved_answers_in_both_visiting_orders() {
    let original = message(
        "m",
        "2026-01-02T03:04:00Z",
        json!({
            "version": 4,
            "questions": [
                { "id": "q1", "prompt": "Roll back?", "choices": ["Roll back", "Wait"], "recommended": "Wait" },
                { "id": "q2", "prompt": "Why?" }
            ],
            "review": { "kind": "diff", "uncommitted": true, "terminal": "t12" }
        }),
    );

    let mut app = app_with(vec![original.clone()]);
    press(&mut app, "\n");
    let first = answer_request(press(&mut app, "\n"));
    assert!(!first.done);
    let saved = save(&mut app, original.clone(), &first);
    assert_eq!(form(&app).version, 5);
    assert_eq!(form(&app).current, 1);
    let finish = answer_request(confirm_close(&mut app, "\n"));
    assert_eq!(finish.if_version, Some(5));
    assert!(finish.done);
    assert_eq!(finish.answers, first.answers, "q1 is resent unchanged");
    save(&mut app, saved, &finish);
    assert_eq!(app.mode, Mode::Normal);

    let mut app = app_with(vec![original]);
    press(&mut app, "\n");
    app.handle_key(key(KeyCode::Right));
    assert!(press(&mut app, "\n").is_none(), "blank q2 is skipped");
    assert_eq!(form(&app).current, 0);
    let finish = answer_request(confirm_close(&mut app, "\n"));
    assert!(finish.done);
    assert_eq!(
        finish.answers, first.answers,
        "answering q1 last sends it too"
    );
}

#[test]
fn skipping_a_blank_question_then_answering_the_last_one_finishes() {
    let msg = message(
        "m",
        "2026-01-02T03:04:00Z",
        json!({
            "questions": [
                { "id": "q1", "prompt": "Why?" },
                { "id": "q2", "prompt": "Which?", "choices": ["A", "B"] }
            ]
        }),
    );
    let mut app = app_with(vec![msg]);
    press(&mut app, "\n");
    assert!(press(&mut app, "\n").is_none(), "blank q1 is skipped");
    assert_eq!(form(&app).current, 1);
    let request = answer_request(confirm_close(&mut app, "\n"));
    assert!(request.done, "q2 is the last open question");
    assert_eq!(request.answers[0].question, "q2");
}

#[test]
fn a_stale_blank_finish_closes_the_form_with_the_conflict() {
    let msg = message(
        "m",
        "2026-01-02T03:04:00Z",
        json!({ "questions": [{ "id": "q1", "prompt": "Why?" }] }),
    );
    let mut app = app_with(vec![msg.clone()]);
    press(&mut app, "\n");
    let finish = job(confirm_close(&mut app, "\n"));
    assert!(form(&app).sending.is_some());
    let mut current = msg;
    current.version += 1;
    app.update(Update::Rejected {
        label: finish.label,
        error: "409".into(),
        current: Some(Box::new(current)),
        ticket: finish.ticket,
    });
    assert_eq!(app.mode, Mode::Normal);
    assert!(app.notice.as_ref().unwrap().error);
}

#[test]
fn other_on_a_choice_question_is_free_text_and_escape_cancels() {
    let mut app = app_with(vec![rollback()]);
    press(&mut app, "\nj\x1b");
    assert_eq!(app.mode, Mode::Normal);
    press(&mut app, "\njj\n");
    assert_eq!(form(&app).focus, Focus::Other);
    press(&mut app, "\x1b");
    assert_eq!(form(&app).focus, Focus::Choices, "esc leaves the text");
    assert!(
        press(&mut app, "\n").is_none(),
        "other without text asks for it"
    );
    let request = answer_request(press(&mut app, "neither\n"));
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
    let request = answer_request(press(&mut app, "\n"));
    assert_eq!(request.answers[0].selected, ["A", "C"]);
    assert_eq!(request.answers[0].note, None);
    assert!(request.done);
}

#[test]
fn the_answer_form_shows_the_questions_choices_and_note() {
    let mut app = app_with(vec![rollback()]);
    press(&mut app, "\n");
    let shown = screen(&app);
    assert!(shown.contains("Answer 1/2"), "{shown}");
    assert!(shown.contains(" 1  2 "), "{shown}");
    assert!(shown.contains("│ Roll back?"), "{shown}");
    assert!(shown.contains("○ 1. Roll back"), "{shown}");
    assert!(shown.contains("› ● 2. Wait  (recommended)"), "{shown}");
    assert!(shown.contains("○ o. Other…"), "{shown}");
    assert!(shown.contains("Tab to add a note"), "{shown}");
    assert!(!shown.contains("enter answer"), "{shown}");

    press(&mut app, "\tsoon");
    let shown = screen(&app);
    assert!(shown.contains("● 2. Wait"), "{shown}");
    assert!(!shown.contains("›"), "{shown}");
    let (_, note) = shown.split_once("─ Note (optional) ─").unwrap();
    assert!(note.contains("soon▏"), "{shown}");
    assert!(
        shown.contains("enter send  tab choices  ←/→ question"),
        "{shown}"
    );
}

#[test]
fn only_the_focused_answer_section_is_emphasized() {
    use ratatui::style::Modifier;
    let mut app = app_with(vec![rollback()]);
    for (keys, focused, inactive) in [
        ("\n", "Choose one", "Note (optional)"),
        ("\t", "Note (optional)", "Choose one"),
        ("\t", "Choose one", "Note (optional)"),
    ] {
        press(&mut app, keys);
        let bold = styled_rows(&app, 80, 24, Modifier::BOLD).join("\n");
        assert!(bold.contains(focused), "{bold}");
        assert!(!bold.contains(inactive), "{bold}");
    }
}

#[test]
fn multi_choice_marks_are_distinct_from_the_cursor_and_note() {
    let mut message = rollback();
    message.questions[0].multi = true;
    let mut app = app_with(vec![message]);
    press(&mut app, "\n k");
    let shown = screen(&app);
    assert!(shown.contains("› [ ] 1. Roll back"), "{shown}");
    assert!(shown.contains("[x] 2. Wait"), "{shown}");
    assert!(shown.contains("space pick"), "{shown}");
    press(&mut app, "jj");
    assert!(screen(&app).contains("enter edit"));
    press(&mut app, " later\ttomorrow");
    let shown = screen(&app);
    assert!(shown.contains("Other: later"), "{shown}");
    assert!(shown.contains("tomorrow▏"), "{shown}");
    assert!(!shown.contains("space pick"), "{shown}");
}

#[test]
fn compact_answers_keep_the_prompt_when_tabbing_to_the_note() {
    let mut app = app_with(vec![rollback()]);
    for keys in ["\n", "\tsoon", "\t"] {
        press(&mut app, keys);
        for height in [5, 6, 7, 8] {
            let shown = screen_sized(&app, 36, height);
            assert!(shown.contains("Roll back?"), "{shown}");
            if keys == "\tsoon" {
                assert!(shown.contains("soon▏"), "{shown}");
            } else {
                assert!(shown.contains("› ● 2. Wait"), "{shown}");
            }
        }
    }
}

#[test]
fn wrapping_keeps_joined_emoji_intact_and_the_full_prompt() {
    let mut message = rollback();
    let question = &mut message.questions[0];
    question.choices[0] = "012345678901👩‍💻".into();
    question.prompt = "0123456789012345👩‍💻?".into();
    let mut app = app_with(vec![message]);
    press(&mut app, "\nk");
    let shown = screen_sized(&app, 25, 18);
    assert!(shown.contains("› ● 1. 01234567890"), "{shown}");
    assert!(shown.contains("│       1👩‍💻"), "{shown}");

    press(&mut app, "\tabcdefghijklmnop👩‍💻");
    let shown = screen_sized(&app, 22, 18);
    assert!(shown.contains("│abcdefghijklmnop👩‍💻"), "{shown}");
    assert!(shown.contains("│▏"), "{shown}");

    let shown = screen_sized(&app, 22, 8);
    assert!(shown.contains("0123456789012345👩‍💻"), "{shown}");
    assert!(
        shown
            .lines()
            .any(|line| line.trim_matches(['│', ' ']) == "?"),
        "{shown}"
    );
    assert!(!shown.contains('…'), "{shown}");
}

#[test]
fn long_prompts_wrap_fully_and_scroll_with_page_keys() {
    let prompt: String = (1..=10)
        .map(|n| format!("[{n:02}]{}", "x".repeat(22)))
        .collect();
    let mut message = rollback();
    message.questions[0].prompt = prompt;
    let mut app = app_with(vec![message]);
    press(&mut app, "\n");
    let shown = screen_sized(&app, 36, 8);
    assert!(shown.contains("[01]"), "{shown}");
    assert!(shown.contains("↕"), "{shown}");
    assert!(!shown.contains("[06]"), "{shown}");
    assert!(!shown.contains('…'), "{shown}");

    app.handle_key(key(KeyCode::PageDown));
    let shown = screen_sized(&app, 36, 8);
    assert!(shown.contains("[06]"), "{shown}");
    assert!(shown.contains("[10]"), "{shown}");
    assert!(!shown.contains("[01]"), "{shown}");
    assert!(!shown.contains('…'), "{shown}");

    app.handle_key(key(KeyCode::PageUp));
    let shown = screen_sized(&app, 36, 8);
    assert!(shown.contains("[01]"), "{shown}");

    press(&mut app, "\t");
    let shown = screen_sized(&app, 36, 8);
    assert!(shown.contains("[01]"), "{shown}");
    assert!(shown.contains('▏'), "{shown}");

    app.handle_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::CONTROL));
    let shown = screen_sized(&app, 36, 8);
    assert!(shown.contains("[06]"), "{shown}");
    assert!(shown.contains('▏'), "{shown}");
    app.handle_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::CONTROL));
    let shown = screen_sized(&app, 36, 8);
    assert!(shown.contains("[10]"), "{shown}");
    assert!(shown.contains('▏'), "{shown}");
}

#[test]
fn long_prompts_on_free_text_questions_scroll_with_ctrl_page_keys() {
    let prompt: String = (1..=10)
        .map(|n| format!("[{n:02}]{}", "x".repeat(22)))
        .collect();
    let message = message(
        "m1",
        "2026-01-02T03:04:00Z",
        json!({
            "version": 4,
            "questions": [{ "id": "q1", "prompt": prompt }]
        }),
    );
    let mut app = app_with(vec![message]);
    press(&mut app, "\n");
    let shown = screen_sized(&app, 36, 8);
    assert!(shown.contains("[01]"), "{shown}");
    assert!(shown.contains("↕"), "{shown}");
    assert!(!shown.contains("[06]"), "{shown}");
    assert!(!shown.contains('…'), "{shown}");
    assert!(shown.contains('▏'), "{shown}");

    app.handle_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::CONTROL));
    let shown = screen_sized(&app, 36, 8);
    assert!(shown.contains("[10]"), "{shown}");
    assert!(shown.contains('▏'), "{shown}");

    press(&mut app, &"answer ".repeat(20));
    let shown = screen_sized(&app, 36, 8);
    assert!(shown.contains('▏'), "{shown}");
    app.handle_key(key(KeyCode::PageUp));
    let above = screen_sized(&app, 36, 8);
    assert!(!above.contains('▏'), "{above}");
    assert_ne!(above, shown);
    app.handle_key(key(KeyCode::PageDown));
    assert!(screen_sized(&app, 36, 8).contains('▏'));
}

#[test]
fn long_other_text_scrolls_while_editing_a_choice_question() {
    let mut app = app_with(vec![rollback()]);
    press(&mut app, "\njj ");
    let other: String = (1..=24)
        .map(|n| format!("other{n:02} "))
        .collect::<String>();
    press(&mut app, &other);
    let shown = screen_sized(&app, 36, 10);
    assert!(shown.contains("other24"), "{shown}");
    assert!(shown.contains('▏'), "{shown}");

    app.handle_key(key(KeyCode::PageUp));
    let above = screen_sized(&app, 36, 10);
    assert!(!above.contains('▏'), "{above}");
    assert_ne!(above, shown);

    press(&mut app, "x");
    let shown = screen_sized(&app, 36, 10);
    assert!(shown.contains("other24"), "{shown}");
    assert!(shown.contains("x▏"), "{shown}");
    assert!(shown.contains('▏'), "{shown}");
}

#[test]
fn answers_render_in_tiny_terminals() {
    let mut choices = app_with(vec![rollback()]);
    press(&mut choices, "\n");
    let message = message(
        "m1",
        "2026-01-02T03:04:00Z",
        json!({ "questions": [{ "id": "q1", "prompt": "Why?" }] }),
    );
    let mut free = app_with(vec![message]);
    press(&mut free, "\n");
    for height in [3, 4, 5] {
        for width in [12, 20, 36] {
            let _ = screen_sized(&choices, width, height);
            let _ = screen_sized(&free, width, height);
        }
        press(&mut choices, "\t");
        let _ = screen_sized(&choices, 20, height);
        press(&mut choices, "\t");
    }
}

#[test]
fn tiny_forms_show_the_prompt_in_the_title() {
    let message = message(
        "m1",
        "2026-01-02T03:04:00Z",
        json!({
            "version": 4,
            "questions": [{ "id": "q1", "prompt": "Why?" }]
        }),
    );
    let mut app = app_with(vec![message]);
    press(&mut app, "\n");
    let shown = screen_sized(&app, 36, 3);
    assert!(shown.contains("Why?"), "{shown}");
    assert!(shown.contains('▏'), "{shown}");
}

#[test]
fn paging_the_title_prompt_keeps_boundary_characters() {
    let message = message(
        "m1",
        "2026-01-02T03:04:00Z",
        json!({
            "version": 4,
            "questions": [{ "id": "q1", "prompt": format!("{}ZEND", "x".repeat(25)) }]
        }),
    );
    let mut app = app_with(vec![message]);
    press(&mut app, "\n");
    let shown = screen_sized(&app, 36, 3);
    assert!(shown.contains("↕"), "{shown}");
    assert!(!shown.contains("ZEND"), "{shown}");

    app.handle_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::CONTROL));
    let shown = screen_sized(&app, 36, 3);
    assert!(shown.contains("ZEND"), "{shown}");
}

#[test]
fn a_hidden_note_is_marked_in_the_title() {
    let prompt: String = (1..=5)
        .map(|n| format!("[{n:02}]{}", "x".repeat(22)))
        .collect();
    let mut message = rollback();
    message.questions[0].prompt = prompt;
    let mut app = app_with(vec![message]);
    press(&mut app, "\n\tsoon\t");
    let shown = screen_sized(&app, 36, 8);
    assert!(shown.contains("· note"), "{shown}");
    assert!(shown.contains("[01]"), "{shown}");
    assert!(shown.contains("› ● 2. Wait"), "{shown}");
}

#[test]
fn narrow_titles_keep_note_and_scroll_markers() {
    let mut message = rollback();
    message.questions[0].prompt = "long ".repeat(30);
    let mut app = app_with(vec![message]);
    press(&mut app, "\n\tsoon\t");
    for width in [20, 12] {
        let shown = screen_sized(&app, width, 4);
        assert!(shown.contains("· note"), "{width}: {shown}");
        assert!(shown.contains('↕'), "{width}: {shown}");
    }
}

#[test]
fn a_whitespace_only_note_is_not_marked() {
    let prompt: String = (1..=5)
        .map(|n| format!("[{n:02}]{}", "x".repeat(22)))
        .collect();
    let mut message = rollback();
    message.questions[0].prompt = prompt;
    let mut app = app_with(vec![message]);
    press(&mut app, "\n\t   \t");
    let shown = screen_sized(&app, 36, 8);
    assert!(!shown.contains("· note"), "{shown}");
}

#[test]
fn paging_a_single_row_editor_reaches_every_line() {
    let prompt: String = (1..=5)
        .map(|n| format!("p{n:02}]{}", "x".repeat(22)))
        .collect();
    let message = message(
        "m1",
        "2026-01-02T03:04:00Z",
        json!({
            "version": 4,
            "questions": [{ "id": "q1", "prompt": prompt }]
        }),
    );
    let mut app = app_with(vec![message]);
    press(&mut app, "\n");
    let typed: String = (1..=10)
        .map(|n| format!("[{n:02}]{}", "x".repeat(22)))
        .collect();
    press(&mut app, &typed);
    let shown = screen_sized(&app, 36, 8);
    assert!(shown.contains("↕"), "{shown}");
    assert!(shown.contains('▏'), "{shown}");

    for n in (1..=10).rev() {
        app.handle_key(key(KeyCode::PageUp));
        let shown = screen_sized(&app, 36, 8);
        assert!(shown.contains(&format!("[{n:02}]")), "{n}: {shown}");
        assert!(!shown.contains('▏'), "{n}: {shown}");
    }
    for n in 2..=10 {
        app.handle_key(key(KeyCode::PageDown));
        let shown = screen_sized(&app, 36, 8);
        assert!(shown.contains(&format!("[{n:02}]")), "{n}: {shown}");
    }
    app.handle_key(key(KeyCode::PageDown));
    assert!(screen_sized(&app, 36, 8).contains('▏'));
}

#[test]
fn long_prompts_keep_wrapped_current_choices_visible() {
    let prompt: String = (1..=9)
        .map(|n| format!("[{n:02}]{}", "x".repeat(22)))
        .collect();
    let message = message(
        "m1",
        "2026-01-02T03:04:00Z",
        json!({
            "version": 4,
            "questions": [{
                "id": "q1",
                "prompt": prompt,
                "choices": ["0123456789012345678901-one", "0123456789012345678901-two"]
            }]
        }),
    );
    let mut app = app_with(vec![message]);
    press(&mut app, "\n");
    let shown = screen_sized(&app, 36, 12);
    assert!(shown.contains("↕"), "{shown}");
    assert!(shown.contains("-one"), "{shown}");
    assert!(!shown.contains("-two"), "{shown}");

    press(&mut app, "j");
    let shown = screen_sized(&app, 36, 12);
    assert!(shown.contains("-two"), "{shown}");
    assert!(!shown.contains("-one"), "{shown}");
}

#[test]
fn short_other_does_not_scroll_away_when_paging() {
    let message = message(
        "m1",
        "2026-01-02T03:04:00Z",
        json!({
            "version": 4,
            "questions": [{
                "id": "q1",
                "prompt": "Pick?",
                "choices": ["1", "2", "3", "4", "5", "6", "7", "8"]
            }]
        }),
    );
    let mut app = app_with(vec![message]);
    press(&mut app, "\n");
    press(&mut app, &format!("{} ", "j".repeat(8)));
    let shown = screen_sized(&app, 36, 8);
    assert!(shown.contains("Other: ▏"), "{shown}");
    assert!(!shown.contains('↕'), "{shown}");

    app.handle_key(key(KeyCode::PageUp));
    let after = screen_sized(&app, 36, 8);
    assert_eq!(shown, after);
}

#[test]
fn enter_from_a_scrolled_note_shows_other() {
    let mut app = app_with(vec![rollback()]);
    press(&mut app, "\njj \t");
    press(&mut app, &"a note line ".repeat(12));
    app.handle_key(key(KeyCode::PageUp));
    assert!(form(&app).editor_scroll.get() > 0);
    let shown = screen_sized(&app, 36, 10);
    assert!(shown.contains("↕"), "{shown}");
    assert!(!shown.contains('▏'), "{shown}");

    press(&mut app, "\n");
    assert_eq!(form(&app).editor_scroll.get(), 0);
    let shown = screen_sized(&app, 36, 10);
    assert!(shown.contains("Other: ▏"), "{shown}");
}

#[test]
fn a_saved_note_does_not_hide_the_prompt_at_four_rows() {
    let mut app = app_with(vec![rollback()]);
    press(&mut app, "\n\tsoon");
    let shown = screen_sized(&app, 36, 4);
    assert!(shown.contains("Roll back?"), "{shown}");
    assert!(shown.contains("soon▏"), "{shown}");

    press(&mut app, "\t");
    let shown = screen_sized(&app, 36, 4);
    assert!(shown.contains("Roll back?"), "{shown}");
    assert!(shown.contains("› ● 2. Wait"), "{shown}");
}

#[test]
fn choices_show_the_prompt_paging_hint() {
    let mut message = rollback();
    message.questions[0].prompt = "long ".repeat(300);
    let mut app = app_with(vec![message]);
    press(&mut app, "\n");
    let shown = screen_sized(&app, 100, 12);
    assert!(shown.contains("↕"), "{shown}");
    assert!(shown.contains("pgup/pgdn scroll"), "{shown}");
}

#[test]
fn long_notes_wrap_and_scroll_with_page_keys() {
    let mut message = rollback();
    message.questions[0].prompt = "Roll back?".into();
    let mut app = app_with(vec![message]);
    press(&mut app, "\n\t");
    let words = "one two three four five six seven eight nine ten ".repeat(4);
    press(&mut app, &words);
    let shown = screen_sized(&app, 36, 10);
    assert!(shown.contains("ten"), "{shown}");
    assert_eq!(shown.matches("▏").count(), 1, "{shown}");

    app.handle_key(key(KeyCode::PageUp));
    let above = screen_sized(&app, 36, 10);
    assert!(!above.contains('▏'), "{above}");
    assert_ne!(above, shown);

    app.handle_key(key(KeyCode::PageDown));
    let shown = screen_sized(&app, 36, 10);
    assert!(shown.contains('▏'), "{shown}");

    app.handle_key(key(KeyCode::PageUp));
    press(&mut app, "!");
    let shown = screen_sized(&app, 36, 10);
    assert!(shown.contains('!'), "{shown}");
    assert!(shown.contains('▏'), "{shown}");
}

#[test]
fn narrow_answers_keep_the_choice_and_the_end_of_the_editor_in_view() {
    let mut message = rollback();
    message.questions[0]
        .choices
        .extend((1..=20).map(|n| format!("Choice {n}")));
    let mut app = app_with(vec![message]);
    press(&mut app, "\n9");
    assert_eq!(form(&app).entry().cursor, 8);
    press(&mut app, &"j".repeat(13));
    press(&mut app, "\t");
    let long = "字".repeat(300);
    press(&mut app, &long);
    for height in [8, 12, 24] {
        let shown = screen_sized(&app, 36, height);
        assert!(shown.contains("● 22. Choice 20"), "{shown}");
        assert!(shown.contains("Note (optional)"), "{shown}");
        assert!(shown.contains('▏'), "{shown}");
    }
    press(&mut app, "\tj ");
    press(&mut app, &long);
    assert!(screen_sized(&app, 36, 10).contains('▏'));

    app.handle_key(key(KeyCode::Right));
    press(&mut app, &long);
    let shown = screen_sized(&app, 36, 10);
    assert!(shown.contains("Your answer"), "{shown}");
    assert!(!shown.contains("Note (optional)"), "{shown}");
    assert!(shown.contains('▏'), "{shown}");
}

#[test]
fn the_inbox_footer_shows_whole_shortcuts_and_the_next_toggle_action() {
    let mut app = app_with(vec![rollback()]);
    let shown = screen_sized(&app, 23, 15);
    assert_eq!(shown.lines().last().unwrap(), "enter answer  ? help");
    press(&mut app, "\t\tp");
    let shown = screen_sized(&app, 120, 24);
    assert!(shown.contains("p body  tab switch"), "{shown}");
}

#[test]
fn footer_only_offers_actions_for_the_selection() {
    let mut app = app_with(vec![message(
        "done",
        "2026-01-02T03:00:00Z",
        json!({"status":"done","body":"Finished."}),
    )]);
    let empty = screen(&app);
    let keys = empty.lines().last().unwrap();
    assert!(
        keys.contains("tab switch") && keys.contains("c chat"),
        "{empty}"
    );
    assert!(!keys.contains("f forward"), "{empty}");

    press(&mut app, "\t\t");
    let done = screen(&app);
    let keys = done.lines().last().unwrap();
    assert!(
        keys.contains("r review") && keys.contains("f forward"),
        "{done}"
    );
    for action in ["enter answer", "p payload", "d done", "x dismiss"] {
        assert!(!keys.contains(action), "{done}");
    }
}

#[test]
fn scroll_shortcuts_are_paired_and_never_open_forward() {
    let mut app = app_with(vec![message(
        "m",
        "2026-01-02T03:04:00Z",
        json!({"body":"line\n".repeat(40)}),
    )]);
    let first = screen_sized(&app, 90, 12);
    let shift_space = KeyEvent::new(KeyCode::Char(' '), KeyModifiers::SHIFT);
    for (down, up) in [
        (key(KeyCode::Char(' ')), shift_space),
        (ctrl('f'), ctrl('b')),
        (key(KeyCode::PageDown), key(KeyCode::PageUp)),
        (key(KeyCode::Char(' ')), key(KeyCode::Char('b'))),
    ] {
        assert!(app.handle_key(down).is_none());
        let next = screen_sized(&app, 90, 12);
        assert!(!next.contains("││title m"), "{next}");
        assert!(app.handle_key(up).is_none());
        assert_eq!(screen_sized(&app, 90, 12), first);
    }
}

#[test]
fn modified_letters_do_not_run_plain_inbox_actions() {
    let mut app = app_with(vec![rollback()]);
    for key in [
        ctrl('d'),
        ctrl('x'),
        ctrl('r'),
        KeyEvent::new(KeyCode::Char('f'), KeyModifiers::ALT),
    ] {
        assert!(app.handle_key(key).is_none());
        assert_eq!(app.mode, Mode::Normal);
    }
    assert!(matches!(press(&mut app, "f"), Some(Effect::LoadAgents)));
    press(&mut app, "b f");
    assert!(screen(&app).contains("to: b f▏"));
}

#[test]
fn scrolling_a_short_pane_never_skips_rows_or_loses_the_end() {
    let body = (1..=13)
        .map(|n| format!("row-{n:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut app = app_with(vec![message(
        "m1",
        "2026-01-02T03:00:00Z",
        json!({"body":body}),
    )]);
    let small = |app: &App| screen_sized(app, 96, 8);
    let mut seen = small(&app);
    assert!(seen.contains("space/shift+space"), "{seen}");
    for _ in 0..5 {
        press(&mut app, " ");
        seen.push_str(&small(&app));
    }
    for n in 1..=13 {
        assert!(seen.contains(&format!("row-{n:02}")), "{seen}");
    }
    let last = small(&app);
    assert!(last.contains("row-13"), "{last}");
    press(&mut app, "b");
    assert!(!small(&app).contains("row-13"));
    let tall = screen(&app);
    assert!(
        tall.contains("title m1") && tall.contains("row-13"),
        "{tall}"
    );
    assert!(!tall.contains("space/shift+space"), "{tall}");
}

#[test]
fn an_arrow_at_either_end_keeps_the_note_focused() {
    let mut app = app_with(vec![rollback()]);
    press(&mut app, "\n\t");
    app.handle_key(key(KeyCode::Left));
    assert_eq!(form(&app).focus, Focus::Note);
    press(&mut app, "j k");
    assert_eq!(form(&app).entry().note, "j k");
}

#[test]
fn a_done_message_does_not_open_the_answer_form() {
    let mut done = rollback();
    done.status = Status::Done;
    done.answers = vec![Answer {
        question: "q1".into(),
        selected: vec!["Wait".into()],
        other: None,
        note: None,
    }];
    let mut app = app_with(vec![done]);
    press(&mut app, "\t\t\n");
    assert_eq!(app.mode, Mode::Normal);
    assert_eq!(
        app.notice.as_ref().unwrap().text,
        "Cannot answer: the message is already done"
    );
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
    let done = job(confirm_close(&mut app, "d"));
    assert_eq!(
        done.request,
        Request::Answer(AnswerRequest {
            if_version: Some(4),
            answers: Vec::new(),
            done: true,
            dismiss: false,
        })
    );
    let dismissed = job(confirm_close(&mut app, "x"));
    assert_eq!(dismissed.request, Request::Dismiss { if_version: 4 });
}

#[test]
fn accidental_close_can_be_cancelled_and_the_thread_answered() {
    for action in ["d", "x", "r"] {
        let mut app = app_with(vec![rollback()]);
        assert!(press(&mut app, action).is_none());
        assert!(screen(&app).contains("2 of 2 unanswered"));
        assert!(press(&mut app, action).is_none());
        assert!(press(&mut app, "\n").is_none());
        app.handle_paste("y\n");
        assert!(screen(&app).contains("y confirm"));
        press(&mut app, "\x1b");
        let request = answer_request(press(&mut app, "\n\n"));
        let saved = save(&mut app, rollback(), &request);
        let final_answer = answer_request(press(&mut app, "wait for logs\n"));
        assert!(final_answer.done);
        let done = save(&mut app, saved, &final_answer);
        assert_eq!(done.answers[1].other.as_deref(), Some("wait for logs"));
    }
}

#[test]
fn cancelling_a_blank_finish_preserves_the_answer_form() {
    let mut app = app_with(vec![rollback()]);
    let first = answer_request(press(&mut app, "\n\n"));
    save(&mut app, rollback(), &first);
    assert!(press(&mut app, "\n").is_none());
    assert!(screen(&app).contains("1 of 2 unanswered"));
    press(&mut app, "n");
    assert_eq!(form(&app).current, 1);
    let last = answer_request(press(&mut app, "reason\n"));
    assert!(last.done);
    assert_eq!(last.answers[0].other.as_deref(), Some("reason"));
}

#[test]
fn forward_note_keeps_the_picked_target_and_back_restores_the_filter() {
    let mut app = app_with(vec![rollback()]);
    assert!(matches!(press(&mut app, "f"), Some(Effect::LoadAgents)));
    assert!(press(&mut app, "web\n").is_none());
    assert!(screen(&app).contains("Forward to hc:web"));
    app.update(Update::Agents(Ok(agents())));
    app.handle_paste("Check\nCI");
    assert!(screen(&app).contains("Note (optional): Check CI"));
    assert_eq!(
        forward_ops(press(&mut app, "\n")),
        [forward_op("hc:web", Some("Check CI"))]
    );

    press(&mut app, "f");
    app.update(Update::Agents(Ok(agents())));
    press(&mut app, "web\nDraft\x1b");
    assert!(screen(&app).contains("to: web▏"));
    assert_eq!(
        forward_ops(press(&mut app, "\n\n")),
        [forward_op("hc:t2", Some("Draft"))]
    );
}

#[test]
fn a_forward_draft_cannot_send_a_changed_message() {
    let mut app = app_with(vec![rollback()]);
    assert!(press(&mut app, "fbot:triage\nDraft").is_none());
    let mut newer = rollback();
    newer.version += 1;
    app.update(Update::Event(Box::new(event(newer))));
    assert!(press(&mut app, "\n").is_none());
    assert!(screen(&app).contains("Message changed; nothing sent"));
}

#[test]
fn a_changed_question_cannot_be_closed_by_an_earlier_confirmation() {
    let mut app = app_with(vec![rollback()]);
    assert!(press(&mut app, "d").is_none());
    let mut newer = rollback();
    newer.version += 1;
    app.update(Update::Event(Box::new(event(newer))));
    assert!(press(&mut app, "y").is_none());
    assert!(screen(&app).contains("Message changed"));
    assert_eq!(app.selected().unwrap().status, Status::Pending);
}

#[test]
fn a_notice_without_questions_closes_immediately() {
    let mut app = app_with(vec![message("m", "2026-01-02T03:04:00Z", json!({}))]);
    assert!(answer_request(press(&mut app, "d")).done);
    assert_eq!(
        job(press(&mut app, "x")).request,
        Request::Dismiss { if_version: 1 }
    );
}

#[test]
fn d_on_a_done_message_does_nothing() {
    let mut app = app_with(vec![message(
        "m",
        "2026-01-02T03:04:00Z",
        json!({ "status": "done" }),
    )]);
    press(&mut app, "\t\t");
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

fn forward_op(to: &str, note: Option<&str>) -> Op {
    Op::Forward {
        to: vec![to.parse().unwrap()],
        note: note.map(str::to_owned),
    }
}

#[test]
fn f_forwards_to_the_agent_picked_or_the_address_typed() {
    let mut app = app_with(vec![rollback()]);
    assert!(matches!(press(&mut app, "f"), Some(Effect::LoadAgents)));
    app.update(Update::Agents(Ok(agents())));
    press(&mut app, "web");
    let ops = forward_ops(press(&mut app, "\n\n"));
    assert_eq!(ops, [forward_op("hc:t2", None)]);

    press(&mut app, "f");
    app.update(Update::Agents(Ok(agents())));
    app.handle_key(ctrl('j'));
    assert_eq!(
        forward_ops(press(&mut app, "\n\n")),
        [forward_op("hc:t2", None)]
    );

    press(&mut app, "f");
    app.update(Update::Agents(Err("no hc".into())));
    assert_eq!(
        forward_ops(press(&mut app, "bot:triage\n\n")),
        [forward_op("bot:triage", None)]
    );
}

/// The text of each row drawn reversed, on a `width` x `height` screen.
fn highlighted(app: &App, width: u16, height: u16) -> Vec<String> {
    styled_rows(app, width, height, ratatui::style::Modifier::REVERSED)
}

fn styled_rows(
    app: &App,
    width: u16,
    height: u16,
    modifier: ratatui::style::Modifier,
) -> Vec<String> {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal
        .draw(|frame| crate::ui::render(frame, app))
        .unwrap();
    let buffer = terminal.backend().buffer();
    (0..height)
        .filter_map(|y| {
            let row: String = (0..width)
                .filter(|x| buffer[(*x, y)].modifier.contains(modifier))
                .map(|x| buffer[(x, y)].symbol())
                .collect();
            (!row.trim().is_empty()).then(|| row.trim().to_string())
        })
        .collect()
}

#[test]
fn the_forward_target_enter_picks_is_the_one_highlighted() {
    let many: Vec<Agent> = (1..=12)
        .map(|n| {
            serde_json::from_value(json!({ "address": format!("t{n:02}"), "where": "app" }))
                .unwrap()
        })
        .collect();
    for height in [12, 30] {
        let mut app = app_with(vec![rollback()]);
        press(&mut app, "f");
        app.update(Update::Agents(Ok(many.clone())));
        for _ in 0..10 {
            app.handle_key(ctrl('j'));
        }
        let rows = highlighted(&app, 100, height);
        let picked = forward_ops(press(&mut app, "\n\n"));
        assert_eq!(picked, [forward_op("hc:t11", None)]);
        assert!(
            rows.iter().any(|row| row.starts_with("\u{f120} t11")),
            "t11 is on screen and highlighted at height {height}: {rows:?}"
        );
    }
}

#[test]
fn a_window_always_holds_the_cursor() {
    use crate::ui::window;
    assert_eq!(window(12, 0, 8), 0..8);
    assert_eq!(window(12, 7, 8), 0..8);
    assert_eq!(window(12, 8, 8), 1..9);
    assert_eq!(window(12, 11, 8), 4..12);
    assert_eq!(window(3, 2, 8), 0..3);
    assert_eq!(window(5, 4, 0), 4..5);
}

#[test]
fn forwarding_to_an_unlisted_address_shows_the_actual_destination() {
    let mut app = app_with(vec![rollback()]);
    press(&mut app, "f");
    app.update(Update::Agents(Ok(agents())));
    press(&mut app, "bot:nightly");
    let shown = screen(&app);
    assert!(shown.contains("Direct to bot:nightly"), "{shown}");
    assert_eq!(
        forward_ops(press(&mut app, "\n\n")),
        [forward_op("bot:nightly", None)]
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

/// Presses `r` and returns the reviewed message's version.
fn start_review(app: &mut App) -> u64 {
    match confirm_close(app, "r") {
        Some(Effect::Review(message)) => message.version,
        other => panic!("r reviews, got {other:?}"),
    }
}

fn decided(id: &str, version: u64, verdict: Verdict, feedback: Option<&str>) -> Update {
    Update::Review(ReviewEvent::Decided {
        id: id.into(),
        version,
        decision: Decision {
            decision: verdict,
            feedback: feedback.map(str::to_string),
        },
    })
}

#[test]
fn r_starts_a_file_or_diff_review() {
    for review in [
        json!({ "review": { "kind": "file", "path": "/plan.md" } }),
        json!({ "review": { "kind": "diff", "repo": "/work/app", "base": "main" } }),
    ] {
        let mut app = app_with(vec![message("m", "2026-01-02T03:04:00Z", review)]);
        let Some(Effect::Review(launched)) = press(&mut app, "r") else {
            panic!("r reviews");
        };
        assert_eq!(launched.id, "m");
    }
}

#[test]
fn r_refuses_a_diff_request_without_a_repo_or_terminal() {
    let mut app = app_with(vec![message(
        "m",
        "2026-01-02T03:04:00Z",
        json!({ "review": { "kind": "diff", "base": "main" } }),
    )]);
    assert!(press(&mut app, "r").is_none());
    let notice = app.notice.clone().unwrap();
    assert!(notice.error);
    assert!(notice.text.contains("needs a repo"), "{}", notice.text);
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
    assert!(matches!(press(&mut app, "r"), Some(Effect::Review(_))));
}

#[test]
fn a_file_review_decision_becomes_the_answer() {
    let outcome = |verdict, feedback: Option<&str>| {
        let mut app = app_with(vec![rollback()]);
        let version = start_review(&mut app);
        app.update(decided("m1", version, verdict, feedback))
            .map(|effect| job(Some(effect)).request)
    };
    assert!(matches!(
        outcome(Verdict::Approved, None),
        Some(Request::Answer(AnswerRequest { done: true, .. }))
    ));
    let Some(Request::Reply {
        reply,
        if_version,
        finish,
    }) = outcome(Verdict::Approved, Some("nit"))
    else {
        panic!("an approval with notes replies");
    };
    assert!(finish);
    assert_eq!(if_version, 4, "against the version reviewed");
    assert_eq!(reply.text.as_deref(), Some("nit"));
    let Some(Request::Reply { finish, .. }) = outcome(Verdict::Annotated, Some("fix")) else {
        panic!("requested changes reply");
    };
    assert!(!finish, "the message stays pending");
    assert_eq!(outcome(Verdict::Dismissed, None), None);
}

#[test]
fn a_synced_diff_review_updates_the_message_and_status() {
    let mut app = app_with(vec![rollback()]);
    let _version = start_review(&mut app);
    let mut updated = rollback();
    updated.version = 6;
    updated.status = Status::Done;
    updated.resolution = Some(hc_inbox_proto::Resolution::Answered);
    assert!(
        app.update(Update::Review(ReviewEvent::Synced {
            label: "Approved with notes; marked done".into(),
            message: Box::new(updated),
        }))
        .is_none()
    );
    assert!(app.visible().is_empty(), "done message leaves pending list");
    assert_eq!(
        app.notice.as_ref().unwrap().text,
        "Approved with notes; marked done"
    );
}

#[test]
fn a_review_of_an_older_version_records_nothing() {
    let newer = || {
        let mut rewritten = rollback();
        rewritten.version = 5;
        rewritten.body = "A different plan.".into();
        rewritten
    };
    for verdict in [Verdict::Approved, Verdict::Annotated] {
        let mut app = app_with(vec![rollback()]);
        let version = start_review(&mut app);
        app.update(Update::Event(Box::new(event(newer()))));
        assert!(
            app.update(decided("m1", version, verdict, Some("notes")))
                .is_none(),
            "{verdict:?} of v4 after v5 arrived"
        );
        let notice = app.notice.clone().unwrap();
        assert!(notice.error && notice.text.contains("changed after the review"));
    }

    let mut app = app_with(vec![rollback()]);
    start_review(&mut app);
    assert!(
        app.update(Update::Review(ReviewEvent::Failed {
            id: "m1".into(),
            error: "conflict".into(),
            conflict: Some(Box::new(newer())),
            saved: None,
        }))
        .is_none()
    );
    assert_eq!(app.selected().unwrap().version, 5);
    assert!(
        app.notice
            .as_ref()
            .unwrap()
            .text
            .contains("changed after the review")
    );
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
        ticket: None,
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
    assert!(
        shown.contains("Pending (2)")
            && shown.contains("Tracking (0)")
            && shown.contains("All (2)"),
        "{shown}"
    );
    assert!(shown.contains("?2 title m1"), "{shown}");
    assert!(shown.contains("▶ q1: Roll back?"), "{shown}");
    assert!(shown.contains("2. Wait  (recommended)"), "{shown}");
    press(&mut app, "j");
    let shown = screen(&app);
    assert!(shown.contains("line two"), "{shown}");
}

#[test]
fn message_endpoints_resolve_live_terminals_on_the_right_machine() {
    let mut app = app_with(vec![message(
        "m",
        "2026-01-02T03:04:00Z",
        json!({
            "sender": {"kind":"hc","address":"remote/t7","name":"publisher"},
            "subscribers": [
                {"kind":"hc","address":"t7"},
                {"kind":"hc","address":"review"},
                {"kind":"hc","address":"t404","name":"gone"},
                {"kind":"bot","address":"review"}
            ]
        }),
    )]);
    let screen = |app: &App| {
        screen_sized(app, 120, 20)
            .lines()
            .filter_map(|row| row.split_once("││"))
            .map(|(_, detail)| detail.trim_end_matches('│').trim_end())
            .collect::<Vec<_>>()
            .join("\n")
    };
    let raw = screen(&app);
    assert!(
        raw.contains("from \u{f120} hc:remote/t7 (publisher) via cli\nto   \u{f120} hc:t7"),
        "{raw}"
    );
    assert!(
        raw.contains("     \u{f120} hc:t404 (gone)\n     \u{f085} bot:review"),
        "{raw}"
    );

    app.update(Update::Terminals(
        serde_json::from_value(json!([
            {"address":"t7","where":"desk"},
            {"address":"remote/t7","name":"fix","agent":"codex","status":"idle","where":"app"},
            {"address":"remote/t8","name":"review","where":"elsewhere"},
            {"address":"t8","name":"review","where":"repo\u{1b}"}
        ]))
        .unwrap(),
    ));
    assert_eq!(
        app.take_title_requests(),
        ["t7"],
        "only the unnamed endpoint needs a title"
    );
    app.update(Update::TerminalTitles(vec![
        ("t7".into(), Some("Inbox title".into())),
        ("remote/t7".into(), Some("old title".into())),
    ]));
    assert!(
        app.take_title_requests().is_empty(),
        "a fetched title is cached"
    );
    let shown = screen(&app);
    assert!(
        shown.contains("from \u{f06a9} hc:remote/t7 (publisher) via cli\n       fix · codex · app"),
        "{shown}"
    );
    assert!(
        shown.contains(concat!(
            "to   \u{f120} hc:t7\n       Inbox title · desk\n",
            "     \u{f120} hc:review\n       repo\\u{1b}\n",
            "     \u{f120} hc:t404 (gone)\n     \u{f085} bot:review"
        )),
        "{shown}"
    );

    app.update(Update::Terminals(vec![]));
    assert_eq!(screen(&app), raw);
}

#[test]
fn wrapped_terminal_metadata_stays_under_its_address() {
    let mut app = app_with(vec![message(
        "m",
        "2026-01-02T03:04:00Z",
        json!({"sender":{"kind":"hc","address":"t7"}}),
    )]);
    app.update(Update::Terminals(
        serde_json::from_value(json!([{
            "address":"t7","name":"Build release notes for the deployment","where":"東京"
        }]))
        .unwrap(),
    ));
    let shown = screen_sized(&app, 60, 16);
    assert!(
        shown.contains("││       Build release notes for the "),
        "{shown}"
    );
    assert!(shown.contains("││       deployment · 東"), "{shown}");
    assert!(shown.contains('京'), "{shown}");
}

#[test]
fn participant_icons_distinguish_webhooks_users_and_shells() {
    let mut app = app_with(vec![message(
        "m",
        "2026-01-02T03:04:00Z",
        json!({
            "source": "feed:builds",
            "subscribers": [
                {"kind":"user"},
                {"kind":"http","address":"https://example.org/hook"},
                {"kind":"hc","address":"t1","name":"zsh"}
            ]
        }),
    )]);
    app.update(Update::Terminals(
        serde_json::from_value(json!([{"address":"t1","name":"zsh","agent":"zsh"}])).unwrap(),
    ));
    let shown = screen(&app);
    assert!(shown.contains("from \u{f062f} feed:builds"), "{shown}");
    assert!(shown.contains("to   \u{f007} user"), "{shown}");
    assert!(
        shown.contains("\u{f062f} http:https://example.org/hook"),
        "{shown}"
    );
    assert!(shown.contains("\u{f120} hc:t1 (zsh)"), "{shown}");
    assert_eq!(shown.matches("zsh").count(), 1, "{shown}");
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
fn p_shows_the_raw_payload_in_place_of_the_body_until_the_selection_moves() {
    let with_payload: Message = serde_json::from_str(
        r#"{"id":"m1","version":1,"status":"pending","source":"feed:x","title":"title m1",
            "body":"the body","url":"https://ci.example/runs/1",
            "payload":{"n":18446744073709551617,"s":"x"},
            "created":"2026-01-02T03:00:00Z","updated":"2026-01-02T03:04:00Z"}"#,
    )
    .unwrap();
    let mut app = app_with(vec![
        with_payload,
        message("m2", "2026-01-02T03:00:00Z", json!({ "body": "other" })),
    ]);
    let shown = screen(&app);
    assert!(shown.contains("││the body"), "{shown}");
    assert!(shown.contains("https://ci.example/runs/1"), "{shown}");
    assert!(!shown.contains("\"s\": \"x\""), "{shown}");

    press(&mut app, "p");
    let shown = screen(&app);
    assert!(!shown.contains("││the body"), "{shown}");
    assert!(shown.contains("─ Payload ─"), "{shown}");
    assert!(shown.contains("p body"), "{shown}");
    assert!(shown.contains("  \"n\": 18446744073709551617,"), "{shown}");
    assert!(shown.contains("  \"s\": \"x\""), "{shown}");

    let mut changed = app.selected().unwrap().clone();
    changed.version += 1;
    app.update(Update::Event(Box::new(event(changed))));
    assert!(
        screen(&app).contains("─ Payload ─"),
        "a change to the selected message keeps the view"
    );

    press(&mut app, "jk");
    assert!(
        screen(&app).contains("││the body"),
        "moving away and back shows the body again"
    );

    press(&mut app, "pj");
    assert!(screen(&app).contains("other"));
    press(&mut app, "p");
    assert!(screen(&app).contains("no payload (p shows the body)"));
    press(&mut app, "k");
    assert!(screen(&app).contains("││the body"));

    press(&mut app, "p");
    let mut done = app.selected().unwrap().clone();
    done.version += 2;
    done.status = Status::Done;
    app.update(Update::Event(Box::new(event(done))));
    assert!(
        screen(&app).contains("││other"),
        "the next message shows its body"
    );
    press(&mut app, "\t\tk");
    assert_eq!(app.selected().unwrap().id, "m1");
    assert!(
        screen(&app).contains("││the body"),
        "nor does the first when it shows again"
    );
}

#[test]
fn a_json_body_and_a_string_payload_holding_json_show_indented() {
    let mut app = app_with(vec![message(
        "m1",
        "2026-01-02T03:04:00Z",
        json!({
            "body": "{\"ok\":false}",
            "payload": "{\"n\":1,\"s\":\"x\"}",
        }),
    )]);
    let shown = screen(&app);
    assert!(shown.contains("││  \"ok\": false"), "{shown}");

    press(&mut app, "p");
    let shown = screen(&app);
    assert!(shown.contains("  \"n\": 1,"), "{shown}");
    assert!(!shown.contains("\\\""), "{shown}");
}

/// The first row of the body in a detail pane ten columns wide.
fn first_body_row(extra: serde_json::Value, keys: &str) -> String {
    let mut app = app_with(vec![message("m1", "2026-01-02T03:04:00Z", extra)]);
    press(&mut app, keys);
    let shown = screen_sized(&app, 20, 40);
    let row = shown
        .lines()
        .map(|row| row.chars().skip(8).collect::<String>())
        .find(|row| row.starts_with("│[") || row.starts_with("│\"["))
        .unwrap_or_else(|| panic!("{shown}"));
    row.trim_matches('│').trim_end().to_string()
}

#[test]
fn json_that_would_wrap_past_the_scroll_range_shows_as_written() {
    let strings = |count: usize| {
        let item = format!("\"{}\"", "x".repeat(57));
        format!("[{}]", vec![item; count].join(","))
    };
    assert_eq!(first_body_row(json!({ "body": strings(100) }), ""), "[");

    // 9,502 indented lines of 62 characters wrap to 66,502 rows at ten columns, past the
    // u16 scroll offset, where the array as written wraps to 57,001.
    let long = strings(9_500);
    assert_eq!(first_body_row(json!({ "body": long }), ""), "[\"xxxxxxxx");
    assert_eq!(
        first_body_row(json!({ "payload": long }), "p"),
        "\"[\\\"xxxxxx"
    );

    let zeros = format!("[{}]", vec!["0"; 70_000].join(", "));
    assert_eq!(first_body_row(json!({ "body": zeros }), ""), "[0, 0, 0,");
}

#[test]
fn r_reviews_a_message_with_only_a_payload() {
    let mut app = app_with(vec![message(
        "m1",
        "2026-01-02T03:04:00Z",
        json!({ "payload": { "n": 1 } }),
    )]);
    assert!(matches!(press(&mut app, "r"), Some(Effect::Review(_))));
}

#[test]
fn a_title_of_several_lines_shows_its_first_in_the_list_and_all_in_the_detail() {
    let app = app_with(vec![message(
        "m",
        "2026-01-02T03:04:00Z",
        json!({ "title": "\nDeploy failed\r\nat step 3\rretrying" }),
    )]);
    let shown = screen(&app);
    assert!(!shown.contains("\\u{"), "{shown}");
    assert!(shown.contains("▌ Deploy failed …"), "{shown}");
    assert!(shown.contains("││Deploy failed "), "{shown}");
    assert!(shown.contains("││at step 3 "), "{shown}");
    assert!(shown.contains("││retrying "), "{shown}");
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

fn chat_agents() -> Vec<Agent> {
    serde_json::from_value(json!([
        { "address": "t1", "name": "fix-login", "agent": "claude-code", "where": "hc-inbox", "status": "idle" },
        { "address": "t2", "agent": "pi", "where": "website", "status": "working" },
        { "address": "t3", "name": "hc-bot-triage", "agent": "pi", "bot": "triage", "status": "idle" }
    ]))
    .unwrap()
}

fn chat(app: &App) -> &crate::app::Chat {
    match &app.mode {
        Mode::Chat(chat) => chat,
        other => panic!("expected the chat box, got {other:?}"),
    }
}

struct Sent {
    token: u64,
    message: hc_inbox_proto::PublishRequest,
    to: Vec<hc_inbox_proto::Address>,
    published: Option<String>,
}

fn sent(effect: Option<Effect>) -> Sent {
    match job(effect).request {
        Request::Send {
            token,
            message,
            to,
            published,
        } => Sent {
            token,
            message: *message,
            to,
            published,
        },
        other => panic!("expected a send, got {other:?}"),
    }
}

fn confirm(app: &mut App, sent: &Sent) {
    let saved = message(
        "m9",
        "2026-01-02T05:00:00Z",
        json!({ "status": "done", "body": sent.message.body }),
    );
    app.update(Update::Sent {
        token: sent.token,
        result: Ok(Box::new(saved)),
    });
}

fn open_chat() -> App {
    let mut app = app_with(vec![rollback()]);
    assert!(matches!(press(&mut app, "c"), Some(Effect::LoadAgents)));
    app.update(Update::Agents(Ok(chat_agents())));
    app
}

#[test]
fn c_sends_the_text_to_every_recipient_picked_with_at() {
    let mut app = open_chat();
    press(&mut app, "@tri\n@web\t");
    assert_eq!(
        chat(&app).recipients,
        ["bot:triage".parse().unwrap(), "hc:t2".parse().unwrap()]
    );
    assert_eq!(chat(&app).text, "");

    let first = sent(press(&mut app, "deploy is done\n"));
    let (request, to) = (first.message.clone(), first.to.clone());
    assert_eq!(first.published, None);
    confirm(&mut app, &first);
    assert_eq!(app.notice.as_ref().unwrap().text, "Sent to @triage @t2");
    assert_eq!(request.title, "deploy is done");
    assert_eq!(request.body, "deploy is done");
    assert_eq!(request.sender, Some(hc_inbox_proto::Address::user()));
    assert_eq!(request.subscribers, [hc_inbox_proto::Address::user()]);
    assert_eq!(request.source.as_deref(), Some("tui"));
    assert_eq!(request.status, Some(Status::Done));
    assert_eq!(to, chat(&app).recipients);

    assert_eq!(chat(&app).text, "", "the text clears");
    let again = sent(press(&mut app, "and the next one\n"));
    assert_eq!(again.to.len(), 2, "the recipients stay");
    assert_eq!(again.message.body, "and the next one");
}

#[test]
fn backspace_on_empty_text_drops_the_last_recipient() {
    let mut app = open_chat();
    press(&mut app, "@tri\n@login\nhi");
    app.handle_key(key(KeyCode::Backspace));
    app.handle_key(key(KeyCode::Backspace));
    assert_eq!(chat(&app).recipients.len(), 2, "first the text goes");
    app.handle_key(key(KeyCode::Backspace));
    assert_eq!(chat(&app).recipients, ["bot:triage".parse().unwrap()]);
    app.handle_key(key(KeyCode::Backspace));
    app.handle_key(key(KeyCode::Backspace));
    assert!(chat(&app).recipients.is_empty());
}

#[test]
fn nothing_is_sent_without_text_or_a_recipient() {
    let mut app = open_chat();
    assert!(press(&mut app, "hello\n").is_none());
    assert!(app.notice.as_ref().unwrap().error);
    assert_eq!(chat(&app).text, "hello", "the text is kept");
    app.handle_key(ctrl('u'));
    press(&mut app, "@t2\n");
    assert!(press(&mut app, "  \n").is_none());
}

#[test]
fn an_at_word_picks_the_highlighted_candidate_or_reads_an_address() {
    let mut app = open_chat();
    press(&mut app, "@");
    assert_eq!(chat(&app).candidates().len(), 3);
    app.handle_key(ctrl('j'));
    press(&mut app, "\n");
    assert_eq!(chat(&app).recipients, ["hc:t2".parse().unwrap()]);

    press(&mut app, "@");
    assert_eq!(
        chat(&app).candidates().len(),
        2,
        "a recipient is offered once"
    );
    press(&mut app, "bot:slack\n");
    assert_eq!(chat(&app).recipients[1], "bot:slack".parse().unwrap());

    press(&mut app, "mail me@t1 ");
    assert!(chat(&app).mention().is_none(), "@ inside a word is text");
    press(&mut app, "@nobody\n");
    assert_eq!(
        chat(&app).text,
        "mail me@t1 @nobody",
        "no match adds nothing"
    );
    assert!(app.notice.as_ref().unwrap().error);
}

#[test]
fn chat_offers_running_agents_and_bots_but_not_shells() {
    let mut app = app_with(vec![rollback()]);
    press(&mut app, "c");
    let listed = serde_json::from_value(json!([
        { "address": "t1", "agent": "claude-code", "status": "idle" },
        { "address": "t2", "agent": "zsh", "where": "home" },
        { "address": "t3" },
        { "address": "t4", "name": "hc-bot-triage", "agent": "pi", "bot": "triage" }
    ]))
    .unwrap();
    app.update(Update::Agents(Ok(listed)));
    press(&mut app, "@");
    let offered: Vec<&str> = chat(&app)
        .candidates()
        .iter()
        .map(|agent| agent.address.as_str())
        .collect();
    assert_eq!(offered, ["t1", "t4"]);
    press(&mut app, "zsh");
    assert!(chat(&app).candidates().is_empty());
}

#[test]
fn a_terminal_address_and_its_agent_are_one_recipient() {
    let mut app = app_with(vec![rollback()]);
    press(&mut app, "c");
    press(&mut app, "@hc:t3\n@hc:fix-login\n");
    assert_eq!(
        chat(&app).recipients.len(),
        2,
        "unknown until hc lists them"
    );
    app.update(Update::Agents(Ok(chat_agents())));
    let named: Vec<String> = chat(&app).recipients.iter().map(mention).collect();
    assert_eq!(
        named,
        ["@triage", "@fix-login"],
        "the list names the recipients added before it"
    );
    press(&mut app, "@tri");
    assert!(chat(&app).candidates().is_empty(), "the bot is a recipient");
    app.handle_key(ctrl('u'));
    press(&mut app, "@hc:t3\n@hc:hc-bot-triage\n@bot:triage\n");
    assert_eq!(chat(&app).recipients.len(), 2);
    let request = sent(press(&mut app, "hi\n"));
    assert_eq!(request.to.len(), 2, "each agent is sent it once");

    press(&mut app, "\x1b");
    press(&mut app, "c");
    app.update(Update::Agents(Ok(chat_agents())));
    assert_eq!(chat(&app).recipients.len(), 2);
}

#[test]
fn a_send_before_hc_lists_the_agents_waits_to_name_its_recipients() {
    let mut app = open_chat();
    press(&mut app, "@tri\n\x1b");
    assert!(matches!(press(&mut app, "c"), Some(Effect::LoadAgents)));
    press(&mut app, "@hc:t3\n");
    assert_eq!(
        chat(&app).recipients.len(),
        2,
        "unknown yet: t3 is the bot's terminal"
    );
    assert!(press(&mut app, "hello\n").is_none(), "held");
    assert_eq!(chat(&app).text, "");
    assert!(press(&mut app, "again\n").is_none());
    assert!(app.notice.as_ref().unwrap().error, "one is held at a time");
    assert_eq!(chat(&app).text, "again", "the draft is kept");

    press(&mut app, "\x1b");
    let held = sent(app.update(Update::Agents(Ok(chat_agents()))));
    assert_eq!(held.message.body, "hello");
    assert_eq!(
        held.to,
        ["bot:triage".parse().unwrap()],
        "the bot hears it once"
    );

    let mut app = open_chat();
    press(&mut app, "\x1b");
    press(&mut app, "c");
    press(&mut app, "@hc:t3\nhello\n");
    let held = sent(app.update(Update::Agents(Err("no hc".into()))));
    assert_eq!(
        held.to,
        ["hc:t3".parse().unwrap()],
        "without a list it goes as typed"
    );

    let mut app = open_chat();
    press(&mut app, "\x1b");
    press(&mut app, "c@bot:triage\n");
    assert!(
        press(&mut app, "no terminal to name\n").is_some(),
        "only hc addresses wait"
    );
}

#[test]
fn a_failed_send_is_kept_and_ctrl_r_sends_it_again() {
    let mut app = open_chat();
    let first = sent(press(&mut app, "@tri\nfirst try\n"));
    assert_eq!(chat(&app).text, "");
    let published = "m9".to_string();
    app.update(Update::Sent {
        token: first.token,
        result: Err(SendFailed {
            error: "connection refused".into(),
            published: Some(published.clone()),
        }),
    });
    assert!(app.notice.as_ref().unwrap().error);
    assert_eq!(app.unsent.len(), 1);
    assert!(screen(&app).contains("1 unsent"));

    press(&mut app, "the next draft");
    let again = sent(app.handle_key(ctrl('r')));
    assert_eq!(again.message.body, "first try");
    assert_eq!(again.to, first.to);
    assert_eq!(again.published, Some(published), "only the forward is left");
    assert_eq!(chat(&app).text, "the next draft", "the draft stays");
    assert!(app.unsent.is_empty());

    app.update(Update::Sent {
        token: again.token,
        result: Err(SendFailed {
            error: "still down".into(),
            published: None,
        }),
    });
    assert_eq!(
        app.unsent[0].published.as_deref(),
        Some("m9"),
        "what a try published is never forgotten"
    );
    app.handle_key(ctrl('x'));
    assert!(app.unsent.is_empty());
    assert!(app.handle_key(ctrl('r')).is_none());
}

#[test]
fn a_long_draft_shows_its_end_and_the_picked_agent() {
    for draft in ["word ".repeat(300), "字".repeat(400)] {
        let mut app = open_chat();
        press(&mut app, &draft);
        press(&mut app, " @");
        app.handle_key(ctrl('j'));
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| crate::ui::render(frame, &app))
            .unwrap();
        let shown: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(shown.contains("@▏"), "the cursor shows: {shown}");
        let rows = highlighted(&app, 80, 24);
        assert!(
            rows.iter().any(|row| row.starts_with("\u{f06a9} t2")),
            "the highlighted agent shows: {rows:?}"
        );
        press(&mut app, "\n");
        assert_eq!(chat(&app).recipients, ["hc:t2".parse().unwrap()]);
    }
}

#[test]
fn the_chat_box_keeps_its_recipients_when_closed() {
    let mut app = open_chat();
    press(&mut app, "@tri\ndraft\x1b");
    assert!(matches!(app.mode, Mode::Normal));
    press(&mut app, "c");
    assert_eq!(chat(&app).recipients, ["bot:triage".parse().unwrap()]);
    assert_eq!(chat(&app).text, "");
}

#[test]
fn the_chat_box_shows_recipients_and_candidates() {
    let mut app = open_chat();
    press(&mut app, "@tri\nhi @");
    let shown = screen(&app);
    assert!(shown.contains("to: \u{f085} @triage"), "{shown}");
    assert!(shown.contains("\u{f06a9} t1  fix-login"), "{shown}");
    assert!(shown.contains("hi @"), "{shown}");
    assert!(
        !shown.contains("hc-bot-triage"),
        "a recipient leaves the list: {shown}"
    );
}

#[test]
fn long_chat_text_wraps_with_its_end_in_view() {
    let mut app = open_chat();
    press(&mut app, "@tri\n");
    press(&mut app, &"word ".repeat(40));
    let shown = screen(&app);
    assert!(shown.contains('▏'), "{shown}");
    assert!(shown.contains("drops a recipient"), "{shown}");
    press(&mut app, "@log");
    let shown = screen(&app);
    assert!(shown.contains("@log▏"), "{shown}");
    assert!(shown.contains("fix-login"), "{shown}");
}

#[test]
fn f_forwards_to_a_running_bot_through_hc_bot() {
    let mut app = app_with(vec![rollback()]);
    press(&mut app, "f");
    app.update(Update::Agents(Ok(chat_agents())));
    assert_eq!(
        forward_ops(press(&mut app, "triage\n\n")),
        [forward_op("bot:triage", None)]
    );
}

#[test]
fn a_lost_connection_shows_in_the_footer() {
    let mut app = App::new(false);
    assert!(screen(&app).contains("Connecting"));
    app.update(Update::Disconnected("refused".into()));
    assert_eq!(app.connection, Connection::Lost("refused".into()));
    assert!(screen(&app).contains("Not connected: refused"));
}

#[test]
fn reconnect_replaces_the_inbox_and_keeps_the_selection() {
    let mut app = app_with(vec![
        message("gone", "2026-01-02T03:02:00Z", json!({})),
        message("kept", "2026-01-02T03:01:00Z", json!({})),
    ]);
    press(&mut app, "j");
    app.update(Update::Disconnected("refused".into()));
    app.update(Update::Connected(vec![
        message("new", "2026-01-02T03:03:00Z", json!({})),
        message("kept", "2026-01-02T03:04:00Z", json!({"version": 2})),
    ]));
    assert_eq!(app.connection, Connection::Live);
    assert!(app.message("gone").is_none());
    assert_eq!(app.visible()[1].id, "new");
    assert_eq!(app.selected().unwrap().id, "kept");
}

fn find_span_sized(app: &App, width: u16, height: u16, needle: &str) -> (u16, u16, u16) {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal
        .draw(|frame| crate::ui::render(frame, app))
        .unwrap();
    let buffer = terminal.backend().buffer();
    for y in 0..buffer.area.height {
        let mut row_text = String::new();
        let mut cols = Vec::new();
        for x in 0..buffer.area.width {
            let sym = buffer[(x, y)].symbol();
            for _ in 0..sym.len() {
                cols.push(x);
            }
            row_text.push_str(sym);
        }
        if let Some(start) = row_text.find(needle) {
            let end = start + needle.len() - 1;
            return (cols[start], cols[end], y);
        }
    }
    panic!(
        "did not find {needle:?} on screen:\n{}",
        screen_sized(app, width, height)
    );
}

fn left_mouse(app: &mut App, kind: MouseEventKind, column: u16, row: u16) -> Option<Effect> {
    app.handle_mouse(MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    })
}

fn left_click(app: &mut App, column: u16, row: u16) -> Option<Effect> {
    let down = left_mouse(app, MouseEventKind::Down(MouseButton::Left), column, row);
    let up = left_mouse(app, MouseEventKind::Up(MouseButton::Left), column, row);
    down.or(up)
}

fn wheel(app: &mut App, column: u16, row: u16, down: bool, modifiers: KeyModifiers) {
    let kind = if down {
        MouseEventKind::ScrollDown
    } else {
        MouseEventKind::ScrollUp
    };
    app.handle_mouse(MouseEvent {
        kind,
        column,
        row,
        modifiers,
    });
}

fn click_text(app: &mut App, needle: &str) -> Option<Effect> {
    let (x, _, y) = find_span_sized(app, 100, 30, needle);
    left_click(app, x, y)
}

fn click_text_end(app: &mut App, needle: &str) -> Option<Effect> {
    let (_, end_x, y) = find_span_sized(app, 100, 30, needle);
    left_click(app, end_x, y)
}

#[test]
fn mouse_clicks_and_wheel_select_messages_and_drop_payload_view() {
    let messages: Vec<Message> = (0..12)
        .map(|i| {
            message(
                &format!("m{i:02}"),
                &format!("2026-01-02T03:{:02}:00Z", 20 - i),
                json!({ "payload": { "n": i } }),
            )
        })
        .collect();
    let mut app = app_with(messages);
    let _ = screen_sized(&app, 80, 8);
    press(&mut app, "p");
    assert!(app.shows_payload("m00"));

    let (x, _, y) = find_span_sized(&app, 80, 8, "title m03");
    left_click(&mut app, x, y);
    assert_eq!(app.selected().unwrap().id, "m03");
    assert!(!app.shows_payload("m00"));

    for _ in 0..8 {
        let _ = screen_sized(&app, 80, 8);
        wheel(&mut app, 4, 3, true, KeyModifiers::NONE);
    }
    assert_eq!(app.selected().unwrap().id, "m11");

    let (x, _, y) = find_span_sized(&app, 80, 8, "title m08");
    left_click(&mut app, x, y);
    assert_eq!(
        app.selected().unwrap().id,
        "m08",
        "scrolled list offset aligns"
    );

    let _ = screen_sized(&app, 80, 8);
    wheel(&mut app, 4, 3, false, KeyModifiers::NONE);
    assert_eq!(app.selected().unwrap().id, "m07");
}

#[test]
fn mouse_wheel_scrolls_detail_and_clicks_open_questions_or_reviews() {
    let body: String = (1..=30)
        .map(|i| format!("line {i:02}\n"))
        .collect::<String>();
    let mut msg = rollback();
    msg.body = body;
    msg.review = Some(hc_inbox_proto::ReviewRequest::File {
        path: "/plan.md".into(),
        terminal: None,
    });
    let mut app = app_with(vec![msg]);
    let _ = screen_sized(&app, 100, 16);
    assert_eq!(app.detail_scroll.get(), 0);

    wheel(&mut app, 60, 5, true, KeyModifiers::NONE);
    assert_eq!(app.detail_scroll.get(), 3);
    wheel(&mut app, 60, 5, false, KeyModifiers::NONE);
    assert_eq!(app.detail_scroll.get(), 0);

    click_text(&mut app, "r review");
    assert!(screen_sized(&app, 100, 16).contains("Start review?"));
    let effect = click_text_end(&mut app, "y confirm");
    assert!(matches!(effect, Some(Effect::Review(_))));

    while !screen_sized(&app, 100, 16).contains("q2: Why?") {
        wheel(&mut app, 60, 5, true, KeyModifiers::NONE);
    }
    let (x, _, y) = find_span_sized(&app, 100, 16, "q2: Why?");
    left_mouse(&mut app, MouseEventKind::Down(MouseButton::Left), x, y);
    assert_eq!(app.mode, Mode::Normal);
    app.update(Update::Clipboard(Ok("Selected text copied")));
    let _ = screen_sized(&app, 100, 16);
    left_mouse(&mut app, MouseEventKind::Up(MouseButton::Left), x, y);
    assert_eq!(
        form(&app).current,
        1,
        "opens directly on the clicked question"
    );
}

#[test]
fn dragging_question_text_highlights_and_copies_it_without_answering() {
    use ratatui::style::Modifier;

    let mut msg = rollback();
    msg.questions[0].context = Some("Copy 界 exactly\nSecond line".into());
    let mut app = app_with(vec![msg]);
    let (_, right, bottom) = find_span_sized(&app, 100, 30, "Second");
    let (left, _, top) = find_span_sized(&app, 100, 30, "界");
    left_mouse(
        &mut app,
        MouseEventKind::Down(MouseButton::Left),
        right,
        bottom,
    );
    left_mouse(
        &mut app,
        MouseEventKind::Drag(MouseButton::Left),
        left + 1,
        top,
    );
    assert_eq!(app.mode, Mode::Normal);

    let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
    let frame = terminal
        .draw(|frame| crate::ui::render(frame, &app))
        .unwrap();
    assert!(
        frame.buffer[(left, top)]
            .modifier
            .contains(Modifier::REVERSED)
    );
    assert!(
        !frame.buffer[(left - 1, top)]
            .modifier
            .contains(Modifier::REVERSED)
    );
    assert_eq!(app.take_detail_copy(frame.buffer), None);

    left_mouse(
        &mut app,
        MouseEventKind::Up(MouseButton::Left),
        left + 1,
        top,
    );
    let frame = terminal
        .draw(|frame| crate::ui::render(frame, &app))
        .unwrap();
    assert_eq!(
        app.take_detail_copy(frame.buffer).as_deref(),
        Some("界 exactly\nSecond")
    );
    assert_eq!(app.take_detail_copy(frame.buffer), None);
    assert_eq!(app.mode, Mode::Normal);
}

#[test]
fn dragging_back_to_the_press_or_scrolling_does_not_open_a_question() {
    let mut app = app_with(vec![rollback()]);
    let (x, end, y) = find_span_sized(&app, 100, 30, "Roll back?");
    left_mouse(&mut app, MouseEventKind::Down(MouseButton::Left), x, y);
    left_mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), end, y);
    left_mouse(&mut app, MouseEventKind::Up(MouseButton::Left), x, y);
    assert_eq!(app.mode, Mode::Normal);

    left_mouse(&mut app, MouseEventKind::Down(MouseButton::Left), x, y);
    wheel(&mut app, x, y, true, KeyModifiers::NONE);
    left_mouse(&mut app, MouseEventKind::Up(MouseButton::Left), x, y);
    assert_eq!(app.mode, Mode::Normal);
}

#[test]
fn footer_shortcuts_notice_and_help_respond_to_mouse_clicks() {
    let mut msg = rollback();
    msg.payload = Some(serde_json::from_value(json!({ "ok": true })).unwrap());
    let done = message("done1", "2026-01-02T03:01:00Z", json!({ "status": "done" }));
    let mut app = app_with(vec![msg, done]);

    let _ = screen_sized(&app, 100, 30);
    assert!(
        left_click(&mut app, 99, 29).is_none(),
        "shortcuts omitted on narrow widths have no hit box"
    );
    assert!(!app.shows_payload("m1"));

    let click_wide = |app: &mut App, needle: &str, end: bool| {
        let (start_x, end_x, y) = find_span_sized(app, 130, 30, needle);
        left_click(app, if end { end_x } else { start_x }, y)
    };

    click_wide(&mut app, "? help", true);
    assert_eq!(app.mode, Mode::Help);
    let _ = screen_sized(&app, 130, 30);
    left_click(&mut app, 2, 2);
    assert_eq!(
        app.mode,
        Mode::Normal,
        "clicking outside closes help without selecting"
    );
    assert_eq!(app.selected().unwrap().id, "m1");

    click_wide(&mut app, "p payload", true);
    assert!(app.shows_payload("m1"));
    click_wide(&mut app, "p body", false);
    assert!(!app.shows_payload("m1"));

    assert_eq!(app.visible().len(), 1);
    click_wide(&mut app, "tab switch", true);
    assert_eq!(app.tab, Tab::Tracking);
    assert!(app.visible().is_empty());
    click_wide(&mut app, "All (2)", false);
    assert_eq!(app.tab, Tab::All);
    assert_eq!(app.visible().len(), 2);
    click_wide(&mut app, "Pending (1)", false);
    assert_eq!(app.tab, Tab::Pending);
    assert_eq!(app.visible().len(), 1);

    let copied = click_wide(&mut app, "ctrl-y copy prompt", true);
    assert!(matches!(copied, Some(Effect::CopyPrompt(_))));
    app.update(Update::Clipboard(Ok("Copied agent prompt")));
    assert!(app.notice.is_some());
    click_wide(&mut app, "Copied agent prompt", false);
    assert!(app.notice.is_none(), "clicking the notice clears it");

    assert!(matches!(
        click_wide(&mut app, "q quit", false),
        Some(Effect::Quit)
    ));
}

#[test]
fn mouse_can_forward_a_done_message_with_a_note() {
    let mut done = rollback();
    done.status = Status::Done;
    done.resolution = Some(Resolution::Dismissed);
    let mut app = app_with(vec![done]);
    press(&mut app, "\t\t");
    click_text(&mut app, "f forward");
    app.update(Update::Agents(Ok(chat_agents())));
    press(&mut app, "triage");
    click_text_end(&mut app, "enter choose");
    assert!(screen(&app).contains("Forward to bot:triage"));
    press(&mut app, "For context");
    assert!(click_text(&mut app, "Note (optional)").is_none());

    click_text_end(&mut app, "esc back");
    assert!(screen(&app).contains("to: triage▏"));
    click_text_end(&mut app, "enter choose");
    assert_eq!(
        forward_ops(click_text_end(&mut app, "enter forward")),
        [forward_op("bot:triage", Some("For context"))]
    );
}

#[test]
fn answer_form_mouse_clicks_switch_tabs_highlight_choices_and_focus_fields() {
    let mut app = app_with(vec![rollback()]);
    click_text_end(&mut app, "enter answer");
    assert_eq!(form(&app).current, 0);
    assert_eq!(form(&app).entry().cursor, 1);

    assert!(
        click_text(&mut app, "○ 1. Roll back").is_none(),
        "clicking a choice highlights without submitting"
    );
    assert_eq!(form(&app).entry().cursor, 0);
    assert_eq!(form(&app).focus, Focus::Choices);

    click_text(&mut app, "○ o. Other…");
    assert_eq!(form(&app).entry().cursor, 2);
    assert_eq!(form(&app).focus, Focus::Other);
    press(&mut app, "custom");

    click_text(&mut app, "Tab to add a note");
    assert_eq!(form(&app).focus, Focus::Note);
    press(&mut app, "after 5pm");

    click_text(&mut app, " 2 ");
    assert_eq!(form(&app).current, 1);
    click_text(&mut app, " 1 ");
    assert_eq!(form(&app).current, 0);

    click_text(&mut app, "○ 1. Roll back");
    assert_eq!(form(&app).focus, Focus::Choices);
    assert_eq!(form(&app).entry().cursor, 0);

    let sent = answer_request(click_text_end(&mut app, "enter send"));
    assert_eq!(sent.answers[0].selected, ["Roll back"]);
    assert_eq!(sent.answers[0].note.as_deref(), Some("after 5pm"));
}

#[test]
fn answer_form_mouse_toggles_multi_choices_and_scrolls_prompt_and_editors() {
    let prompt: String = (1..=10)
        .map(|n| format!("[{n:02}]{}", "x".repeat(22)))
        .collect();
    let msg = message(
        "m",
        "2026-01-02T03:04:00Z",
        json!({
            "questions": [{
                "id": "q1",
                "prompt": prompt,
                "choices": ["Alpha", "Beta", "Gamma"],
                "multi": true
            }]
        }),
    );
    let mut app = app_with(vec![msg]);
    press(&mut app, "\n");
    assert!(click_text(&mut app, "[ ] 1. Alpha").is_none());
    assert!(click_text(&mut app, "[ ] 3. Gamma").is_none());
    assert_eq!(form(&app).entry().picked, [true, false, true]);
    assert!(click_text(&mut app, "[x] 1. Alpha").is_none());
    assert_eq!(form(&app).entry().picked, [false, false, true]);

    let (px, _, py) = find_span_sized(&app, 36, 10, "[01]");
    wheel(&mut app, px, py, true, KeyModifiers::NONE);
    let scrolled = screen_sized(&app, 36, 10);
    assert!(!scrolled.contains("[01]"), "{scrolled}");

    press(&mut app, "\t");
    press(&mut app, &"note ".repeat(25));
    let (nx, _, ny) = find_span_sized(&app, 36, 12, "▏");
    wheel(&mut app, nx, ny, false, KeyModifiers::NONE);
    assert!(!screen_sized(&app, 36, 12).contains("▏"));
    wheel(&mut app, nx, ny, true, KeyModifiers::NONE);
    assert!(screen_sized(&app, 36, 12).contains("▏"));

    wheel(&mut app, nx, ny, false, KeyModifiers::CONTROL);
    assert!(screen_sized(&app, 36, 12).contains("[01]"));
}

fn forward_form(app: &App) -> &crate::app::Forward {
    match &app.mode {
        Mode::Forward(forward) => forward,
        other => panic!("expected Mode::Forward, got {other:?}"),
    }
}

#[test]
fn forward_and_chat_popups_handle_mouse_selection_and_backdrop_close() {
    let mut app = app_with(vec![rollback()]);
    click_text(&mut app, "f forward");
    app.update(Update::Agents(Ok(chat_agents())));
    assert_eq!(forward_form(&app).cursor, 0);
    assert!(
        click_text(&mut app, "t2").is_none(),
        "click highlights only"
    );
    assert_eq!(forward_form(&app).cursor, 1);
    let (fx, _, fy) = find_span_sized(&app, 100, 30, "t2");
    wheel(&mut app, fx, fy, true, KeyModifiers::NONE);
    assert_eq!(forward_form(&app).cursor, 2);
    left_click(&mut app, 1, 1);
    assert_eq!(app.mode, Mode::Normal);

    click_text(&mut app, "c chat");
    app.update(Update::Agents(Ok(chat_agents())));
    press(&mut app, "@");
    let (cx, _, cy) = find_span_sized(&app, 100, 30, "@triage");
    wheel(&mut app, cx, cy, false, KeyModifiers::NONE);
    click_text(&mut app, "@triage");
    assert_eq!(chat(&app).recipients, ["bot:triage".parse().unwrap()]);
    assert_eq!(chat(&app).text, "");

    let _ = screen(&app);
    left_click(&mut app, 1, 1);
    assert_eq!(app.mode, Mode::Normal);
    click_text(&mut app, "c chat");
    assert_eq!(
        chat(&app).recipients,
        ["bot:triage".parse().unwrap()],
        "backdrop close preserves recipients"
    );
    press(&mut app, "ship it");
    let outgoing = sent(click_text_end(&mut app, "enter send"));
    assert_eq!(outgoing.message.body, "ship it");
}

#[test]
fn mouse_handles_sending_forms_done_questions_and_stale_confirmations() {
    let mut done = rollback();
    done.status = Status::Done;
    let mut app = app_with(vec![done]);
    press(&mut app, "\t\t");
    click_text(&mut app, "q1: Roll back?");
    assert_eq!(app.mode, Mode::Normal);
    assert!(app.notice.as_ref().unwrap().error);

    let mut app = app_with(vec![rollback()]);
    press(&mut app, "\n");
    let _ = answer_request(click_text(&mut app, "enter send"));
    assert!(form(&app).sending.is_some());
    click_text_end(&mut app, "esc close");
    assert_eq!(app.mode, Mode::Normal);

    let mut msg = rollback();
    let mut app = app_with(vec![msg.clone()]);
    click_text(&mut app, "d done");
    assert!(app.confirmation.is_some());
    msg.version += 1;
    app.update(Update::Event(Box::new(event(msg))));
    assert!(screen(&app).contains("Message changed. Esc to go back."));
    click_text(&mut app, "Message changed");
    assert!(app.confirmation.is_none());
}

#[test]
fn linear_tracked_messages_show_indicator_and_require_unlink_before_handling() {
    let mut app = app_with(vec![rollback()]);
    app.update(Update::LinearConfig {
        available: true,
        projects: vec!["Gradual".into(), "Agent Inbox".into()],
    });

    assert!(press(&mut app, "l").is_none());
    let picker = screen(&app);
    assert!(picker.contains("Track in Linear"), "{picker}");
    assert!(picker.contains("(No project)"), "{picker}");
    assert!(picker.contains("Gradual"), "{picker}");
    let track_job = job(press(&mut app, "\n"));
    assert_eq!(track_job.id, "m1");
    assert_eq!(
        track_job.request,
        Request::LinearTrack {
            if_version: 4,
            project: Some(String::new()),
        }
    );

    let mut tracked = rollback();
    tracked.version = 5;
    tracked.linear = Some(hc_inbox_proto::LinearIssue {
        id: "iss-1".into(),
        identifier: "ENG-42".into(),
        url: "https://linear.app/example/issue/ENG-42".into(),
        linked: true,
    });
    app.update(Update::Saved {
        label: track_job.label,
        message: Box::new(tracked.clone()),
        ticket: None,
    });
    assert_eq!(
        app.notice.as_ref().unwrap().text,
        "Tracked in Linear as ENG-42"
    );
    press(&mut app, "\x1b");
    let pending_after_track = screen(&app);
    assert!(
        pending_after_track.contains("Pending (0)")
            && pending_after_track.contains("Tracking (1)")
            && pending_after_track.contains("Nothing pending"),
        "{pending_after_track}"
    );

    press(&mut app, "\t");
    let rendered = screen(&app);
    assert!(rendered.contains("ENG-42"), "{rendered}");
    assert!(rendered.contains("Linear ENG-42 (tracked)"), "{rendered}");
    assert!(rendered.contains("l unlink"), "{rendered}");

    for attempt in ["\n", "r", "d", "x", "l"] {
        assert!(press(&mut app, attempt).is_none(), "blocked on {attempt:?}");
        let confirm = screen(&app);
        assert!(
            confirm.contains("Unlink ENG-42 from Linear?"),
            "{attempt:?}: {confirm}"
        );
        press(&mut app, "n");
        assert!(app.confirmation.is_none());
    }

    assert!(press(&mut app, "d").is_none());
    let unlink_job = job(press(&mut app, "y"));
    assert_eq!(unlink_job.id, "m1");
    assert_eq!(unlink_job.request, Request::LinearUnlink { if_version: 5 });

    let mut unlinked = tracked;
    unlinked.version = 6;
    unlinked.linear.as_mut().unwrap().linked = false;
    app.update(Update::Saved {
        label: unlink_job.label,
        message: Box::new(unlinked),
        ticket: None,
    });
    press(&mut app, "\x1b");
    let tracking_after_unlink = screen(&app);
    assert!(
        tracking_after_unlink.contains("Nothing tracked in Linear"),
        "{tracking_after_unlink}"
    );
    app.handle_key(key(KeyCode::BackTab));
    let after = screen(&app);
    assert!(after.contains("Linear ENG-42 (unlinked)"), "{after}");
    assert!(after.contains("l track again"), "{after}");

    press(&mut app, "\n");
    assert!(matches!(app.mode, Mode::Answer(_)));
    press(&mut app, "\x1b");

    // Pick a configured project via mouse or filter before submitting re-track.
    assert!(press(&mut app, "l").is_none());
    click_text(&mut app, "Agent Inbox");
    let retrack_job = job(click_text_end(&mut app, "enter track"));
    assert_eq!(
        retrack_job.request,
        Request::LinearTrack {
            if_version: 6,
            project: Some("Agent Inbox".into()),
        }
    );
}

#[test]
fn vim_visual_selection_toggles_with_v_and_batches_actions() {
    let m1 = message("m1", "2026-01-02T03:03:00Z", json!({ "version": 1 }));
    let m2 = message("m2", "2026-01-02T03:02:00Z", json!({ "version": 2 }));
    let m3 = message("m3", "2026-01-02T03:01:00Z", json!({ "version": 3 }));
    let mut app = app_with(vec![m1, m2, m3]);

    assert!(!app.is_selecting());
    press(&mut app, "v");
    assert!(app.is_selecting());
    press(&mut app, "j");
    assert_eq!(app.selected_range(), Some(0..=1));
    let rendered = screen(&app);
    assert!(
        rendered.contains("Pending (3)") && rendered.contains("2 selected"),
        "{rendered}"
    );
    assert!(rendered.contains("● title m1"), "{rendered}");
    assert!(rendered.contains("● title m2"), "{rendered}");
    assert!(!rendered.contains("● title m3"), "{rendered}");

    // v again aborts selection.
    press(&mut app, "v");
    assert!(!app.is_selecting());
    assert_eq!(app.selected_range(), None);

    // Batch dismiss from m2 down to m3.
    press(&mut app, "vj");
    assert_eq!(app.selected_range(), Some(1..=2));
    let dismiss_job = job(press(&mut app, "x"));
    assert!(!app.is_selecting(), "action exits visual selection");
    assert_eq!(
        dismiss_job.request,
        Request::Batch {
            items: vec![
                ("m2".into(), Request::Dismiss { if_version: 2 }),
                ("m3".into(), Request::Dismiss { if_version: 3 }),
            ]
        }
    );

    // Batch track in Linear across all 3 with G, picking a custom project name.
    press(&mut app, "gvG");
    assert_eq!(app.selected_range(), Some(0..=2));
    assert!(press(&mut app, "l").is_none());
    assert!(screen(&app).contains("Track 3 in Linear"));
    let linear_job = job(press(&mut app, "Gradual\n"));
    assert_eq!(
        linear_job.request,
        Request::Batch {
            items: vec![
                (
                    "m1".into(),
                    Request::LinearTrack {
                        if_version: 1,
                        project: Some("Gradual".into()),
                    }
                ),
                (
                    "m2".into(),
                    Request::LinearTrack {
                        if_version: 2,
                        project: Some("Gradual".into()),
                    }
                ),
                (
                    "m3".into(),
                    Request::LinearTrack {
                        if_version: 3,
                        project: Some("Gradual".into()),
                    }
                ),
            ]
        }
    );

    // Batch copy prompt lists every selected id.
    press(&mut app, "gvj");
    let Some(Effect::CopyPrompt(prompt)) = app.handle_key(ctrl('y')) else {
        panic!("expected batch prompt");
    };
    assert!(prompt.contains("m1, m2"), "{prompt}");

    // Batch forward sends to chosen recipient for every selected message.
    press(&mut app, "gvj");
    assert!(matches!(press(&mut app, "f"), Some(Effect::LoadAgents)));
    app.update(Update::Agents(Ok(chat_agents())));
    press(&mut app, "\n");
    let fwd_job = job(press(&mut app, "Please check\n"));
    assert!(matches!(fwd_job.request, Request::Batch { items } if items.len() == 2));
}

#[test]
fn batch_done_confirms_when_any_selected_message_has_questions() {
    let q_msg = rollback();
    let plain = message("m2", "2026-01-02T03:01:00Z", json!({ "version": 2 }));
    let mut app = app_with(vec![q_msg, plain]);

    press(&mut app, "vj");
    assert!(press(&mut app, "d").is_none());
    let confirm = screen(&app);
    assert!(confirm.contains("Mark 2 messages done?"), "{confirm}");
    assert!(confirm.contains("1 of 2 have questions"), "{confirm}");
    let done_job = job(press(&mut app, "y"));
    assert!(matches!(done_job.request, Request::Batch { items } if items.len() == 2));
}

#[test]
fn purged_events_evict_messages_and_counts_show_uncapped_totals() {
    let mut app = app_with(vec![
        rollback(),
        message("m2", "2026-01-02T03:01:00Z", json!({ "status": "done" })),
    ]);
    app.update(Update::Counts(hc_inbox_proto::Counts {
        pending: 1,
        waiting: 1,
        done: 500,
        ..Default::default()
    }));
    press(&mut app, "\t\t");
    assert!(screen_sized(&app, 120, 30).contains("All (501)"));
    assert!(screen(&app).contains("All(501)"), "{}", screen(&app));
    press(&mut app, "\t");

    // Open Answer form on m1; purging m1 closes the form and updates counts.
    press(&mut app, "\n");
    assert!(matches!(app.mode, Mode::Answer(_)));
    let purged: hc_inbox_proto::Event = serde_json::from_value(json!({
        "seq": 9,
        "counts": { "new": 0, "triage": 0, "pending": 0, "waiting": 0, "done": 0 },
        "kind": "purged",
        "at": "2026-02-01T00:00:00Z",
        "ids": ["m1", "m2"]
    }))
    .unwrap();
    app.update(Update::Event(Box::new(purged)));
    assert_eq!(app.mode, Mode::Normal);
    assert!(app.visible().is_empty());
    assert!(screen(&app).contains("Pending (0)"), "{}", screen(&app));
}

#[test]
fn delivered_events_do_not_redraw_or_interrupt_detail_drag_and_terminals_refresh_on_demand() {
    let mut app = app_with(vec![message(
        "m1",
        "2026-01-02T03:04:00Z",
        json!({ "body": "Selectable line of text" }),
    )]);
    let now = std::time::Instant::now();
    assert!(
        !app.take_terminal_refresh(now),
        "messages without hc participants do not run hc ls"
    );

    // Start a mouse drag on the detail pane.
    let _ = screen(&app);
    app.handle_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 45,
        row: 4,
        modifiers: KeyModifiers::NONE,
    });
    app.handle_mouse(MouseEvent {
        kind: MouseEventKind::Drag(MouseButton::Left),
        column: 55,
        row: 4,
        modifiers: KeyModifiers::NONE,
    });
    assert!(app.detail_mouse.is_some());

    let delivered: hc_inbox_proto::Event = serde_json::from_value(json!({
        "seq": 2,
        "counts": { "new": 0, "triage": 0, "pending": 1, "waiting": 1, "done": 0 },
        "kind": "message",
        "change": {
            "at": "2026-01-02T03:04:05Z",
            "version": 1,
            "event": "delivered",
            "to": { "kind": "bot", "address": "triage" },
            "ok": true
        },
        "message": message("m1", "2026-01-02T03:04:00Z", json!({ "body": "Selectable line of text" }))
    }))
    .unwrap();
    let (_, redraw) = app.update_with_redraw(Update::Event(Box::new(delivered)));
    assert!(!redraw);
    assert!(app.detail_mouse.is_some(), "drag survives delivered noise");

    // Selecting a message with an hc participant triggers an on-demand refresh with TTL.
    let mut app = app_with(vec![message(
        "m_hc",
        "2026-01-02T03:05:00Z",
        json!({ "sender": { "kind": "hc", "address": "t42" } }),
    )]);
    assert!(app.take_terminal_refresh(now));
    assert!(!app.take_terminal_refresh(now), "in-flight guard");
    let (_, changed) = app.update_with_redraw(Update::Terminals(vec![]));
    assert!(!changed);
    assert!(
        !app.take_terminal_refresh(std::time::Instant::now()),
        "cached within TTL"
    );
}
