use std::env;
use std::fmt;
use std::path::{Path, PathBuf};

/// Overrides the local socket for the server and its clients: a Unix socket's path, or on
/// Windows a named pipe's, `\\.\pipe\<name>`.
pub const SOCKET_ENV: &str = "HC_INBOX_SOCKET";
/// Points clients at the server's TCP listener, as `http://host:port`.
pub const URL_ENV: &str = "HC_INBOX_URL";
/// The bearer token for TCP.
pub const TOKEN_ENV: &str = "HC_INBOX_TOKEN";

const APP: &str = "hc-inbox";

#[derive(Clone, PartialEq, Eq)]
pub enum Endpoint {
    /// The server's local socket: a Unix socket, or on Windows a named pipe.
    Local(PathBuf),
    Tcp {
        /// `host:port`.
        authority: String,
        token: Option<String>,
    },
    /// The server of another machine, reached by running `hc-inbox-cli api` there with
    /// `hc exec --on`.
    Machine {
        /// The local `hc`.
        hc: PathBuf,
        name: String,
    },
}

impl fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Endpoint::Local(path) => f.debug_tuple("Local").field(path).finish(),
            Endpoint::Tcp { authority, token } => f
                .debug_struct("Tcp")
                .field("authority", authority)
                .field("token", &token.as_ref().map(|_| "…"))
                .finish(),
            Endpoint::Machine { hc, name } => f
                .debug_struct("Machine")
                .field("hc", hc)
                .field("name", name)
                .finish(),
        }
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Endpoint::Local(path) if cfg!(windows) => write!(f, "{}", path.display()),
            Endpoint::Local(path) => write!(f, "unix:{}", path.display()),
            Endpoint::Tcp { authority, .. } => write!(f, "http://{authority}"),
            Endpoint::Machine { name, .. } => write!(f, "machine {name}"),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum EndpointError {
    #[error("{URL_ENV} must look like http://host:port, got {0:?}")]
    BadUrl(String),
    #[error("cannot find the home folder: {}", if cfg!(windows) { "neither HOME nor USERPROFILE is set" } else { "HOME is not set" })]
    NoHome,
}

impl Endpoint {
    /// `$HC_INBOX_URL` (with `$HC_INBOX_TOKEN`), else `$HC_INBOX_SOCKET`, else the default socket.
    pub fn from_env() -> Result<Self, EndpointError> {
        if let Some(url) = env_value(URL_ENV) {
            return Self::from_url(&url, env_value(TOKEN_ENV));
        }
        Ok(Endpoint::Local(socket_path()?))
    }

    pub fn from_url(url: &str, token: Option<String>) -> Result<Self, EndpointError> {
        let authority = url
            .strip_prefix("http://")
            .map(|rest| rest.trim_end_matches('/'))
            .filter(|rest| !rest.is_empty() && !rest.contains('/'))
            .ok_or_else(|| EndpointError::BadUrl(url.to_string()))?;
        Ok(Endpoint::Tcp {
            authority: authority.to_string(),
            token,
        })
    }
}

/// `$HC_INBOX_SOCKET`, else [`default_socket_path`].
pub fn socket_path() -> Result<PathBuf, EndpointError> {
    match env_value(SOCKET_ENV) {
        Some(path) => Ok(PathBuf::from(path)),
        None => default_socket_path(),
    }
}

/// `$XDG_RUNTIME_DIR/hc-inbox/server.sock`, else `~/Library/Caches/hc-inbox/server.sock` on
/// macOS and `$XDG_CACHE_HOME/hc-inbox/server.sock` (or `~/.cache/…`) elsewhere. On Windows it
/// is the named pipe `\\.\pipe\hc-inbox-$USERNAME`: pipes share one namespace for all users.
pub fn default_socket_path() -> Result<PathBuf, EndpointError> {
    if cfg!(windows) {
        let name = match env_value("USERNAME") {
            Some(user) => format!("{APP}-{user}"),
            None => APP.to_string(),
        };
        return Ok(PathBuf::from(format!("{PIPE_PREFIX}{name}")));
    }
    let dir = match env_value("XDG_RUNTIME_DIR") {
        Some(dir) => PathBuf::from(dir),
        None if cfg!(target_os = "macos") => home()?.join("Library/Caches"),
        None => cache_home()?,
    };
    Ok(dir.join(APP).join("server.sock"))
}

/// `$XDG_CONFIG_HOME/hc-inbox`, else `~/.config/hc-inbox`.
pub fn config_dir() -> Result<PathBuf, EndpointError> {
    let base = match env_value("XDG_CONFIG_HOME") {
        Some(dir) => PathBuf::from(dir),
        None => home()?.join(".config"),
    };
    Ok(base.join(APP))
}

/// `$XDG_STATE_HOME/hc-inbox`, else `%LOCALAPPDATA%\hc-inbox` on Windows and
/// `~/.local/state/hc-inbox` elsewhere.
pub fn state_dir() -> Result<PathBuf, EndpointError> {
    let base = match env_value("XDG_STATE_HOME") {
        Some(dir) => PathBuf::from(dir),
        None => match env_value("LOCALAPPDATA").filter(|_| cfg!(windows)) {
            Some(dir) => PathBuf::from(dir),
            None => home()?.join(".local/state"),
        },
    };
    Ok(base.join(APP))
}

fn cache_home() -> Result<PathBuf, EndpointError> {
    match env_value("XDG_CACHE_HOME") {
        Some(dir) => Ok(PathBuf::from(dir)),
        None => Ok(home()?.join(".cache")),
    }
}

/// `$HOME`, else on Windows `%USERPROFILE%`.
pub fn home() -> Result<PathBuf, EndpointError> {
    env_value("HOME")
        .or_else(|| env_value("USERPROFILE").filter(|_| cfg!(windows)))
        .map(PathBuf::from)
        .ok_or(EndpointError::NoHome)
}

/// What a named pipe's path starts with.
pub const PIPE_PREFIX: &str = r"\\.\pipe\";

/// Whether `path` names a named pipe, `\\.\pipe\<name>` with no `\` or `/` in the name, the only local
/// socket Windows has.
pub fn is_pipe_path(path: &Path) -> bool {
    path.to_str().is_some_and(|path| {
        path.get(..PIPE_PREFIX.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(PIPE_PREFIX))
            && path.len() > PIPE_PREFIX.len()
            && !path[PIPE_PREFIX.len()..].contains(['\\', '/'])
    })
}

fn env_value(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_url_takes_host_and_port() {
        let endpoint = Endpoint::from_url("http://127.0.0.1:7317/", Some("t".into())).unwrap();
        assert_eq!(
            endpoint,
            Endpoint::Tcp {
                authority: "127.0.0.1:7317".into(),
                token: Some("t".into())
            }
        );
        assert!(Endpoint::from_url("https://127.0.0.1:7317", None).is_err());
        assert!(Endpoint::from_url("http://127.0.0.1:7317/v1", None).is_err());
        assert!(Endpoint::from_url("http://", None).is_err());
    }

    #[test]
    fn pipe_paths() {
        assert!(is_pipe_path(Path::new(r"\\.\pipe\hc-inbox-me")));
        assert!(is_pipe_path(Path::new(r"\\.\PIPE\hc-inbox")));
        assert!(!is_pipe_path(Path::new(r"\\.\pipe\")));
        assert!(!is_pipe_path(Path::new(r"\\.\pipe\a\b")));
        assert!(!is_pipe_path(Path::new(r"\\.\pipe\a/b")));
        assert!(!is_pipe_path(Path::new(r"C:\Users\me\server.sock")));
        assert!(!is_pipe_path(Path::new(
            "/run/user/1000/hc-inbox/server.sock"
        )));
    }

    #[test]
    fn debug_hides_the_token() {
        let endpoint = Endpoint::from_url("http://127.0.0.1:1", Some("secret".into())).unwrap();
        assert!(!format!("{endpoint:?}").contains("secret"));
    }
}
