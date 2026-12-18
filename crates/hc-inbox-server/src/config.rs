use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use hc_inbox_proto::endpoint;
use serde::Deserialize;

/// `~/.config/hc-inbox/server.toml`. Every field is optional.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// The Unix socket. Defaults to `$HC_INBOX_SOCKET`, else the platform default.
    pub socket: Option<PathBuf>,
    /// The redb file. Defaults to `~/.local/state/hc-inbox/inbox.redb`.
    pub db: Option<PathBuf>,
    /// Also serve on TCP, with a bearer token, such as `127.0.0.1:7317`.
    pub listen: Option<SocketAddr>,
    /// The environment variable holding the TCP token. Defaults to `HC_INBOX_TOKEN`.
    pub token_env: Option<String>,
    /// A file holding the TCP token; takes precedence over `token_env`.
    pub token_file: Option<PathBuf>,
}

impl Config {
    pub fn default_path() -> Result<PathBuf> {
        Ok(endpoint::config_dir()?.join("server.toml"))
    }

    /// Loads the default file, or the defaults when it doesn't exist.
    pub fn load_default() -> Result<Self> {
        let path = Self::default_path()?;
        if !path.exists() {
            return Ok(Self::default());
        }
        Self::load(&path)
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        toml::from_str(&text).with_context(|| format!("parse {}", path.display()))
    }

    pub fn socket_path(&self) -> Result<PathBuf> {
        match &self.socket {
            Some(path) => expand_home(path),
            None => Ok(endpoint::socket_path()?),
        }
    }

    pub fn db_path(&self) -> Result<PathBuf> {
        match &self.db {
            Some(path) => expand_home(path),
            None => Ok(endpoint::state_dir()?.join("inbox.redb")),
        }
    }

    /// The TCP bearer token, from `token_file` or the `token_env` variable.
    pub fn token(&self) -> Result<Option<String>> {
        if let Some(path) = &self.token_file {
            let path = expand_home(path)?;
            let token = std::fs::read_to_string(&path)
                .with_context(|| format!("read token_file {}", path.display()))?;
            let token = token.trim();
            if token.is_empty() {
                bail!("token_file {} is empty", path.display());
            }
            return Ok(Some(token.to_string()));
        }
        let name = self.token_env.as_deref().unwrap_or(endpoint::TOKEN_ENV);
        Ok(std::env::var(name)
            .ok()
            .map(|token| token.trim().to_string())
            .filter(|token| !token.is_empty()))
    }
}

fn expand_home(path: &Path) -> Result<PathBuf> {
    match path.strip_prefix("~") {
        Ok(rest) => Ok(endpoint::home()?.join(rest)),
        Err(_) => Ok(path.to_path_buf()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_every_field() {
        let config: Config = toml::from_str(
            r#"
            socket = "/tmp/hc.sock"
            db = "/tmp/inbox.redb"
            listen = "127.0.0.1:7317"
            token_env = "MY_TOKEN"
            token_file = "/tmp/token"
            "#,
        )
        .unwrap();
        assert_eq!(config.listen, Some("127.0.0.1:7317".parse().unwrap()));
        assert_eq!(config.socket_path().unwrap(), PathBuf::from("/tmp/hc.sock"));
    }

    #[test]
    fn rejects_unknown_fields() {
        assert!(toml::from_str::<Config>("listn = \"127.0.0.1:1\"").is_err());
    }

    #[test]
    fn token_file_is_trimmed_and_must_not_be_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        std::fs::write(&path, "secret\n").unwrap();
        let config = Config {
            token_file: Some(path.clone()),
            ..Default::default()
        };
        assert_eq!(config.token().unwrap().as_deref(), Some("secret"));
        std::fs::write(&path, "\n").unwrap();
        assert!(config.token().is_err());
    }
}
