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
    /// The gateway people sign in through and Sonos reaches this server by (`https://…`).
    pub gateway: String,
    /// MusicBrainz contact (an email or URL) for the User-Agent; the project URL if unset.
    pub musicbrainz_contact: Option<String>,
    /// The file the settings came from, if there was one.
    pub file: Option<PathBuf>,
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
    gateway: Option<String>,
}

/// The gateway, unless the settings name another.
const GATEWAY: &str = "https://gateway.441khz.net";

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
        let gateway = env("KHZ_GATEWAY_URL")
            .or(f.gateway)
            .unwrap_or_else(|| GATEWAY.into());
        let gateway = gateway.trim().trim_end_matches('/');
        let gateway = match gateway.split_once("://") {
            Some(("https" | "wss", host)) => format!("https://{host}"),
            Some(("http" | "ws", host)) => format!("http://{host}"),
            _ => bail!("gateway is an address like {GATEWAY}"),
        };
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
            gateway = "wss://g/"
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
        assert_eq!(c.gateway, "https://g");
    }

    #[test]
    fn mistakes_are_caught() {
        assert!(build("libary = \"/x\"", &[]).is_err(), "a misspelled key");
        assert!(build("gateway = \"g\"", &[]).is_err(), "no scheme");
        let none = build("", &[]).unwrap();
        assert_eq!(none.gateway, GATEWAY);
        assert_eq!(none.listen, "0.0.0.0:4410");
    }
}
