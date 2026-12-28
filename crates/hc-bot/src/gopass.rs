//! Reads environment variables for a bot from `gopass`.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, anyhow, bail};

use crate::bot::GopassEnv;

/// A path to `gopass`, for a caller such as a service whose `PATH` lacks it.
pub const GOPASS_ENV: &str = "HC_INBOX_GOPASS";

pub struct Gopass {
    program: OsString,
}

impl Gopass {
    pub fn from_env() -> Self {
        let program = std::env::var_os(GOPASS_ENV)
            .filter(|path| !path.is_empty())
            .unwrap_or_else(|| "gopass".into());
        Gopass { program }
    }

    pub fn read_env(&self, spec: &GopassEnv) -> Result<BTreeMap<String, String>> {
        let output = Command::new(&self.program)
            .args([
                "show",
                "--unsafe",
                "--noparsing",
                "--nofuzzysearch",
                "--nosync",
                "--",
                &spec.entry,
            ])
            .stdin(Stdio::null())
            .output()
            .map_err(|err| {
                anyhow!(
                    "cannot run {}: {err}; install gopass or set {GOPASS_ENV} to its path",
                    Path::new(&self.program).display()
                )
            })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = stderr.trim();
            if detail.is_empty() {
                bail!("gopass show {:?} failed: {}", spec.entry, output.status);
            }
            bail!("gopass show {:?}: {detail}", spec.entry);
        }
        let stdout = String::from_utf8(output.stdout)
            .with_context(|| format!("gopass entry {:?} is not valid UTF-8", spec.entry))?;
        parse_entry(&stdout, spec)
    }
}

pub fn parse_entry(text: &str, spec: &GopassEnv) -> Result<BTreeMap<String, String>> {
    let mut lines = text.split('\n');
    let password = lines.next().unwrap_or("").trim_end_matches('\r');

    let mut fields = BTreeMap::new();
    let mut in_yaml = false;
    for raw in lines {
        let line = raw.trim_end_matches('\r');
        let trimmed = line.trim();
        if trimmed == "---" {
            in_yaml = true;
            continue;
        }
        if trimmed.is_empty() || trimmed == "..." || trimmed.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = line.split_once(':') {
            let key = key.trim();
            if key.is_empty() {
                continue;
            }
            let value = value.trim();
            let value = if in_yaml {
                unquote_yaml(value)
            } else {
                value.to_owned()
            };
            fields.entry(key.to_owned()).or_insert(value);
        }
    }

    let mut env = BTreeMap::new();
    if let Some(var) = &spec.password {
        if password.is_empty() {
            bail!("gopass entry {:?} has an empty password", spec.entry);
        }
        env.insert(var.clone(), password.to_owned());
    }
    for (field, var) in &spec.map {
        let value = fields
            .get(field)
            .with_context(|| format!("gopass entry {:?} has no field {field:?}", spec.entry))?;
        env.insert(var.clone(), value.clone());
    }
    Ok(env)
}

fn unquote_yaml(value: &str) -> String {
    if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
        serde_json::from_str::<String>(value)
            .unwrap_or_else(|_| value[1..value.len() - 1].to_owned())
    } else if value.len() >= 2 && value.starts_with('\'') && value.ends_with('\'') {
        value[1..value.len() - 1].replace("''", "'")
    } else {
        value.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(entry: &str, password: Option<&str>, map: &[(&str, &str)]) -> GopassEnv {
        GopassEnv {
            entry: entry.into(),
            password: password.map(str::to_owned),
            map: map
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
        }
    }

    #[test]
    fn parses_password_and_mapped_kv_fields_only() {
        let text =
            "s3cr3t pass\nusername: alice\napi_url: https://example.com:8443/v1\nignored: nope\n";
        let env = parse_entry(
            text,
            &spec(
                "bots/api",
                Some("API_KEY"),
                &[("username", "API_USER"), ("api_url", "API_URL")],
            ),
        )
        .unwrap();
        assert_eq!(
            env,
            BTreeMap::from([
                ("API_KEY".into(), "s3cr3t pass".into()),
                ("API_URL".into(), "https://example.com:8443/v1".into()),
                ("API_USER".into(), "alice".into()),
            ])
        );
    }

    #[test]
    fn parses_yaml_section_and_crlf_line_endings() {
        let text =
            "pw-value\r\n---\r\n# comment\r\ntoken: \"a:b\\\"c\"\r\nnote: 'it''s ok'\r\n...\r\n";
        let env = parse_entry(
            text,
            &spec(
                "bots/yaml",
                Some("PASS"),
                &[("token", "TOKEN"), ("note", "NOTE")],
            ),
        )
        .unwrap();
        assert_eq!(env["PASS"], "pw-value");
        assert_eq!(env["TOKEN"], "a:b\"c");
        assert_eq!(env["NOTE"], "it's ok");
    }

    #[test]
    fn map_only_entry_allows_empty_first_line() {
        let text = "\nuser: bob\n";
        let env = parse_entry(text, &spec("bots/kv", None, &[("user", "BOT_USER")])).unwrap();
        assert_eq!(env, BTreeMap::from([("BOT_USER".into(), "bob".into())]));
    }

    #[test]
    fn refuses_missing_field_or_empty_password() {
        let err = parse_entry(
            "secret\nuser: alice\n",
            &spec("bots/api", None, &[("token", "API_TOKEN")]),
        )
        .unwrap_err();
        assert!(err.to_string().contains("has no field \"token\""), "{err}");

        let err =
            parse_entry("\nuser: alice\n", &spec("bots/api", Some("API_KEY"), &[])).unwrap_err();
        assert!(err.to_string().contains("empty password"), "{err}");
    }
}
