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
}

impl Config {
    pub fn from_env() -> Config {
        let var = |k: &str, d: &str| PathBuf::from(std::env::var(k).unwrap_or_else(|_| d.into()));
        Config {
            source: var("KHZ_SOURCE", "/srv/music"),
            library: var("KHZ_LIBRARY", "/srv/music/library"),
            data: var("KHZ_DATA", "./data"),
        }
    }

    pub fn db_path(&self) -> PathBuf {
        self.data.join("441khz.db")
    }
}
