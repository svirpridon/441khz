//! Copies of the images waiting on Review (the cards) (covers offered, and the release covers
//! on match proposals), kept in the database while they wait. The Cover Art Archive can
//! take seconds per image, too slow to choose by; so each is fetched once in the
//! background, as it is (a cover offered is the full image that Use this saves), and
//! served from here. Until then the card links the original. Decided ones are let go.

use super::auth::User;
use super::{AppError, Shared};
use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

/// Fetches at once (the archive is slow to answer, not slow to send).
const WORKERS: usize = 4;

static RUNNING: AtomicBool = AtomicBool::new(false);

/// Every image a card shows right now.
const WANTED: &str = "SELECT url FROM cover_candidate WHERE status = 'new'
    UNION SELECT json_extract(data, '$.cover') FROM proposal
          WHERE status = 'new' AND kind = 'match' AND json_extract(data, '$.cover') IS NOT NULL";

/// Fetch what's missing, in the background; does nothing if that's already happening.
pub fn warm(app: Shared) {
    if RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(move || {
        // Proposals can arrive while it runs: go round until nothing is missing.
        loop {
            match round(&app) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) => {
                    eprintln!("previews: {e:#}");
                    break;
                }
            }
        }
        RUNNING.store(false, Ordering::SeqCst);
    });
}

/// One pass: forget images no card shows, fetch the missing ones. Returns how many it tried.
fn round(app: &Shared) -> anyhow::Result<usize> {
    let conn = app.db()?;
    conn.execute(
        &format!("DELETE FROM remote_image WHERE url NOT IN ({WANTED})"),
        [],
    )?;
    let todo: Vec<String> = conn
        .prepare(&format!(
            "SELECT w.url FROM ({WANTED}) w
             WHERE w.url NOT IN (SELECT url FROM remote_image)"
        ))?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let n = todo.len();
    let queue = Mutex::new(todo);
    std::thread::scope(|s| {
        for _ in 0..WORKERS.min(n) {
            s.spawn(|| {
                let Ok(conn) = app.db() else { return };
                loop {
                    let Some(url) = queue.lock().unwrap_or_else(|p| p.into_inner()).pop() else {
                        return;
                    };
                    let (bytes, error) = match super::edit::fetch_image(&url) {
                        Ok(b) => (Some(b), None),
                        Err(e) => (None, Some(format!("{e:#}"))),
                    };
                    if let Err(e) = conn.execute(
                        "INSERT OR REPLACE INTO remote_image (url, bytes, error) VALUES (?, ?, ?)",
                        params![url, bytes, error],
                    ) {
                        eprintln!("previews: {e:#}");
                    }
                }
            });
        }
    });
    Ok(n)
}

/// The stored copy of `url`, if there is one.
pub fn stored(conn: &Connection, url: &str) -> rusqlite::Result<Option<Vec<u8>>> {
    conn.query_row(
        "SELECT bytes FROM remote_image WHERE url = ? AND bytes IS NOT NULL",
        [url],
        |r| r.get(0),
    )
    .optional()
}

/// Local addresses for the images stored so far, by original URL.
pub fn local(conn: &Connection) -> rusqlite::Result<HashMap<String, String>> {
    conn.prepare("SELECT url, id FROM remote_image WHERE bytes IS NOT NULL")?
        .query_map([], |r| {
            Ok((r.get(0)?, format!("/review/image/{}", r.get::<_, i64>(1)?)))
        })?
        .collect()
}

pub async fn get(
    State(app): State<Shared>,
    user: User,
    Path(id): Path<i64>,
) -> Result<Response, AppError> {
    if !user.admin {
        return Ok(StatusCode::FORBIDDEN.into_response());
    }
    let bytes: Option<Vec<u8>> = app
        .db()?
        .query_row(
            "SELECT bytes FROM remote_image WHERE id = ? AND bytes IS NOT NULL",
            [id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(match bytes {
        // An id always names the same image, so browsers may keep it.
        Some(b) => (
            [
                (
                    header::CONTENT_TYPE,
                    match super::edit::image_ext(&b) {
                        Some("png") => "image/png",
                        Some("webp") => "image/webp",
                        _ => "image/jpeg",
                    },
                ),
                (
                    header::CACHE_CONTROL,
                    "private, max-age=31536000, immutable",
                ),
            ],
            b,
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    })
}
