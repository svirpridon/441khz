//! Guided collection building. A guide belongs to a collection and has a source: the
//! whole library, or another collection ("80s" from the Library). Its work is whatever in
//! the source has no answer yet, computed fresh every time, so guides are long-lived and
//! chain by themselves: a new album on the server gives the Library something to sort;
//! adding it there gives "80s" something to sort. Albums that arrived in the source after
//! the guide was set up are "new" and asked first.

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

/// A guided collection.
#[derive(Serialize, Clone)]
pub struct Guide {
    pub id: i64,
    pub name: String,
    pub guided: bool,
    /// None: the whole library.
    pub source_id: Option<i64>,
    pub source_name: Option<String>,
    pub since: String,
    pub snooze: Option<String>,
    pub editable: bool,
    pub mine: bool,
    pub main: bool,
}

fn load(conn: &Connection, user: &User, id: i64) -> anyhow::Result<Option<Guide>> {
    let Some(c) = lists::collection(conn, user, id)? else {
        return Ok(None);
    };
    let row: (
        bool,
        Option<i64>,
        Option<String>,
        Option<String>,
        Option<String>,
        bool,
    ) = conn.query_row(
        "SELECT c.guided, c.source_id, s.name, c.guide_since, c.guide_snooze, c.main
         FROM collection c LEFT JOIN collection s ON s.id = c.source_id WHERE c.id = ?",
        [id],
        |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        },
    )?;
    let (guided, source_id, source_name, since, snooze, main) = row;
    Ok(Some(Guide {
        id,
        name: c.name,
        guided,
        source_id,
        source_name,
        since: since.unwrap_or_else(|| "9999".into()),
        snooze,
        editable: c.editable,
        mine: c.mine,
        main,
    }))
}

/// The source's albums with a stable shuffled order (by Disc ID) and when each arrived
/// there: imported to the server (library), or added to the source collection.
fn pool_sql(source: Option<i64>) -> &'static str {
    match source {
        None => {
            "SELECT coalesce(d.release_id, d.folder) AS k, coalesce(min(d.discid), min(d.folder)) AS ord,
                    min(i.imported_at) AS added
             FROM disc d LEFT JOIN import i ON i.folder = d.folder WHERE ?2 IS NULL GROUP BY k"
        }
        Some(_) => {
            "SELECT coalesce(d.release_id, d.folder) AS k, coalesce(min(d.discid), min(d.folder)) AS ord,
                    min(ca.added_at) AS added
             FROM disc d JOIN collection_album ca ON ca.collection_id = ?2 AND ca.album_key = coalesce(d.release_id, d.folder)
             GROUP BY k"
        }
    }
}

#[derive(Serialize, Clone, Default)]
pub struct Counts {
    pub total: i64,
    pub added: i64,
    pub rejected: i64,
    pub later: i64,
    pub left: i64,
    /// Undecided albums that arrived in the source after `since`.
    pub new: i64,
}

fn counts(
    conn: &Connection,
    into: i64,
    source: Option<i64>,
    since: &str,
) -> anyhow::Result<Counts> {
    let sql = format!(
        "WITH pool AS ({}) SELECT count(*),
           sum(k IN (SELECT album_key FROM collection_album WHERE collection_id = ?1)),
           sum(k IN (SELECT album_key FROM collection_review WHERE collection_id = ?1 AND decision = 'no')),
           sum(k IN (SELECT album_key FROM collection_review WHERE collection_id = ?1 AND decision = 'later')),
           sum(added > ?3 AND k NOT IN (SELECT album_key FROM collection_album WHERE collection_id = ?1)
                          AND k NOT IN (SELECT album_key FROM collection_review WHERE collection_id = ?1))
         FROM pool",
        pool_sql(source)
    );
    let (total, added, rejected, later, new): (
        i64,
        Option<i64>,
        Option<i64>,
        Option<i64>,
        Option<i64>,
    ) = conn.query_row(&sql, params![into, source, since], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
    })?;
    let (added, rejected, later) = (
        added.unwrap_or(0),
        rejected.unwrap_or(0),
        later.unwrap_or(0),
    );
    Ok(Counts {
        total,
        added,
        rejected,
        later,
        left: total - added - rejected - later,
        new: new.unwrap_or(0),
    })
}

pub fn guide_counts(conn: &Connection, g: &Guide) -> anyhow::Result<Counts> {
    counts(conn, g.id, g.source_id, &g.since)
}

/// New albums first, then the undecided rest in shuffled order, then "later" ones.
fn next(conn: &Connection, g: &Guide) -> anyhow::Result<Option<String>> {
    let sql = format!(
        "WITH pool AS ({}) SELECT p.k FROM pool p
         LEFT JOIN collection_review r ON r.collection_id = ?1 AND r.album_key = p.k
         WHERE p.k NOT IN (SELECT album_key FROM collection_album WHERE collection_id = ?1)
           AND (r.decision IS NULL OR r.decision = 'later')
         ORDER BY r.decision IS NOT NULL, coalesce(p.added > ?3, 0) DESC, r.decided_at, p.ord LIMIT 1",
        pool_sql(g.source_id)
    );
    Ok(conn
        .query_row(&sql, params![g.id, g.source_id, g.since], |r| r.get(0))
        .optional()?)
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
    /// in | no | later | undecided (for this collection)
    status: String,
    new: bool,
}

fn status(conn: &Connection, into: i64, key: &str) -> anyhow::Result<String> {
    let member: bool = conn.query_row(
        "SELECT count(*) > 0 FROM collection_album WHERE collection_id = ? AND album_key = ?",
        params![into, key],
        |r| r.get(0),
    )?;
    if member {
        return Ok("in".into());
    }
    Ok(conn
        .query_row(
            "SELECT decision FROM collection_review WHERE collection_id = ? AND album_key = ?",
            params![into, key],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or_else(|| "undecided".into()))
}

fn album(conn: &Connection, g: &Guide, key: &str) -> anyhow::Result<Option<Album>> {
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
    let Some((title, artist, date, discs, cover)) = head else {
        return Ok(None);
    };
    let genres = conn
        .prepare(
            "SELECT lower(min(g.genre)) FROM disc_genre g JOIN disc d ON d.folder = g.folder
             WHERE coalesce(d.release_id, d.folder) = ? GROUP BY g.genre ORDER BY 1",
        )?
        .query_map([key], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let arrived: Option<String> = match g.source_id {
        None => conn.query_row(
            "SELECT min(i.imported_at) FROM import i JOIN disc x ON x.folder = i.folder WHERE coalesce(x.release_id, x.folder) = ?",
            [key],
            |r| r.get(0),
        )?,
        Some(s) => conn
            .query_row("SELECT added_at FROM collection_album WHERE collection_id = ? AND album_key = ?", params![s, key], |r| r.get(0))
            .optional()?,
    };
    let status = status(conn, g.id, key)?;
    Ok(Some(Album {
        key: key.to_string(),
        title,
        artist,
        date,
        discs,
        thumb: cover.as_ref().map(|c| format!("/thumb/{c}")),
        cover: cover.map(|c| format!("/cover/{c}")),
        genres,
        new: status == "undecided" && arrived.is_some_and(|a| a > g.since),
        status,
    }))
}

/// The artist's other albums, and other editions (same release group), within the source.
fn related(conn: &Connection, g: &Guide, a: &Album) -> anyhow::Result<Vec<Album>> {
    let keys: Vec<String> = conn
        .prepare(
            "SELECT DISTINCT coalesce(d.release_id, d.folder) FROM disc d
             WHERE coalesce(d.release_id, d.folder) != ?1
               AND ((?2 != '' AND d.albumartist = ?2 COLLATE NOCASE)
                    OR d.release_group_id IN (SELECT release_group_id FROM disc x WHERE coalesce(x.release_id, x.folder) = ?1
                                              AND x.release_group_id IS NOT NULL))
               AND (?3 IS NULL OR coalesce(d.release_id, d.folder) IN (SELECT album_key FROM collection_album WHERE collection_id = ?3))
             ORDER BY coalesce(d.date, ''), d.album LIMIT 40",
        )?
        .query_map(params![a.key, a.artist, g.source_id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::new();
    for k in keys {
        if let Some(x) = album(conn, g, &k)? {
            out.push(x);
        }
    }
    Ok(out)
}

/// Guides fed by this collection that have new albums: "80s also has new albums".
fn downstream(conn: &Connection, user: &User, id: i64) -> anyhow::Result<Vec<(Guide, Counts)>> {
    let ids: Vec<i64> = conn
        .prepare(
            "SELECT id FROM collection WHERE guided = 1 AND source_id = ? ORDER BY lower(name)",
        )?
        .query_map([id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::new();
    for d in ids {
        if let Some(g) = load(conn, user, d)?.filter(|g| g.editable) {
            let c = guide_counts(conn, &g)?;
            if c.new > 0 {
                out.push((g, c));
            }
        }
    }
    Ok(out)
}

/// Does `a` feed `b`, directly or through a chain? (Choosing `b` as `a`'s source would loop.)
fn feeds(conn: &Connection, a: i64, b: i64) -> anyhow::Result<bool> {
    let mut cur = Some(b);
    for _ in 0..50 {
        let Some(c) = cur else { return Ok(false) };
        if c == a {
            return Ok(true);
        }
        cur = conn
            .query_row("SELECT source_id FROM collection WHERE id = ?", [c], |r| {
                r.get(0)
            })
            .optional()?
            .flatten();
    }
    Ok(true)
}

/// A track's number as printed on the page, and whether it's ticked: every track, or the
/// ones the collection holds when it holds only some.
#[derive(Serialize)]
struct Mark {
    n: String,
    on: bool,
}

/// One per track, in `lists::album_items` order.
fn marks(conn: &Connection, into: i64, a: &Album) -> anyhow::Result<Vec<Mark>> {
    let st = lists::album_state(conn, into, &a.key)?;
    Ok(conn
        .prepare(
            "SELECT t.id, t.position, t.segment, d.medium FROM track t JOIN disc d ON d.folder = t.folder
             WHERE coalesce(d.release_id, d.folder) = ? ORDER BY d.medium, d.folder, t.position, t.segment",
        )?
        .query_map([&a.key], |r| {
            let id: String = r.get(0)?;
            let mut n = r.get::<_, i64>(1)?.to_string();
            if let Some(s) = r.get::<_, Option<i64>>(2)?.filter(|s| *s > 1) {
                n += &format!(".{s}");
            }
            if let Some(m) = r.get::<_, Option<i64>>(3)?.filter(|_| a.discs > 1) {
                n = format!("{m}-{n}");
            }
            Ok(Mark {
                n,
                on: !st.leaves_out(&id),
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

#[derive(Deserialize)]
pub struct GuideQuery {
    album: Option<String>,
    prev: Option<String>,
}

pub async fn page(
    State(app): State<Shared>,
    user: User,
    Path(id): Path<i64>,
    Query(q): Query<GuideQuery>,
) -> Result<Response, AppError> {
    let conn = app.db()?;
    let Some(mut g) = load(&conn, &user, id)? else {
        return Ok(not_found());
    };
    if !g.guided {
        if !g.editable {
            return Ok((StatusCode::FORBIDDEN, "You can't change that collection.").into_response());
        }
        // First visit: guide it from the whole library; everything already there is "old".
        conn.execute(
            "UPDATE collection SET guided = 1, guide_since = datetime('now') WHERE id = ?",
            [id],
        )?;
        g = load(&conn, &user, id)?.expect("just updated");
    }
    let key = match q.album.clone() {
        Some(k) => Some(k),
        None => next(&conn, &g)?,
    };
    let current = match &key {
        Some(k) => album(&conn, &g, k)?,
        None => None,
    };
    let rel = match &current {
        Some(a) => related(&conn, &g, a)?,
        None => Vec::new(),
    };
    let queue: Vec<Item> = match &current {
        Some(a) => lists::album_items(&conn, &a.key)?,
        None => Vec::new(),
    };
    let marks = match &current {
        Some(a) => marks(&conn, id, a)?,
        None => Vec::new(),
    };
    let ticked = marks.iter().filter(|m| m.on).count();
    // Possible sources: the library, or any other collection that wouldn't make a loop.
    let sources: Vec<lists::Coll> = lists::collections(&conn, &user)?
        .into_iter()
        .filter(|c| c.id != id && !feeds(&conn, id, c.id).unwrap_or(true))
        .collect();
    let down: Vec<serde_json::Value> = downstream(&conn, &user, id)?
        .into_iter()
        .map(|(d, c)| serde_json::json!({ "id": d.id, "name": d.name, "new": c.new }))
        .collect();
    let ctx = minijinja::context! { section => "collections",
        user => Serde(&user), guide => Serde(&g), sources => Serde(&sources),
        counts => Serde(&guide_counts(&conn, &g)?), album => Serde(&current), related => Serde(&rel),
        queue => Serde(&queue), marks => Serde(&marks), ticked, prev => q.prev, downstream => Serde(&down),
    };
    Ok(app.render("guide.html", ctx)?.into_response())
}

/// `album`, `decision`, `track` (repeated, for "tracks") and `stay`: stay on that album
/// afterwards (a related album was decided), instead of moving on.
pub async fn decide(
    State(app): State<Shared>,
    user: User,
    Path(id): Path<i64>,
    Form(fields): Form<Vec<(String, String)>>,
) -> Result<Response, AppError> {
    let get = |k: &str| fields.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
    let (Some(key), Some(decision)) = (get("album"), get("decision")) else {
        return Ok(StatusCode::BAD_REQUEST.into_response());
    };
    let mut db = app.db()?;
    let conn = db.transaction()?;
    let Some(g) = load(&conn, &user, id)? else {
        return Ok(not_found());
    };
    if !g.editable {
        return Ok((StatusCode::FORBIDDEN, "You can't change that collection.").into_response());
    }
    let add = |k: &str| -> rusqlite::Result<()> {
        conn.execute(
            "INSERT OR IGNORE INTO collection_album (collection_id, album_key) VALUES (?, ?)",
            params![id, k],
        )?;
        conn.execute(
            "DELETE FROM collection_review WHERE collection_id = ? AND album_key = ?",
            params![id, k],
        )?;
        Ok(())
    };
    // The whole album, even if only some of its tracks were in.
    let add_whole = |k: &str| -> rusqlite::Result<()> {
        add(k)?;
        lists::set_picks(&conn, id, k, &[])
    };
    match decision {
        "yes" => add_whole(key)?,
        "tracks" => {
            let want: Vec<&str> = fields
                .iter()
                .filter(|(k, _)| k == "track")
                .map(|(_, v)| v.as_str())
                .collect();
            if !lists::set_tracks(&conn, id, key, &want)? {
                return Ok((StatusCode::BAD_REQUEST, "Select a track first.").into_response());
            }
            add(key)?;
        }
        // This album and its related ones, except any already marked "not mine".
        "yes_all" => {
            add_whole(key)?;
            if let Some(a) = album(&conn, &g, key)? {
                for r in related(&conn, &g, &a)?
                    .into_iter()
                    .filter(|r| r.status != "no")
                {
                    add(&r.key)?;
                }
            }
        }
        "no" | "later" => {
            conn.execute(
                "DELETE FROM collection_album WHERE collection_id = ? AND album_key = ?",
                params![id, key],
            )?;
            conn.execute(
                "INSERT INTO collection_review (collection_id, album_key, decision) VALUES (?1, ?2, ?3)
                 ON CONFLICT (collection_id, album_key) DO UPDATE SET decision = ?3, decided_at = datetime('now')",
                params![id, key, decision],
            )?;
        }
        "clear" => {
            conn.execute(
                "DELETE FROM collection_album WHERE collection_id = ? AND album_key = ?",
                params![id, key],
            )?;
            conn.execute(
                "DELETE FROM collection_review WHERE collection_id = ? AND album_key = ?",
                params![id, key],
            )?;
        }
        _ => return Ok(StatusCode::BAD_REQUEST.into_response()),
    }
    conn.commit()?;
    let q = match get("stay").filter(|s| !s.is_empty()) {
        Some(stay) => format!("album={}", encode(stay)),
        None => format!("prev={}", encode(key)),
    };
    Ok(Redirect::to(&format!("/guide/{id}?{q}")).into_response())
}

#[derive(Deserialize)]
pub struct SettingsForm {
    action: String,
    source: Option<String>,
}

/// Change the source (a fresh baseline for "new"), snooze, or switch the guide off.
pub async fn settings(
    State(app): State<Shared>,
    user: User,
    Path(id): Path<i64>,
    Form(f): Form<SettingsForm>,
) -> Result<Response, AppError> {
    let conn = app.db()?;
    let Some(g) = load(&conn, &user, id)? else {
        return Ok(not_found());
    };
    if !g.editable {
        return Ok((StatusCode::FORBIDDEN, "You can't change that collection.").into_response());
    }
    match f.action.as_str() {
        "source" => {
            let source = match f.source.as_deref() {
                Some("") | Some("library") | None => None,
                Some(s) => Some(s.parse::<i64>()?),
            };
            if let Some(s) = source
                && (s == id
                    || feeds(&conn, id, s)?
                    || lists::collection(&conn, &user, s)?.is_none())
            {
                return Ok((
                    StatusCode::BAD_REQUEST,
                    "That source would loop back to this collection.",
                )
                    .into_response());
            }
            conn.execute(
                "UPDATE collection SET guided = 1, source_id = ?, guide_since = datetime('now'), guide_snooze = NULL WHERE id = ?",
                params![source, id],
            )?;
            Ok(Redirect::to(&format!("/guide/{id}")).into_response())
        }
        "snooze" => {
            conn.execute(
                "UPDATE collection SET guide_snooze = datetime('now') WHERE id = ?",
                [id],
            )?;
            Ok(Redirect::to("/collections").into_response())
        }
        "off" => {
            conn.execute(
                "UPDATE collection SET guided = 0, guide_snooze = NULL WHERE id = ?",
                [id],
            )?;
            Ok(Redirect::to(&format!("/collection/{id}")).into_response())
        }
        _ => Ok(StatusCode::BAD_REQUEST.into_response()),
    }
}

/// What a guide has to do, for lists: None when it isn't guided.
pub fn to_sort(conn: &Connection, user: &User, id: i64) -> anyhow::Result<Option<Counts>> {
    match load(conn, user, id)? {
        Some(g) if g.guided => Ok(Some(guide_counts(conn, &g)?)),
        _ => Ok(None),
    }
}

/// For the gear's page: your guides with something to sort, the best one first (new albums,
/// then the most left). `quiet`: snoozed, and nothing has arrived since; it's still listed
/// but doesn't light the gear's dot.
pub fn waiting(conn: &Connection, user: &User) -> anyhow::Result<Vec<serde_json::Value>> {
    let ids: Vec<i64> = conn
        .prepare("SELECT id FROM collection WHERE guided = 1 AND owner = ? ORDER BY main DESC, lower(name)")?
        .query_map([user.id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut active: Vec<(Guide, Counts, bool)> = Vec::new();
    for id in ids {
        let Some(g) = load(conn, user, id)? else {
            continue;
        };
        let c = guide_counts(conn, &g)?;
        if c.left + c.later == 0 {
            continue;
        }
        let quiet = match &g.snooze {
            Some(snooze) => counts(conn, g.id, g.source_id, snooze)?.new == 0,
            None => false,
        };
        active.push((g, c, quiet));
    }
    active.sort_by_key(|(_, c, _)| (std::cmp::Reverse(c.new > 0), std::cmp::Reverse(c.left)));
    Ok(active
        .iter()
        .map(|(g, c, quiet)| {
            serde_json::json!({
                "name": g.name, "url": format!("/guide/{}", g.id),
                "left": c.left + c.later, "new": c.new, "quiet": quiet,
            })
        })
        .collect())
}
