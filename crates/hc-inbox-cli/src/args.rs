//! Turns flags that belong to the flag before them, such as each `--choice` after a
//! `--question`, into questions, answers and review requests. clap keeps each flag's values
//! apart, so they are matched up by their positions on the command line.

use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow, bail};
use clap::parser::ValueSource;
use clap::{ArgAction, ArgMatches, Args};
use hc_inbox_proto::{Answer, Question, ReviewRequest};

/// Where the command runs: what the review flags fill in.
#[derive(Debug, Clone, Default)]
pub struct Context {
    /// `$HC_TERMINAL_ID`.
    pub terminal: Option<String>,
    pub cwd: PathBuf,
}

impl Context {
    pub fn from_env() -> Result<Self> {
        Ok(Self {
            terminal: std::env::var("HC_TERMINAL_ID")
                .ok()
                .filter(|id| !id.is_empty()),
            cwd: std::env::current_dir()?,
        })
    }

    fn absolute(&self, path: &Path) -> PathBuf {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.cwd.join(path)
        }
    }
}

/// The positions of each occurrence of the argument `id` on the command line. clap also gives
/// a position to a default value, such as an absent flag's `false`, so those are left out.
pub fn positions(matches: &ArgMatches, id: &str) -> Vec<usize> {
    if matches.value_source(id) != Some(ValueSource::CommandLine) {
        return Vec::new();
    }
    matches
        .indices_of(id)
        .map(|indices| indices.collect())
        .unwrap_or_default()
}

/// For each occurrence of `--{flag}`, the index of the `--{owner}` it follows.
fn owners(owner_at: &[usize], at: &[usize], flag: &str, owner: &str) -> Result<Vec<usize>> {
    at.iter()
        .map(|&position| {
            owner_at
                .iter()
                .rposition(|&owner_position| owner_position < position)
                .ok_or_else(|| anyhow!("--{flag} must follow a --{owner}"))
        })
        .collect()
}

/// Puts each value in the slot of the owner it follows, refusing a second value for one owner.
fn assign_once(
    slots: &mut [Option<String>],
    owners: Vec<usize>,
    values: &[String],
    flag: &str,
    owner: &str,
) -> Result<()> {
    for (index, value) in owners.into_iter().zip(values) {
        if slots[index].replace(value.clone()).is_some() {
            bail!("--{flag} is given twice for one --{owner}");
        }
    }
    Ok(())
}

#[derive(Debug, Default, Args)]
pub struct QuestionDetails {
    /// A choice for the question before it; repeat it for each choice. Without one, the
    /// question takes free text
    #[arg(long, value_name = "TEXT")]
    pub choice: Vec<String>,
    /// The choice to recommend for the question before it
    #[arg(long, value_name = "TEXT")]
    pub recommended: Vec<String>,
    /// Lets the question before it take several choices
    #[arg(long, num_args = 0, default_missing_value = "true", action = ArgAction::Append)]
    pub multi: Vec<bool>,
    /// Markdown that explains the question before it
    #[arg(long, value_name = "MARKDOWN")]
    pub context: Vec<String>,
}

/// The questions given by `--{flag} PROMPT` and the details that follow each, with the
/// position of each prompt.
pub fn questions(
    matches: &ArgMatches,
    id: &str,
    flag: &str,
    prompts: &[String],
    details: &QuestionDetails,
) -> Result<Vec<(usize, Question)>> {
    let prompt_at = positions(matches, id);
    let mut questions: Vec<Question> = prompts
        .iter()
        .map(|prompt| Question {
            id: String::new(),
            prompt: prompt.clone(),
            context: None,
            choices: Vec::new(),
            recommended: None,
            multi: false,
        })
        .collect();

    let choice_owners = owners(&prompt_at, &positions(matches, "choice"), "choice", flag)?;
    for (index, choice) in choice_owners.into_iter().zip(&details.choice) {
        questions[index].choices.push(choice.clone());
    }
    for index in owners(&prompt_at, &positions(matches, "multi"), "multi", flag)? {
        questions[index].multi = true;
    }
    let mut recommended = vec![None; questions.len()];
    assign_once(
        &mut recommended,
        owners(
            &prompt_at,
            &positions(matches, "recommended"),
            "recommended",
            flag,
        )?,
        &details.recommended,
        "recommended",
        flag,
    )?;
    let mut context = vec![None; questions.len()];
    assign_once(
        &mut context,
        owners(&prompt_at, &positions(matches, "context"), "context", flag)?,
        &details.context,
        "context",
        flag,
    )?;
    for ((question, recommended), context) in questions.iter_mut().zip(recommended).zip(context) {
        question.recommended = recommended;
        question.context = context;
    }
    Ok(prompt_at.into_iter().zip(questions).collect())
}

#[derive(Debug, Default, Args)]
pub struct AnswerFlags {
    /// The id of a question to answer, such as q1; the flags after it answer it
    #[arg(long, value_name = "ID")]
    pub question: Vec<String>,
    /// A choice to select; repeat it for a question that takes several
    #[arg(long, value_name = "TEXT")]
    pub choice: Vec<String>,
    /// Free text, instead of or besides the choices
    #[arg(long, value_name = "TEXT")]
    pub other: Vec<String>,
    /// A note on the answer
    #[arg(long, value_name = "TEXT")]
    pub note: Vec<String>,
}

pub fn answers(matches: &ArgMatches, flags: &AnswerFlags) -> Result<Vec<Answer>> {
    let question_at = positions(matches, "question");
    let mut answers: Vec<Answer> = flags
        .question
        .iter()
        .map(|question| Answer {
            question: question.clone(),
            selected: Vec::new(),
            other: None,
            note: None,
        })
        .collect();
    let choice_owners = owners(
        &question_at,
        &positions(matches, "choice"),
        "choice",
        "question",
    )?;
    for (index, choice) in choice_owners.into_iter().zip(&flags.choice) {
        answers[index].selected.push(choice.clone());
    }
    let mut other = vec![None; answers.len()];
    assign_once(
        &mut other,
        owners(
            &question_at,
            &positions(matches, "other"),
            "other",
            "question",
        )?,
        &flags.other,
        "other",
        "question",
    )?;
    let mut note = vec![None; answers.len()];
    assign_once(
        &mut note,
        owners(
            &question_at,
            &positions(matches, "note"),
            "note",
            "question",
        )?,
        &flags.note,
        "note",
        "question",
    )?;
    for ((answer, other), note) in answers.iter_mut().zip(other).zip(note) {
        answer.other = other;
        answer.note = note;
    }
    Ok(answers)
}

#[derive(Debug, Default, Args)]
pub struct ReviewFlags {
    /// Ask for a review of this file or folder in plannotator-tui
    #[arg(long, value_name = "PATH", conflicts_with_all = ["review_diff", "review_last"])]
    pub review_file: Option<PathBuf>,
    /// Ask for a review of a diff of the repository $HC_TERMINAL_ID works in, delivered to
    /// it: the uncommitted changes, or the scope given after it
    #[arg(long, conflicts_with = "review_last")]
    pub review_diff: bool,
    /// The diff since this ref
    #[arg(
        long,
        value_name = "REF",
        requires = "review_diff",
        group = "diff_scope"
    )]
    pub base: Option<String>,
    /// The diff of this commit
    #[arg(
        long,
        value_name = "SHA",
        requires = "review_diff",
        group = "diff_scope"
    )]
    pub commit: Option<String>,
    /// The diff of this pull request
    #[arg(long, value_name = "N", requires = "review_diff", group = "diff_scope")]
    pub pr: Option<u64>,
    /// The staged changes
    #[arg(long, requires = "review_diff", group = "diff_scope")]
    pub staged: bool,
    /// The unstaged changes
    #[arg(long, requires = "review_diff", group = "diff_scope")]
    pub unstaged: bool,
    /// Ask for a review of the last turn of the agent in $HC_TERMINAL_ID
    #[arg(long)]
    pub review_last: bool,
    /// The transcript of that agent's session
    #[arg(long, value_name = "TRANSCRIPT", requires = "review_last")]
    pub session: Option<String>,
}

impl ReviewFlags {
    /// The review request and the position of the flag that asked for it.
    pub fn request(
        &self,
        matches: &ArgMatches,
        context: &Context,
    ) -> Result<Option<(usize, ReviewRequest)>> {
        let at = |id: &str| positions(matches, id).first().copied().unwrap_or(0);
        let request = if let Some(path) = &self.review_file {
            let review = ReviewRequest::File {
                path: context.absolute(path).display().to_string(),
                terminal: None,
            };
            (at("review_file"), review)
        } else if self.review_diff {
            if context.terminal.is_none() {
                bail!(
                    "--review-diff needs $HC_TERMINAL_ID: the review reads that agent's repository"
                );
            }
            let review = ReviewRequest::Diff {
                repo: Some(context.cwd.display().to_string()),
                base: self.base.clone(),
                commit: self.commit.clone(),
                pr: self.pr,
                staged: self.staged,
                unstaged: self.unstaged,
                uncommitted: self.base.is_none()
                    && self.commit.is_none()
                    && self.pr.is_none()
                    && !self.staged
                    && !self.unstaged,
                terminal: context.terminal.clone(),
            };
            (at("review_diff"), review)
        } else if self.review_last {
            let terminal = context
                .terminal
                .clone()
                .ok_or_else(|| anyhow!("--review-last needs $HC_TERMINAL_ID"))?;
            let session = self.session.as_ref().map(|session| {
                let path = Path::new(session);
                if path.is_relative() && context.absolute(path).exists() {
                    context.absolute(path).display().to_string()
                } else {
                    session.clone()
                }
            });
            (at("review_last"), ReviewRequest::Last { terminal, session })
        } else {
            return Ok(None);
        };
        request.1.validate().map_err(|err| anyhow!(err))?;
        Ok(Some(request))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Debug, Parser)]
    struct Probe {
        #[arg(long)]
        question: Vec<String>,
        #[command(flatten)]
        details: QuestionDetails,
        #[command(flatten)]
        review: ReviewFlags,
    }

    #[derive(Debug, Parser)]
    struct AnswerProbe {
        #[command(flatten)]
        flags: AnswerFlags,
    }

    fn parse<T: Parser>(args: &[&str]) -> Result<(T, ArgMatches), clap::Error> {
        let matches = T::command()
            .try_get_matches_from(std::iter::once("probe").chain(args.iter().copied()))?;
        Ok((T::from_arg_matches(&matches)?, matches))
    }

    fn probe_questions(args: &[&str]) -> Result<Vec<Question>> {
        let (probe, matches) = parse::<Probe>(args)?;
        Ok(questions(
            &matches,
            "question",
            "question",
            &probe.question,
            &probe.details,
        )?
        .into_iter()
        .map(|(_, question)| question)
        .collect())
    }

    #[test]
    fn details_go_to_the_question_before_them() {
        let questions = probe_questions(&[
            "--question",
            "Roll back?",
            "--choice",
            "Roll back",
            "--choice",
            "Wait",
            "--recommended",
            "Roll back",
            "--question",
            "Who?",
            "--multi",
            "--choice",
            "a",
            "--context",
            "ctx",
            "--choice",
            "b",
        ])
        .unwrap();
        assert_eq!(questions.len(), 2);
        assert_eq!(questions[0].choices, ["Roll back", "Wait"]);
        assert_eq!(questions[0].recommended.as_deref(), Some("Roll back"));
        assert!(!questions[0].multi);
        assert_eq!(questions[0].context, None);
        assert_eq!(questions[1].choices, ["a", "b"]);
        assert!(questions[1].multi);
        assert_eq!(questions[1].context.as_deref(), Some("ctx"));
    }

    #[test]
    fn multi_applies_to_each_question_it_follows() {
        let questions = probe_questions(&[
            "--question",
            "A",
            "--multi",
            "--question",
            "B",
            "--question",
            "C",
            "--multi",
        ])
        .unwrap();
        let multi: Vec<bool> = questions.iter().map(|question| question.multi).collect();
        assert_eq!(multi, [true, false, true]);
    }

    #[test]
    fn details_need_a_question_before_them() {
        let err = probe_questions(&["--choice", "a", "--question", "q"]).unwrap_err();
        assert_eq!(err.to_string(), "--choice must follow a --question");
        let err =
            probe_questions(&["--question", "q", "--context", "a", "--context", "b"]).unwrap_err();
        assert_eq!(
            err.to_string(),
            "--context is given twice for one --question"
        );
    }

    #[test]
    fn answers_group_by_question() {
        let (probe, matches) = parse::<AnswerProbe>(&[
            "--question",
            "q1",
            "--choice",
            "Roll back",
            "--note",
            "after 5pm",
            "--question",
            "q2",
            "--other",
            "free",
        ])
        .unwrap();
        let answers = answers(&matches, &probe.flags).unwrap();
        assert_eq!(answers[0].selected, ["Roll back"]);
        assert_eq!(answers[0].note.as_deref(), Some("after 5pm"));
        assert_eq!(answers[1].selected, Vec::<String>::new());
        assert_eq!(answers[1].other.as_deref(), Some("free"));
        assert_eq!(answers[1].note, None);
    }

    fn context() -> Context {
        Context {
            terminal: Some("t12".into()),
            cwd: PathBuf::from("/work/repo"),
        }
    }

    fn review(args: &[&str], context: &Context) -> Result<Option<ReviewRequest>> {
        let (probe, matches) = parse::<Probe>(args)?;
        Ok(probe
            .review
            .request(&matches, context)?
            .map(|(_, review)| review))
    }

    #[test]
    fn review_diff_fills_repo_and_terminal() {
        assert_eq!(
            review(&["--review-diff", "--base", "main"], &context()).unwrap(),
            Some(ReviewRequest::Diff {
                repo: Some("/work/repo".into()),
                base: Some("main".into()),
                commit: None,
                pr: None,
                staged: false,
                unstaged: false,
                uncommitted: false,
                terminal: Some("t12".into()),
            })
        );
        match review(&["--review-diff"], &context()).unwrap() {
            Some(ReviewRequest::Diff {
                uncommitted, base, ..
            }) => assert!(uncommitted && base.is_none()),
            other => panic!("{other:?}"),
        }
        assert!(review(&["--base", "main"], &context()).is_err());
        let no_terminal = Context {
            terminal: None,
            ..context()
        };
        assert!(review(&["--review-diff"], &no_terminal).is_err());
        assert!(
            review(
                &["--review-diff", "--base", "main", "--pr", "3"],
                &context()
            )
            .is_err()
        );
    }

    #[test]
    fn review_file_is_absolute_and_review_last_needs_a_terminal() {
        assert_eq!(
            review(&["--review-file", "plan.md"], &context()).unwrap(),
            Some(ReviewRequest::File {
                path: Path::new("/work/repo")
                    .join("plan.md")
                    .display()
                    .to_string(),
                terminal: None,
            })
        );
        assert_eq!(
            review(&["--review-last"], &context()).unwrap(),
            Some(ReviewRequest::Last {
                terminal: "t12".into(),
                session: None,
            })
        );
        let no_terminal = Context {
            terminal: None,
            ..context()
        };
        assert!(review(&["--review-last"], &no_terminal).is_err());
        assert!(review(&["--review-file", "a", "--review-last"], &context()).is_err());
    }
}
