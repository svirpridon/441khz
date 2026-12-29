use std::path::PathBuf;

/// Runtime configuration, from environment variables with development defaults.
#[derive(Debug, Clone)]
pub struct Config {
    /// Existing rips. Never written to.
    pub source: PathBuf,
    /// The managed library. Must share a btrfs filesystem with `source` for reflinks.
    pub library: PathBuf,
    /// Holds the SQLite database.
    pub data: PathBuf,
    /// Where Sonos speakers fetch audio and covers from: this server's LAN address, e.g.
    /// `http://10.0.0.4:4410` (no trailing slash). Unset = no Sonos.
    pub speaker_url: Option<String>,
}

impl Config {
    pub fn from_env() -> Config {
        let var = |k: &str, d: &str| PathBuf::from(std::env::var(k).unwrap_or_else(|_| d.into()));
        Config {
            source: var("KHZ_SOURCE", "/srv/music"),
            library: var("KHZ_LIBRARY", "/srv/music/library"),
            data: var("KHZ_DATA", "./data"),
            speaker_url: std::env::var("KHZ_SPEAKER_URL")
                .ok()
                .map(|u| u.trim().trim_end_matches('/').to_string())
                .filter(|u| !u.is_empty()),
        }
    }

    pub fn db_path(&self) -> PathBuf {
        self.data.join("441khz.db")
    }
}
