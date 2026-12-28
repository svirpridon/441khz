//! The guided collection builder: one album at a time, in a stable shuffled order (by
//! Disc ID), with Add / Not mine / Later, and the artist's other albums alongside so a
//! whole artist can be settled at once. Answers are kept per collection.

use super::auth::User;
use super::library::encode;
use super::lists::{self, Item};
use super::{AppError, Shared, not_found};
use axum::Form;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use minijinja::value::Serde;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

/// Albums of the pool (the whole library, or one collection) with a stable shuffled order.
fn pool_sql(from: Option<i64>) -> String {
    let filter = match from {
        Some(_) => "WHERE coalesce(d.release_id, d.folder) IN (SELECT album_key FROM collection_album WHERE collection_id = ?2)",
        None => "WHERE ?2 IS NULL",
    };
    format!(
        "SELECT coalesce(d.release_id, d.folder) AS k, coalesce(min(d.discid), min(d.folder)) AS ord,
                min(i.imported_at) AS added
         FROM disc d LEFT JOIN import i ON i.folder = d.folder {filter} GROUP BY k"
    )
}

#[derive(Serialize)]
struct Counts {
    total: i64,
    added: i64,
    rejected: i64,
    later: i64,
    left: i64,
    /// Undecided albums imported after the session started.
    new: i64,
}

fn counts(conn: &Connection, into: i64, from: Option<i64>, since: Option<&str>) -> anyhow::Result<Counts> {
    let sql = format!(
        "WITH pool AS ({}) SELECT count(*),
           sum(k IN (SELECT album_key FROM collection_album WHERE collection_id = ?1)),
           sum(k IN (SELECT album_key FROM collection_review WHERE collection_id = ?1 AND decision = 'no')),
           sum(k IN (SELECT album_key FROM collection_review WHERE collection_id = ?1 AND decision = 'later')),
           sum(added > ?3 AND k NOT IN (SELECT album_key FROM collection_album WHERE collection_id = ?1)
                          AND k NOT IN (SELECT album_key FROM collection_review WHERE collection_id = ?1))
         FROM pool",
        pool_sql(from)
    );
    let (total, added, rejected, later, new): (i64, Option<i64>, Option<i64>, Option<i64>, Option<i64>) =
        conn.query_row(&sql, params![into, from, since], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?;
    let (added, rejected, later) = (added.unwrap_or(0), rejected.unwrap_or(0), later.unwrap_or(0));
    Ok(Counts { total, added, rejected, later, left: total - added - rejected - later, new: new.unwrap_or(0) })
}

/// The next album to ask about: albums imported since the session started, then the rest
/// of the undecided ones in shuffled order, then "later" ones, oldest first. Nothing is
/// precomputed, so albums that arrive mid-session simply join in.
fn next(conn: &Connection, into: i64, from: Option<i64>, since: Option<&str>) -> anyhow::Result<Option<String>> {
    let sql = format!(
        "WITH pool AS ({}) SELECT p.k FROM pool p
         LEFT JOIN collection_review r ON r.collection_id = ?1 AND r.album_key = p.k
         WHERE p.k NOT IN (SELECT album_key FROM collection_album WHERE collection_id = ?1)
           AND (r.decision IS NULL OR r.decision = 'later')
         ORDER BY r.decision IS NOT NULL, coalesce(p.added > ?3, 0) DESC, r.decided_at, p.ord LIMIT 1",
        pool_sql(from)
    );
    Ok(conn.query_row(&sql, params![into, from, since], |r| r.get(0)).optional()?)
}

#[derive(Serialize)]
struct Album {
    key: String,
    title: String,
    artist: String,
    date: String,
    discs: i64,
    cover: Option<String>,
    thumb: Option<String>,
    genres: Vec<String>,
    /// in | no | later | undecided (for the target collection)
    status: String,
    /// Imported after the guide session started.
    new: bool,
}

fn status(conn: &Connection, into: i64, key: &str) -> anyhow::Result<String> {
    let member: bool =
        conn.query_row("SELECT count(*) > 0 FROM collection_album WHERE collection_id = ? AND album_key = ?", params![into, key], |r| r.get(0))?;
    if member {
        return Ok("in".into());
    }
    Ok(conn
        .query_row("SELECT decision FROM collection_review WHERE collection_id = ? AND album_key = ?", params![into, key], |r| r.get(0))
        .optional()?
        .unwrap_or_else(|| "undecided".into()))
}

fn album(conn: &Connection, into: i64, key: &str, since: Option<&str>) -> anyhow::Result<Option<Album>> {
    let head: Option<(String, String, String, i64, Option<String>)> = conn
        .query_row(
            "SELECT coalesce(min(album), min(folder)), coalesce(min(albumartist), ''), coalesce(min(date), ''), count(*),
                    (SELECT c.folder || '?v=' || substr(c.fingerprint, 1, 8) FROM disc c
                      WHERE coalesce(c.release_id, c.folder) = ?1 AND c.cover IS NOT NULL ORDER BY c.medium LIMIT 1)
             FROM disc WHERE coalesce(release_id, folder) = ?1 HAVING count(*) > 0",
            [key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let Some((title, artist, date, discs, cover)) = head else { return Ok(None) };
    let genres = conn
        .prepare(
            "SELECT lower(min(g.genre)) FROM disc_genre g JOIN disc d ON d.folder = g.folder
             WHERE coalesce(d.release_id, d.folder) = ? GROUP BY g.genre ORDER BY 1",
        )?
        .query_map([key], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(Some(Album {
        key: key.to_string(),
        title,
        artist,
        date,
        discs,
        thumb: cover.as_ref().map(|c| format!("/thumb/{c}")),
        cover: cover.map(|c| format!("/cover/{c}")),
        genres,
        status: status(conn, into, key)?,
        new: conn.query_row(
            "SELECT coalesce(min(i.imported_at) > ?2, 0) FROM import i JOIN disc x ON x.folder = i.folder
             WHERE coalesce(x.release_id, x.folder) = ?1",
            params![key, since],
            |r| r.get(0),
        )?,
    }))
}

/// The artist's other albums, and other editions of this one (same release group).
fn related(conn: &Connection, into: i64, a: &Album, since: Option<&str>) -> anyhow::Result<Vec<Album>> {
    let keys: Vec<String> = conn
        .prepare(
            "SELECT DISTINCT coalesce(d.release_id, d.folder) FROM disc d
             WHERE coalesce(d.release_id, d.folder) != ?1
               AND ((?2 != '' AND d.albumartist = ?2 COLLATE NOCASE)
                    OR d.release_group_id IN (SELECT release_group_id FROM disc x WHERE coalesce(x.release_id, x.folder) = ?1
                                              AND x.release_group_id IS NOT NULL))
             ORDER BY coalesce(d.date, ''), d.album LIMIT 40",
        )?
        .query_map(params![a.key, a.artist], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::new();
    for k in keys {
        if let Some(x) = album(conn, into, &k, since)? {
            out.push(x);
        }
    }
    Ok(out)
}

fn tracks(conn: &Connection, key: &str) -> anyhow::Result<Vec<Item>> {
    lists::album_items(conn, key)
}

#[derive(Deserialize)]
pub struct GuideQuery {
    from: Option<i64>,
    album: Option<String>,
    prev: Option<String>,
    msg: Option<String>,
}

pub async fn page(State(app): State<Shared>, user: User, Path(into): Path<i64>, Query(q): Query<GuideQuery>) -> Result<Response, AppError> {
    let conn = app.db()?;
    let Some(coll) = lists::collection(&conn, &user, into)? else { return Ok(not_found()) };
    let source = match q.from {
        Some(f) => lists::collection(&conn, &user, f)?,
        None => None,
    };
    let from = source.as_ref().map(|s| s.id);
    let since = touch_session(&conn, user.id, into, from)?;
    let since = Some(since.as_str());
    let key = match q.album.clone() {
        Some(k) => Some(k),
        None => next(&conn, into, from, since)?,
    };
    let current = match &key {
        Some(k) => album(&conn, into, k, since)?,
        None => None,
    };
    let rel = match &current {
        Some(a) => related(&conn, into, a, since)?,
        None => Vec::new(),
    };
    let queue = match &current {
        Some(a) => tracks(&conn, &a.key)?,
        None => Vec::new(),
    };
    let sources: Vec<lists::Coll> = lists::collections(&conn, &user)?.into_iter().filter(|c| c.id != into).collect();
    let ctx = minijinja::context! {
        user => Serde(&user), coll => Serde(&coll), source => Serde(&source), sources => Serde(&sources),
        counts => Serde(&counts(&conn, into, from, since)?), album => Serde(&current), related => Serde(&rel),
        queue => Serde(&queue), prev => q.prev, msg => q.msg, from,
    };
    Ok(app.render("guide.html", ctx)?.into_response())
}

#[derive(Deserialize)]
pub struct DecideForm {
    album: String,
    decision: String,
    from: Option<i64>,
    /// Stay on this album afterwards (a related album was decided), instead of moving on.
    stay: Option<String>,
}

pub async fn decide(State(app): State<Shared>, user: User, Path(into): Path<i64>, Form(f): Form<DecideForm>) -> Result<Response, AppError> {
    let conn = app.db()?;
    let Some(coll) = lists::collection(&conn, &user, into)? else { return Ok(not_found()) };
    if !coll.editable {
        return Ok((StatusCode::FORBIDDEN, "You can't change that collection.").into_response());
    }
    match f.decision.as_str() {
        "yes" => {
            conn.execute("INSERT OR IGNORE INTO collection_album (collection_id, album_key) VALUES (?, ?)", params![into, f.album])?;
            conn.execute("DELETE FROM collection_review WHERE collection_id = ? AND album_key = ?", params![into, f.album])?;
        }
        "no" | "later" => {
            conn.execute("DELETE FROM collection_album WHERE collection_id = ? AND album_key = ?", params![into, f.album])?;
            conn.execute(
                "INSERT INTO collection_review (collection_id, album_key, decision) VALUES (?1, ?2, ?3)
                 ON CONFLICT (collection_id, album_key) DO UPDATE SET decision = ?3, decided_at = datetime('now')",
                params![into, f.album, f.decision],
            )?;
        }
        // This album and its related ones (the artist's others, other editions), except any
        // you already marked "not mine": that was a deliberate answer.
        "yes_all" => {
            let mut keys = vec![f.album.clone()];
            if let Some(a) = album(&conn, into, &f.album, None)? {
                keys.extend(related(&conn, into, &a, None)?.into_iter().filter(|r| r.status != "no").map(|r| r.key));
            }
            for k in &keys {
                conn.execute("INSERT OR IGNORE INTO collection_album (collection_id, album_key) VALUES (?, ?)", params![into, k])?;
                conn.execute("DELETE FROM collection_review WHERE collection_id = ? AND album_key = ?", params![into, k])?;
            }
        }
        "clear" => {
            conn.execute("DELETE FROM collection_album WHERE collection_id = ? AND album_key = ?", params![into, f.album])?;
            conn.execute("DELETE FROM collection_review WHERE collection_id = ? AND album_key = ?", params![into, f.album])?;
        }
        _ => return Ok(StatusCode::BAD_REQUEST.into_response()),
    }
    let mut q = Vec::new();
    if let Some(from) = f.from {
        q.push(format!("from={from}"));
    }
    match f.stay.filter(|s| !s.is_empty()) {
        Some(stay) => q.push(format!("album={}", encode(&stay))),
        None => q.push(format!("prev={}", encode(&f.album))),
    }
    Ok(Redirect::to(&format!("/guide/{into}?{}", q.join("&"))).into_response())
}

/// Record that this user is building `into` (from `from`). Switching collection or source
/// starts a new session; returning to the same one keeps its start. Returns the start.
fn touch_session(conn: &Connection, user: i64, into: i64, from: Option<i64>) -> anyhow::Result<String> {
    conn.execute(
        "INSERT INTO guide_session (user_id, collection_id, from_id) VALUES (?1, ?2, ?3)
         ON CONFLICT (user_id) DO UPDATE SET
           started_at = CASE WHEN collection_id = ?2 AND from_id IS ?3 THEN started_at ELSE datetime('now') END,
           collection_id = ?2, from_id = ?3, updated_at = datetime('now')",
        params![user, into, from],
    )?;
    Ok(conn.query_row("SELECT started_at FROM guide_session WHERE user_id = ?", [user], |r| r.get(0))?)
}

/// For the header's "continue building" pill: the user's session, if it still has albums
/// to decide.
pub fn hint(conn: &Connection, user: i64) -> anyhow::Result<Option<serde_json::Value>> {
    let s: Option<(i64, Option<i64>, String, String)> = conn
        .query_row(
            "SELECT g.collection_id, g.from_id, c.name, g.started_at FROM guide_session g
             JOIN collection c ON c.id = g.collection_id WHERE g.user_id = ?",
            [user],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((into, from, name, since)) = s else { return Ok(None) };
    let c = counts(conn, into, from, Some(&since))?;
    if c.left + c.later == 0 {
        return Ok(None);
    }
    let url = match from {
        Some(f) => format!("/guide/{into}?from={f}"),
        None => format!("/guide/{into}"),
    };
    Ok(Some(serde_json::json!({ "name": name, "url": url, "left": c.left + c.later, "new": c.new })))
}

pub async fn stop(State(app): State<Shared>, user: User) -> Result<Response, AppError> {
    app.db()?.execute("DELETE FROM guide_session WHERE user_id = ?", [user.id])?;
    Ok(Redirect::to("/collections").into_response())
}
