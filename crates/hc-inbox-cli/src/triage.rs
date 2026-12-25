//! `hc-inbox-cli triage`: shows the oldest message waiting in triage and acts on it, one answer per line, until
//! none is left.

use std::collections::HashSet;
use std::io::{BufRead, Write};

use anyhow::{Result, bail};
use hc_inbox_proto::client::blocking::Client;
use hc_inbox_proto::{
    Address, LinearRequest, ListQuery, Message, Op, PatchRequest, Question, Resolution, Status,
};

use crate::{print_json, render, update};

pub const HELP: &str = "\
d                 dismiss: done, nothing to do
p                 pending: the user decides
q                 ask the user a question, then make it pending
f ADDRESS [NOTE]  forward without closing, such as f hc:t12 Please look at this
l [PROJECT]       linear: triage in Linear (no project by default)
s                 skip it for now
x                 quit";

#[derive(Debug, PartialEq)]
enum Action {
    Dismiss,
    Pending,
    Question,
    Forward { to: Address, note: Option<String> },
    Linear { project: Option<String> },
    Skip,
    Quit,
}

fn parse(line: &str) -> Result<Action, String> {
    let line = line.trim();
    let (word, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    let rest = rest.trim();
    let action = match word {
        "d" | "dismiss" => Action::Dismiss,
        "p" | "pending" => Action::Pending,
        "q" | "question" => Action::Question,
        "f" | "forward" if rest.is_empty() => {
            return Err("forward to whom? f ADDRESS [NOTE]".into());
        }
        "f" | "forward" => {
            let (address, note) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
            let note = note.trim();
            return Ok(Action::Forward {
                to: address.parse()?,
                note: (!note.is_empty()).then(|| note.to_owned()),
            });
        }
        "l" | "linear" => {
            return Ok(Action::Linear {
                project: (!rest.is_empty()).then(|| rest.to_owned()),
            });
        }
        "s" | "skip" => Action::Skip,
        "x" | "quit" => Action::Quit,
        _ => return Err(format!("unknown action {line:?}")),
    };
    if !rest.is_empty() {
        return Err(format!("{word} takes nothing after it"));
    }
    Ok(action)
}

/// What the user typed, or `None` at the end of the input.
fn ask(input: &mut impl BufRead, log: &mut impl Write, prompt: &str) -> Result<Option<String>> {
    write!(log, "{prompt}")?;
    log.flush()?;
    let mut line = String::new();
    if input.read_line(&mut line)? == 0 {
        writeln!(log)?;
        return Ok(None);
    }
    Ok(Some(line.trim_end_matches(['\r', '\n']).to_owned()))
}

/// A yes or no, no when left empty, asked again until it is one; `None` at the end of the input.
fn confirm(input: &mut impl BufRead, log: &mut impl Write, prompt: &str) -> Result<Option<bool>> {
    loop {
        let Some(line) = ask(input, log, prompt)? else {
            return Ok(None);
        };
        match line.trim().to_ascii_lowercase().as_str() {
            "y" | "yes" => return Ok(Some(true)),
            "" | "n" | "no" => return Ok(Some(false)),
            _ => {}
        }
    }
}

/// The most messages one list returns: triage works through the most recently updated ones, oldest first.
const WINDOW: usize = 1000;

/// Whether `message` still waits in triage for `subscriber`: a bot may have taken it since it was listed.
fn waiting(message: &Message, subscriber: Option<&Address>) -> bool {
    message.status == Status::Triage
        && !message.linear.as_ref().is_some_and(|l| l.linked)
        && subscriber.is_none_or(|subscriber| message.has_subscriber(subscriber))
}

/// Messages and results go to `out`; prompts and notes to `log`, so `--json` output stays parseable.
pub fn run(
    client: &Client,
    subscriber: Option<&Address>,
    input: &mut impl BufRead,
    out: &mut impl Write,
    log: &mut impl Write,
    json: bool,
) -> Result<()> {
    let mut skipped: HashSet<String> = HashSet::new();
    let mut warned = false;
    loop {
        let listed = client.list(&ListQuery {
            status: Some(Status::Triage),
            subscriber: subscriber.map(ToString::to_string),
            limit: Some(WINDOW),
            ..Default::default()
        })?;
        let full = listed.len() >= WINDOW;
        if full && !warned {
            writeln!(
                log,
                "More than {WINDOW} messages wait in triage: this goes through the {WINDOW} most recently updated, oldest first."
            )?;
            warned = true;
        }
        let Some(next) = listed
            .iter()
            .rev()
            .find(|message| !skipped.contains(&message.id))
        else {
            if full {
                writeln!(
                    log,
                    "Skipped all {} shown; older messages may still wait in triage.",
                    skipped.len()
                )?;
            } else {
                writeln!(log, "Nothing left to triage.")?;
            }
            return Ok(());
        };
        let message = client.get(&next.id)?;
        if !waiting(&message, subscriber) {
            continue;
        }
        if json {
            print_json(out, &message)?;
        } else {
            render::show(out, &message)?;
            writeln!(out)?;
        }
        let chosen = loop {
            let Some(line) = ask(
                input,
                log,
                "[d]ismiss [p]ending [q]uestion [f]orward [l]inear [s]kip [x] quit (? for help): ",
            )?
            else {
                return Ok(());
            };
            if line.trim() == "?" {
                writeln!(log, "{HELP}")?;
                continue;
            }
            match parse(&line) {
                Ok(Action::Quit) => return Ok(()),
                Ok(Action::Skip) => break None,
                Ok(Action::Linear { project }) => break Some(Err(project)),
                Ok(action) => match ops(action, input, log)? {
                    Some(ops) => break Some(Ok(ops)),
                    None => return Ok(()),
                },
                Err(err) => writeln!(log, "{err}; ? lists the actions")?,
            }
        };
        let Some(chosen) = chosen else {
            skipped.insert(message.id);
            continue;
        };
        let result = match chosen {
            Ok(ops) => {
                let forwarded = matches!(ops.as_slice(), [Op::Forward { .. }]);
                let request = PatchRequest {
                    if_version: message.version,
                    ops,
                };
                client
                    .patch(&message.id, &request)
                    .map(|changed| (changed, forwarded))
            }
            Err(project) => client
                .track_linear(
                    &message.id,
                    &LinearRequest {
                        if_version: Some(message.version),
                        project,
                    },
                )
                .map(|changed| (changed, true)),
        };
        match result {
            Ok((changed, keep_skipped)) => {
                if keep_skipped {
                    skipped.insert(message.id);
                }
                if json {
                    print_json(out, &changed)?;
                } else {
                    render::changed(out, &changed)?;
                    writeln!(out)?;
                }
            }
            Err(err) if err.is_conflict() => {
                let now = match err.current() {
                    Some(current) => current.clone(),
                    None => client.get(&message.id)?,
                };
                writeln!(
                    log,
                    "{}; showing it again",
                    update::describe_changes(&message, &now)
                )?;
            }
            Err(err) => bail!(err),
        }
    }
}

/// The operations of `action`, asking for what it needs; `None` when the input ends.
fn ops(action: Action, input: &mut impl BufRead, log: &mut impl Write) -> Result<Option<Vec<Op>>> {
    Ok(Some(match action {
        Action::Dismiss => vec![
            Op::SetStatus(Status::Done),
            Op::SetResolution(Resolution::Dismissed),
        ],
        Action::Pending => vec![Op::SetStatus(Status::Pending)],
        Action::Forward { to, note } => vec![Op::Forward { to: vec![to], note }],
        Action::Question => {
            let prompt = loop {
                let Some(prompt) = ask(input, log, "Question: ")? else {
                    return Ok(None);
                };
                if !prompt.trim().is_empty() {
                    break prompt;
                }
            };
            let Some(choices) = ask(
                input,
                log,
                "Choices, separated by commas (none for free text): ",
            )?
            else {
                return Ok(None);
            };
            let choices: Vec<String> = choices
                .split(',')
                .map(str::trim)
                .filter(|choice| !choice.is_empty())
                .map(str::to_owned)
                .collect();
            let multi = if choices.len() > 1 {
                let Some(multi) = confirm(input, log, "Allow several choices? [y/N] ")? else {
                    return Ok(None);
                };
                multi
            } else {
                false
            };
            vec![
                Op::AddQuestion(Question {
                    id: String::new(),
                    prompt,
                    context: None,
                    choices,
                    recommended: None,
                    multi,
                }),
                Op::SetStatus(Status::Pending),
            ]
        }
        Action::Linear { .. } | Action::Skip | Action::Quit => {
            unreachable!("handled by the caller")
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hc_inbox_proto::AddressKind;

    #[test]
    fn actions_parse_by_letter_or_word() {
        assert_eq!(parse("d"), Ok(Action::Dismiss));
        assert_eq!(parse(" pending "), Ok(Action::Pending));
        assert_eq!(parse("l"), Ok(Action::Linear { project: None }));
        assert_eq!(parse("linear"), Ok(Action::Linear { project: None }));
        assert_eq!(
            parse("l Gradual"),
            Ok(Action::Linear {
                project: Some("Gradual".into()),
            })
        );
        assert_eq!(
            parse("f bot:review"),
            Ok(Action::Forward {
                to: Address::new(AddressKind::Bot, "review"),
                note: None,
            })
        );
        assert!(parse("f").is_err());
        assert!(parse("f mail:x").is_err());
        assert!(parse("d now").is_err());
        assert!(parse("y").is_err());
        assert_eq!(parse("x"), Ok(Action::Quit));
    }

    #[test]
    fn a_message_taken_since_it_was_listed_no_longer_waits() {
        let mut message: Message = serde_json::from_value(serde_json::json!({
            "id": "msg_x", "version": 2, "status": "triage", "source": "api", "title": "t",
            "subscribers": [{ "kind": "bot", "address": "triage" }],
            "created": "2026-01-02T03:04:05Z", "updated": "2026-01-02T03:04:05Z"
        }))
        .unwrap();
        let triage = Address::new(AddressKind::Bot, "triage");
        let other = Address::new(AddressKind::Bot, "other");
        assert!(waiting(&message, None));
        assert!(waiting(&message, Some(&triage)));
        assert!(!waiting(&message, Some(&other)));
        message.status = Status::Pending;
        assert!(!waiting(&message, None));
    }

    #[test]
    fn a_question_takes_a_prompt_and_choices() {
        let mut input = "\nRoll back?\nRoll back, Wait ,\n\n".as_bytes();
        let ops = ops(Action::Question, &mut input, &mut Vec::new())
            .unwrap()
            .unwrap();
        let Op::AddQuestion(question) = &ops[0] else {
            panic!("{ops:?}");
        };
        assert_eq!(question.prompt, "Roll back?");
        assert_eq!(question.choices, ["Roll back", "Wait"]);
        assert!(!question.multi);
        assert_eq!(ops[1], Op::SetStatus(Status::Pending));
        assert_eq!(
            super::ops(Action::Question, &mut "Why?".as_bytes(), &mut Vec::new()).unwrap(),
            None
        );
    }

    #[test]
    fn a_question_with_several_choices_can_take_more_than_one() {
        let multi = |input: &str| {
            let ops = ops(Action::Question, &mut input.as_bytes(), &mut Vec::new()).unwrap()?;
            let Op::AddQuestion(question) = &ops[0] else {
                panic!("{ops:?}");
            };
            Some(question.multi)
        };
        assert_eq!(multi("Which?\napi, web\ny\n"), Some(true));
        assert_eq!(multi("Which?\napi, web\nmaybe\n YES \n"), Some(true));
        assert_eq!(multi("Which?\napi, web\nno\n"), Some(false));
        assert_eq!(multi("Which?\napi, web\n"), None);
        assert_eq!(multi("Which?\napi\n"), Some(false), "not asked");
        assert_eq!(multi("Which?\n\n"), Some(false), "not asked");
    }
}
