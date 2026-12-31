//! Settings: a TOML file (`khz.toml`, see `khz.example.toml`), with environment variables
//! overriding it where set and non-empty, and development defaults for the rest. The file
//! is `KHZ_CONFIG`, else `khz.toml` in the data folder (`KHZ_DATA`, default `./data`).

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::path::{Path, PathBuf};

/// Runtime configuration.
#[derive(Debug, Clone)]
pub struct Config {
    /// Existing rips. Never written to.
    pub source: PathBuf,
    /// The managed library. Must share a btrfs filesystem with `source` for reflinks.
    pub library: PathBuf,
    /// Holds the SQLite database.
    pub data: PathBuf,
    /// Where the web server listens.
    pub listen: String,
    /// Where Sonos speakers fetch audio and covers from: this server's LAN address, e.g.
    /// `http://10.0.0.4:4410` (no trailing slash). Unset = no Sonos.
    pub speaker_url: Option<String>,
    /// The gateway to connect to (`wss://…`, see docs/deploy.md) and this home's key for it.
    /// Both unset = no gateway.
    pub gateway: Option<(String, String)>,
    /// MusicBrainz contact (an email or URL) for the User-Agent; the project URL if unset.
    pub musicbrainz_contact: Option<String>,
    /// Signing in through an OpenID Connect provider such as Authelia. Unset = passwords only.
    pub oidc: Option<Oidc>,
    /// The file the settings came from, if there was one.
    pub file: Option<PathBuf>,
}

/// `[oidc]`: an OpenID Connect provider (Authelia, or any other) for signing in.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Oidc {
    /// The provider's issuer URL, e.g. `https://auth.example.net`; its configuration is
    /// read from `<issuer>/.well-known/openid-configuration`.
    pub issuer: String,
    pub client_id: String,
    /// The client secret, or `client_secret_file` naming a file that holds it.
    pub client_secret: Option<String>,
    pub client_secret_file: Option<PathBuf>,
    /// What the sign-in button says.
    #[serde(default = "default_label")]
    pub label: String,
    /// The claim that becomes the 441khz user name.
    #[serde(default = "default_username_claim")]
    pub username_claim: String,
    /// The claim listing the person's groups.
    #[serde(default = "default_groups_claim")]
    pub groups_claim: String,
    /// Members of this group are admins here (checked at every sign-in); unset = admin
    /// is managed on the Users page.
    pub admin_group: Option<String>,
    /// Only members of this group may sign in; unset = anyone the provider signs in.
    pub user_group: Option<String>,
    /// Create a 441khz user the first time someone signs in; otherwise only existing
    /// users (matched by name) may.
    #[serde(default = "yes")]
    pub create_users: bool,
    /// Keep the name-and-password form beside the provider's button. With it off, signing
    /// in goes straight to the provider.
    #[serde(default = "yes")]
    pub password_login: bool,
    /// How the client secret is sent to the token endpoint: `client_secret_basic` (an
    /// Authorization header, Authelia's default) or `client_secret_post`.
    #[serde(default = "default_token_auth")]
    pub token_auth: String,
}

fn default_label() -> String {
    "Sign in with Authelia".into()
}
fn default_username_claim() -> String {
    "preferred_username".into()
}
fn default_groups_claim() -> String {
    "groups".into()
}
fn default_token_auth() -> String {
    "client_secret_basic".into()
}
fn yes() -> bool {
    true
}

impl Oidc {
    pub fn secret(&self) -> Result<String> {
        match (&self.client_secret, &self.client_secret_file) {
            (Some(s), None) => Ok(s.clone()),
            (None, Some(f)) => Ok(std::fs::read_to_string(f)
                .with_context(|| format!("reading {}", f.display()))?
                .trim()
                .to_string()),
            _ => bail!("[oidc] needs one of client_secret or client_secret_file"),
        }
    }
}

/// The file as written. Every key is optional.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    source: Option<PathBuf>,
    library: Option<PathBuf>,
    listen: Option<String>,
    speaker_url: Option<String>,
    musicbrainz_contact: Option<String>,
    gateway: Option<GatewayFile>,
    oidc: Option<Oidc>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GatewayFile {
    url: String,
    key: Option<String>,
    key_file: Option<PathBuf>,
}

/// An environment variable that's set and not blank.
fn env(k: &str) -> Option<String> {
    std::env::var(k)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

impl Config {
    /// The file (if any) with the environment on top.
    pub fn load() -> Result<Config> {
        let data = PathBuf::from(env("KHZ_DATA").unwrap_or_else(|| "./data".into()));
        let (path, required) = match env("KHZ_CONFIG") {
            Some(p) => (PathBuf::from(p), true),
            None => (data.join("khz.toml"), false),
        };
        let file = read(&path, required)?;
        let found = file.is_some().then_some(path);
        Self::build(data, file.unwrap_or_default(), found, env)
    }

    fn build(
        data: PathBuf,
        f: File,
        file: Option<PathBuf>,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<Config> {
        let gateway_file = match f.gateway {
            None => None,
            Some(g) => {
                let key = match (g.key, g.key_file) {
                    (Some(k), None) => k,
                    (None, Some(p)) => std::fs::read_to_string(&p)
                        .with_context(|| format!("reading {}", p.display()))?
                        .trim()
                        .to_string(),
                    _ => bail!("[gateway] needs one of key or key_file"),
                };
                Some((g.url, key))
            }
        };
        let gateway = match (env("KHZ_GATEWAY_URL"), env("KHZ_GATEWAY_KEY")) {
            (Some(u), Some(k)) => Some((u, k)),
            (u, k) => gateway_file.map(|(fu, fk)| (u.unwrap_or(fu), k.unwrap_or(fk))),
        }
        .map(|(u, k)| {
            (
                u.trim().trim_end_matches('/').to_string(),
                k.trim().to_string(),
            )
        })
        .filter(|(u, k)| !u.is_empty() && !k.is_empty());
        if let Some(o) = &f.oidc {
            o.secret()?;
            if !matches!(
                o.token_auth.as_str(),
                "client_secret_basic" | "client_secret_post"
            ) {
                bail!("[oidc] token_auth is client_secret_basic or client_secret_post");
            }
        }
        Ok(Config {
            source: env("KHZ_SOURCE")
                .map(PathBuf::from)
                .or(f.source)
                .unwrap_or_else(|| "/srv/music".into()),
            library: env("KHZ_LIBRARY")
                .map(PathBuf::from)
                .or(f.library)
                .unwrap_or_else(|| "/srv/music/library".into()),
            data,
            listen: env("KHZ_LISTEN")
                .or(f.listen)
                .unwrap_or_else(|| "0.0.0.0:4410".into()),
            speaker_url: env("KHZ_SPEAKER_URL")
                .or(f.speaker_url)
                .map(|u| u.trim().trim_end_matches('/').to_string())
                .filter(|u| !u.is_empty()),
            gateway,
            musicbrainz_contact: env("KHZ_MB_CONTACT").or(f.musicbrainz_contact),
            oidc: f.oidc,
            file,
        })
    }

    pub fn db_path(&self) -> PathBuf {
        self.data.join("441khz.db")
    }
}

fn read(path: &Path, required: bool) -> Result<Option<File>> {
    match std::fs::read_to_string(path) {
        Ok(s) => Ok(Some(toml::from_str(&s).with_context(|| {
            format!("reading settings from {}", path.display())
        })?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !required => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build(toml: &str, vars: &[(&str, &str)]) -> Result<Config> {
        let f: File = toml::from_str(toml)?;
        let vars: Vec<(String, String)> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Config::build("d".into(), f, None, move |k| {
            vars.iter()
                .find(|(n, _)| n == k)
                .map(|(_, v)| v.clone())
                .filter(|v| !v.is_empty())
        })
    }

    #[test]
    fn file_then_environment() {
        let c = build(
            r#"
            library = "/lib"
            listen = "127.0.0.1:1"
            speaker_url = "http://10.0.0.4:4410/"
            [gateway]
            url = "wss://g/"
            key = "home.k"
            [oidc]
            issuer = "https://auth"
            client_id = "khz"
            client_secret = "s"
            admin_group = "admins"
            "#,
            &[("KHZ_LISTEN", "0.0.0.0:2"), ("KHZ_SPEAKER_URL", "")],
        )
        .unwrap();
        assert_eq!(c.library, PathBuf::from("/lib"));
        assert_eq!(c.listen, "0.0.0.0:2", "the environment wins");
        assert_eq!(
            c.speaker_url.as_deref(),
            Some("http://10.0.0.4:4410"),
            "a blank variable doesn't"
        );
        assert_eq!(c.gateway, Some(("wss://g".into(), "home.k".into())));
        let o = c.oidc.unwrap();
        assert_eq!(o.username_claim, "preferred_username");
        assert!(o.create_users && o.password_login);
        assert_eq!(o.admin_group.as_deref(), Some("admins"));
    }

    #[test]
    fn mistakes_are_caught() {
        assert!(build("libary = \"/x\"", &[]).is_err(), "a misspelled key");
        assert!(
            build("[oidc]\nissuer = \"i\"\nclient_id = \"c\"", &[]).is_err(),
            "no secret"
        );
        let none = build("", &[]).unwrap();
        assert!(none.gateway.is_none() && none.oidc.is_none());
        assert_eq!(none.listen, "0.0.0.0:4410");
    }
}
