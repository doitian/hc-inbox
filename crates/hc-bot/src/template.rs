//! hc templates: `~/.config/herdr-core/templates/<name>.md`, a frontmatter with `name`, `description` and `command`,
//! then the instructions.

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use hc_inbox_proto::endpoint;

#[derive(Debug, PartialEq, Eq)]
pub struct Template {
    pub command: Vec<String>,
    pub instructions: String,
}

/// A name in hc's templates folder, or a path to a template file.
pub fn path(template: &str) -> Result<PathBuf> {
    if template.contains('/') || template.ends_with(".md") {
        return Ok(PathBuf::from(template));
    }
    let config = match std::env::var_os("XDG_CONFIG_HOME").filter(|dir| !dir.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => endpoint::home()?.join(".config"),
    };
    Ok(config
        .join("herdr-core/templates")
        .join(format!("{template}.md")))
}

pub fn load(template: &str) -> Result<Template> {
    let path = path(template)?;
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("reading template {}", path.display()))?;
    parse(&text).with_context(|| format!("in template {}", path.display()))
}

pub fn parse(text: &str) -> Result<Template> {
    let mut lines = text.lines();
    if lines.next().map(str::trim_end) != Some("---") {
        bail!("no frontmatter (start the file with ---)");
    }
    let mut command = None;
    let mut closed = false;
    for line in lines.by_ref() {
        if line.trim_end() == "---" {
            closed = true;
            break;
        }
        if let Some((key, value)) = line.split_once(':')
            && key.trim() == "command"
        {
            command = Some(unquote(value.trim()));
        }
    }
    if !closed {
        bail!("frontmatter never closes (---)");
    }
    let Some(command) = command.filter(|command| !command.is_empty()) else {
        bail!("no command");
    };
    let command = shell_words::split(&command)
        .with_context(|| format!("cannot split the command {command:?}"))?;
    let instructions = lines.collect::<Vec<_>>().join("\n");
    Ok(Template {
        command,
        instructions: format!("{}\n", instructions.trim()),
    })
}

fn unquote(value: &str) -> String {
    for quote in ['"', '\''] {
        if let Some(inner) = value
            .strip_prefix(quote)
            .and_then(|rest| rest.strip_suffix(quote))
        {
            return inner.to_owned();
        }
    }
    value.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_command_and_instructions() {
        let template = parse(
            "---\nname: reviewer\ndescription: Reviews: carefully\ncommand: claude --model 'opus 5' --permission-mode auto\n---\n\nReview the change.\nReport findings.\n",
        )
        .unwrap();
        assert_eq!(
            template,
            Template {
                command: ["claude", "--model", "opus 5", "--permission-mode", "auto"]
                    .map(String::from)
                    .to_vec(),
                instructions: "Review the change.\nReport findings.\n".into(),
            }
        );
    }

    #[test]
    fn a_quoted_command_is_unquoted_first() {
        let template = parse("---\ncommand: \"pi --thinking high\"\n---\nGo.").unwrap();
        assert_eq!(template.command, ["pi", "--thinking", "high"]);
    }

    #[test]
    fn refuses_files_hc_would_refuse() {
        for text in ["Review.", "---\ncommand: x\n", "---\nname: x\n---\nGo."] {
            assert!(parse(text).is_err(), "{text:?} should be refused");
        }
    }
}
