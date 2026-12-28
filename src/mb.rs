//! MusicBrainz web service client: polite rate limiting, backoff on 503, and a SQLite
//! cache of every response so re-runs and tuning cost no requests.

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;
use std::time::{Duration, Instant};

const DEFAULT_BASE: &str = "https://musicbrainz.org/ws/2/";
const SPACING: Duration = Duration::from_millis(1500);
/// MusicBrainz answers 503 when it is busy overall ("x-ratelimit-zone: global"), not
/// only when we are too fast; it says how long to wait in Retry-After.
const MAX_TRIES: u32 = 12;

pub struct Mb {
    agent: ureq::Agent,
    /// `KHZ_MB_URL` (e.g. a local MusicBrainz mirror), default musicbrainz.org.
    base: String,
    last: Option<Instant>,
    pub requests: usize,
    pub cache_hits: usize,
    pub throttled: usize,
    /// Read the cache only; anything not cached is treated as missing (web page views).
    offline: bool,
}

impl Mb {
    pub fn new() -> Mb {
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(30)))
            .http_status_as_error(false)
            .user_agent(concat!("441khz/", env!("CARGO_PKG_VERSION"), " (self-hosted music library)"))
            .build()
            .into();
        let base = std::env::var("KHZ_MB_URL").unwrap_or_else(|_| DEFAULT_BASE.into());
        let base = if base.ends_with('/') { base } else { format!("{base}/") };
        Mb { agent, base, last: None, requests: 0, cache_hits: 0, throttled: 0, offline: false }
    }

    /// A client that never touches the network: cached responses or nothing.
    pub fn offline() -> Mb {
        Mb { offline: true, ..Mb::new() }
    }

    /// GET `path` (relative to /ws/2/, JSON is requested automatically). Returns `None`
    /// for 404. Cached responses are returned without touching the network.
    pub fn get(&mut self, conn: &Connection, path: &str) -> Result<Option<Value>> {
        let sep = if path.contains('?') { '&' } else { '?' };
        let url = format!("{}{path}{sep}fmt=json", self.base);
        let cached: Option<(i64, Option<String>)> = conn
            .query_row("SELECT status, body FROM mb_cache WHERE url = ?", [&url], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        if let Some((status, body)) = cached {
            self.cache_hits += 1;
            return parse(status, body.as_deref(), &url);
        }
        if self.offline {
            return Ok(None);
        }
        let (status, body) = self.fetch(&url)?;
        if !matches!(status, 200 | 400 | 404) {
            bail!("GET {url}: HTTP {status}"); // transient server trouble: don't cache
        }
        conn.execute(
            "INSERT OR REPLACE INTO mb_cache (url, status, body) VALUES (?, ?, ?)",
            params![url, status, body],
        )?;
        parse(status, Some(&body), &url)
    }

    fn fetch(&mut self, url: &str) -> Result<(i64, String)> {
        for attempt in 0..MAX_TRIES {
            if let Some(last) = self.last {
                let since = last.elapsed();
                if since < SPACING {
                    std::thread::sleep(SPACING - since);
                }
            }
            self.last = Some(Instant::now());
            self.requests += 1;
            let mut resp = match self.agent.get(url).call() {
                Ok(r) => r,
                Err(e) if attempt + 1 < MAX_TRIES => {
                    eprintln!("  musicbrainz: {e}; retrying");
                    std::thread::sleep(Duration::from_secs(2u64.pow(attempt)));
                    continue;
                }
                Err(e) => return Err(e).with_context(|| format!("GET {url}")),
            };
            let status = resp.status().as_u16() as i64;
            if status == 503 || status == 429 {
                self.throttled += 1;
                let wait = resp
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    .unwrap_or(1)
                    .clamp(1, 60);
                std::thread::sleep(Duration::from_secs(wait));
                continue;
            }
            let body = resp.body_mut().read_to_string().with_context(|| format!("reading {url}"))?;
            return Ok((status, body));
        }
        bail!("GET {url}: still throttled after {MAX_TRIES} tries")
    }
}

fn parse(status: i64, body: Option<&str>, url: &str) -> Result<Option<Value>> {
    match status {
        200 => Ok(Some(serde_json::from_str(body.unwrap_or("null")).with_context(|| format!("parsing {url}"))?)),
        404 => Ok(None),
        // 400 happens for malformed TOCs; treat like "no result" but keep it visible.
        400 => {
            eprintln!("  musicbrainz: 400 for {url}");
            Ok(None)
        }
        s => bail!("GET {url}: HTTP {s}"),
    }
}
