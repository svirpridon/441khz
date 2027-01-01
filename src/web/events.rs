//! The listening log: `POST /api/events` takes what a player saw (start, complete, skip,
//! restart, back, return), and `/history` shows it back. Events are raw facts per user;
//! the DJ (Phase 4) decides what they mean.

use super::auth::User;
use super::{AppError, Shared};
use axum::Json;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use minijinja::value::Serde;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::json;

pub const KINDS: &[&str] = &["start", "complete", "skip", "restart", "back", "return"];
const MAX_BATCH: usize = 500;

#[derive(Deserialize)]
pub struct Incoming {
    pub uuid: String,
    pub kind: String,
    pub track: String,
    pub position: Option<f64>,
    pub duration: Option<f64>,
    pub at: String,
    pub context: Option<String>,
    pub device: Option<String>,
    pub source: Option<String>,
}

/// Why an event can't be stored; the batch keeps the rest.
fn problem(e: &Incoming) -> Option<&'static str> {
    if e.uuid.is_empty() || e.uuid.len() > 64 {
        return Some("bad uuid");
    }
    if !KINDS.contains(&e.kind.as_str()) {
        return Some("unknown kind");
    }
    if e.track.is_empty() || e.track.len() > 1024 {
        return Some("bad track");
    }
    if !looks_like_time(&e.at) {
        return Some("bad time");
    }
    None
}

/// `2026-12-28T21:05:03.120Z` and the like: enough to sort by.
fn looks_like_time(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 19
        && b.len() <= 40
        && b[4] == b'-'
        && b[7] == b'-'
        && b[10] == b'T'
        && b[13] == b':'
        && b[..4].iter().all(u8::is_ascii_digit)
}

fn short(s: Option<String>, max: usize) -> Option<String> {
    s.map(|s| s.chars().take(max).collect())
}

/// Store a batch. Re-sent events (same uuid) are ignored, so the client can retry freely.
pub fn record(
    conn: &mut Connection,
    user: i64,
    batch: Vec<Incoming>,
) -> anyhow::Result<(usize, Vec<String>)> {
    // Immediate: it reads tracks before writing, and a read lock can't wait its turn to write.
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let mut stored = 0;
    let mut rejected = Vec::new();
    {
        let mut track =
            tx.prepare("SELECT file, start_sample, recording_id FROM track WHERE id = ?")?;
        let mut insert = tx.prepare(
            "INSERT OR IGNORE INTO event (uuid, user_id, kind, track_id, file, start_sample, recording_id,
                                          position_s, duration_s, at, device, source, context)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )?;
        for e in batch {
            if let Some(why) = problem(&e) {
                rejected.push(format!("{}: {why}", e.uuid));
                continue;
            }
            let (file, start, rec): (Option<String>, Option<i64>, Option<String>) = track
                .query_row([&e.track], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .optional()?
                .map_or((None, None, None), |(f, s, r)| (Some(f), s, r));
            let source = match e.source.as_deref() {
                Some(s @ ("web" | "sonos" | "phone")) => s.to_string(),
                _ => "web".into(),
            };
            stored += insert.execute(params![
                e.uuid,
                user,
                e.kind,
                e.track,
                file,
                start,
                rec,
                e.position.filter(|p| p.is_finite()),
                e.duration.filter(|d| d.is_finite()),
                e.at,
                short(e.device, 64),
                source,
                short(e.context, 512),
            ])?;
        }
    }
    tx.commit()?;
    Ok((stored, rejected))
}

pub async fn post(
    State(app): State<Shared>,
    user: User,
    Json(batch): Json<Vec<Incoming>>,
) -> Result<Response, AppError> {
    if batch.len() > MAX_BATCH {
        return Ok((
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(
                json!({ "ok": false, "message": format!("at most {MAX_BATCH} events at a time") }),
            ),
        )
            .into_response());
    }
    let (stored, rejected) =
        tokio::task::spawn_blocking(move || record(&mut app.db()?, user.id, batch)).await??;
    // `ok` means "forget these": rejected events would never succeed on a retry either.
    Ok(Json(json!({ "ok": true, "stored": stored, "rejected": rejected })).into_response())
}

// ---------- /history ----------

/// One time a track was played, with what happened to it.
#[derive(Serialize)]
pub(super) struct Play {
    track: String,
    title: String,
    artist: String,
    album: Option<String>,
    album_key: Option<String>,
    at: String,
    outcome: Vec<Outcome>,
    returned: bool,
    context: Option<String>,
    sonos: bool,
}

/// "played", "skipped at 0:41", …; `mood` is good / bad / "" for the badge colour.
#[derive(Serialize, Debug, PartialEq)]
struct Outcome {
    text: String,
    mood: &'static str,
}

struct Row {
    kind: String,
    track: String,
    position: Option<f64>,
    at: String,
    context: Option<String>,
    source: String,
}

fn clock(s: f64) -> String {
    let s = s.max(0.0).round() as u64;
    format!("{}:{:02}", s / 60, s % 60)
}

#[derive(Deserialize)]
pub struct HistoryQuery {
    before: Option<String>,
}

const PAGE: usize = 100;

pub async fn history(
    State(app): State<Shared>,
    user: User,
    Query(q): Query<HistoryQuery>,
) -> Result<Response, AppError> {
    let conn = app.db()?;
    let before = q
        .before
        .filter(|b| looks_like_time(b))
        .unwrap_or_else(|| "9999".into());
    let (plays, next) = plays(&conn, user.id, &before, PAGE)?;
    let ctx = minijinja::context! { section => "history", user => Serde(&user), plays => Serde(&plays), next => next };
    Ok(app.render("history.html", ctx)?.into_response())
}

/// Someone's last `limit` plays before a time, newest first, and where the next page starts.
pub(super) fn plays(
    conn: &Connection,
    user: i64,
    before: &str,
    limit: usize,
) -> anyhow::Result<(Vec<Play>, Option<String>)> {
    // Newest starts first; then everything that happened to those plays.
    let starts: Vec<String> = conn
        .prepare("SELECT at FROM event WHERE user_id = ? AND kind = 'start' AND at < ? ORDER BY at DESC LIMIT ?")?
        .query_map(params![user, before, limit as i64 + 1], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let more = starts.len() > limit;
    let oldest = starts.iter().take(limit).next_back().cloned();
    let rows: Vec<Row> = match &oldest {
        None => Vec::new(),
        Some(from) => conn
            .prepare("SELECT kind, track_id, position_s, at, context, source FROM event WHERE user_id = ? AND at >= ? AND at < ? ORDER BY at, rowid")?
            .query_map(params![user, from, before], |r| {
                Ok(Row { kind: r.get(0)?, track: r.get(1)?, position: r.get(2)?, at: r.get(3)?, context: r.get(4)?, source: r.get(5)? })
            })?
            .collect::<rusqlite::Result<_>>()?,
    };
    let mut plays = group(conn, rows)?;
    plays.reverse();
    let next = if more { oldest } else { None };
    Ok((plays, next))
}

/// Each `start` opens a play; later events for the same track attach to it. A `return`
/// (you went back to this song) marks the play it starts.
fn group(conn: &Connection, rows: Vec<Row>) -> anyhow::Result<Vec<Play>> {
    let mut meta = conn.prepare(
        "SELECT coalesce(t.title, ''), coalesce(t.artist, ''), d.album, coalesce(d.release_id, d.folder)
         FROM track t JOIN disc d ON d.folder = t.folder WHERE t.id = ?",
    )?;
    let mut plays: Vec<Play> = Vec::new();
    let mut pending_return: Option<String> = None;
    for r in rows {
        let open = plays.iter_mut().rev().take(3).find(|p| p.track == r.track);
        match r.kind.as_str() {
            "start" => {
                let (title, artist, album, album_key) = meta
                    .query_row([&r.track], |m| {
                        Ok((m.get(0)?, m.get(1)?, m.get(2)?, m.get(3)?))
                    })
                    .optional()?
                    .unwrap_or_else(|| (r.track.clone(), String::new(), None, None));
                let returned = pending_return.take().is_some_and(|t| t == r.track);
                plays.push(Play {
                    track: r.track,
                    title,
                    artist,
                    album,
                    album_key,
                    at: r.at,
                    outcome: Vec::new(),
                    returned,
                    context: r.context,
                    sonos: r.source == "sonos",
                });
            }
            "return" => pending_return = Some(r.track),
            kind => {
                let Some(p) = open else { continue };
                let at = r.position.map(clock).unwrap_or_default();
                let (text, mood) = match kind {
                    "complete" => ("played".into(), "good"),
                    "skip" => (format!("skipped at {at}"), "bad"),
                    "restart" => (format!("restarted from {at}"), "good"),
                    "back" => (format!("went back at {at}"), ""),
                    _ => (kind.into(), ""),
                };
                p.outcome.push(Outcome { text, mood });
            }
        }
    }
    Ok(plays)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(uuid: &str, kind: &str) -> Incoming {
        Incoming {
            uuid: uuid.into(),
            kind: kind.into(),
            track: "cd/diskid-x/01".into(),
            position: Some(12.5),
            duration: Some(200.0),
            at: "2026-12-28T20:00:00.000Z".into(),
            context: Some("/album/x".into()),
            device: None,
            source: None,
        }
    }

    #[test]
    fn batches_are_idempotent_and_bad_events_are_dropped() {
        let dir = std::env::temp_dir().join(format!("khz-events-test-{}", std::process::id()));
        let mut conn = crate::db::open(&dir.join("t.db")).unwrap();
        conn.execute(
            "INSERT INTO user (name, password_hash) VALUES ('a', 'x')",
            [],
        )
        .unwrap();
        let (n, bad) = record(
            &mut conn,
            1,
            vec![ev("u1", "start"), ev("u2", "skip"), ev("u3", "dance")],
        )
        .unwrap();
        assert_eq!((n, bad.len()), (2, 1));
        let (n, _) = record(&mut conn, 1, vec![ev("u1", "start"), ev("u2", "skip")]).unwrap();
        assert_eq!(n, 0);
        let mut late = ev("u4", "complete");
        late.at = "yesterday".into();
        assert_eq!(record(&mut conn, 1, vec![late]).unwrap().1.len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn plays_collect_their_outcomes() {
        let dir = std::env::temp_dir().join(format!("khz-events-group-{}", std::process::id()));
        let conn = crate::db::open(&dir.join("t.db")).unwrap();
        let row = |kind: &str, track: &str, pos: f64| Row {
            kind: kind.into(),
            track: track.into(),
            position: Some(pos),
            at: String::new(),
            context: None,
            source: "web".into(),
        };
        let plays = group(
            &conn,
            vec![
                row("start", "a", 0.0),
                row("back", "a", 4.0),
                row("return", "b", 0.0),
                row("start", "b", 0.0),
                row("skip", "b", 41.0),
            ],
        )
        .unwrap();
        assert_eq!(plays.len(), 2);
        assert_eq!(plays[0].outcome[0].text, "went back at 0:04");
        assert!(plays[1].returned);
        assert_eq!(
            plays[1].outcome[0],
            Outcome {
                text: "skipped at 0:41".into(),
                mood: "bad"
            }
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
