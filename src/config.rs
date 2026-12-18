use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::cli::Cli;

const DEFAULT_SERVER: &str = "https://hosted.mender.io";

#[derive(Clone, Debug)]
pub struct RuntimeConfig {
    pub server: String,
    pub token: Option<String>,
    /// Whether the token comes from a previous login, so that a new one replaces it.
    pub token_is_saved: bool,
    pub token_path: PathBuf,
    pub skip_verify: bool,
    pub login_username: Option<String>,
    pub login_password: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct FileConfig {
    pub server: Option<String>,
    pub username: Option<String>,
    pub password: Option<String>,
    #[serde(alias = "token-value")]
    pub token_value: Option<String>,
}

impl RuntimeConfig {
    pub fn resolve(cli: &Cli) -> Result<Self> {
        if cli.token_value.is_some() && cli.token.is_some() {
            bail!("--token-value and --token cannot be used together");
        }

        let file_config = load_file_config()?.unwrap_or_default();
        let server = cli
            .server
            .clone()
            .or_else(|| env::var("MENDER_SERVER").ok())
            .or(file_config.server)
            .unwrap_or_else(|| DEFAULT_SERVER.to_owned());
        let server = normalize_server(&server)?;

        let token_path = cli
            .token
            .clone()
            .unwrap_or_else(|| default_token_path(&server));
        let given_token = if cli.token.is_some() {
            None
        } else {
            cli.token_value
                .clone()
                .or_else(|| env::var("MENDER_TOKEN").ok())
                .or(file_config.token_value)
        };
        let token_is_saved = cli.token.is_none() && given_token.is_none();
        let token = given_token.or_else(|| read_token(&token_path).ok());
        let login_username = env::var("MENDER_USERNAME").ok().or(file_config.username);
        let login_password = env::var("MENDER_PASSWORD").ok().or(file_config.password);

        Ok(Self {
            server,
            token,
            token_is_saved,
            token_path,
            skip_verify: cli.skip_verify,
            login_username,
            login_password,
        })
    }

    pub fn require_token(&self) -> Result<&str> {
        self.token
            .as_deref()
            .filter(|token| !token.is_empty())
            .with_context(|| {
                format!(
                    "no token is available for {}; run `menderctl login` or use --token-value",
                    self.server
                )
            })
    }
}

/// Tokens are stored per server so that one is never sent to another server.
pub fn default_token_path(server: &str) -> PathBuf {
    let file_name: String = url::form_urlencoded::byte_serialize(server.as_bytes()).collect();
    dirs::cache_dir()
        .or_else(|| dirs::home_dir().map(|home| home.join(".cache")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("mender")
        .join("tokens")
        .join(file_name)
}

pub fn save_token(path: &Path, token: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    write_private(path, token)
        .with_context(|| format!("failed to write the token to {}", path.display()))
}

/// Write a file that other users can never read, not even while it is written.
fn write_private(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    // The creation mode does not apply to a file that already exists.
    #[cfg(unix)]
    file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    file.write_all(contents)
}

fn read_token(path: &Path) -> Result<String> {
    let token =
        fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?;
    Ok(token.trim().to_owned())
}

fn load_file_config() -> Result<Option<FileConfig>> {
    let home = dirs::home_dir();
    let candidates = config_candidates(home.as_deref());

    let Some(path) = candidates.into_iter().find(|path| path.is_file()) else {
        return Ok(None);
    };
    let contents =
        fs::read_to_string(&path).with_context(|| format!("failed to read {}", path.display()))?;
    let config = serde_json::from_str(&contents)
        .with_context(|| format!("invalid JSON configuration in {}", path.display()))?;
    Ok(Some(config))
}

fn config_candidates(home: Option<&Path>) -> Vec<PathBuf> {
    let mut candidates = vec![
        PathBuf::from(".menderctlrc"),
        PathBuf::from(".mender-clirc"),
    ];
    if let Some(home) = home {
        candidates.push(home.join(".menderctlrc"));
        candidates.push(home.join(".mender-clirc"));
    }
    candidates.push(PathBuf::from("/etc/menderctl/.menderctlrc"));
    candidates.push(PathBuf::from("/etc/mender/.mender-clirc"));
    candidates
}

fn normalize_server(server: &str) -> Result<String> {
    let server = if server.contains("://") {
        server.to_owned()
    } else {
        format!("https://{server}")
    };
    let parsed = url::Url::parse(&server).context("invalid server URL")?;
    if !matches!(parsed.scheme(), "http" | "https") {
        bail!("the server must use HTTP or HTTPS");
    }
    Ok(server.trim_end_matches('/').to_owned())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use clap::Parser;

    use super::{RuntimeConfig, config_candidates, normalize_server};
    use crate::cli::Cli;

    fn token_path(args: &[&str]) -> std::path::PathBuf {
        let cli = Cli::parse_from([&["menderctl"], args].concat());
        RuntimeConfig::resolve(&cli).unwrap().token_path
    }

    #[test]
    fn each_server_has_its_own_stored_token() {
        let one = token_path(&["--server", "https://one.example"]);
        let two = token_path(&["--server", "https://two.example"]);
        assert_ne!(one, two);
        assert_eq!(one, token_path(&["--server", "one.example/"]));
    }

    #[test]
    fn an_explicit_token_file_is_used_for_any_server() {
        let path = token_path(&["--server", "https://one.example", "--token", "my-token"]);
        assert_eq!(path, Path::new("my-token"));
    }

    #[cfg(unix)]
    #[test]
    fn saved_tokens_are_private_even_when_the_file_already_exists() {
        use std::os::unix::fs::PermissionsExt;
        let path = std::env::temp_dir().join(format!("menderctl-{}", uuid::Uuid::new_v4()));
        for _ in 0..2 {
            super::save_token(&path, b"token").unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), b"token");
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
            std::fs::set_permissions(&path, PermissionsExt::from_mode(0o644)).unwrap();
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn adds_https_when_the_scheme_is_missing() {
        assert_eq!(
            normalize_server("hosted.mender.io/").unwrap(),
            "https://hosted.mender.io"
        );
    }

    #[test]
    fn rejects_non_http_schemes() {
        assert!(normalize_server("file:///tmp/mender").is_err());
    }

    #[test]
    fn supports_legacy_configuration_during_migration() {
        let candidates = config_candidates(Some(Path::new("/home/alice")));
        assert!(candidates.contains(&Path::new("/home/alice/.menderctlrc").to_path_buf()));
        assert!(candidates.contains(&Path::new("/home/alice/.mender-clirc").to_path_buf()));
    }
}
