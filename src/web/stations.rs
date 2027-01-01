//! DJ stations: sets of collections, and the DJ that plays them (ratings decide what comes
//! up). A station is edited by its owner; everyone can see and play it, with their own
//! ratings.
//! `POST /api/dj` picks the next songs for a station, or for one collection alone.

use super::auth::User;
use super::library::encode;
use super::lists::{ITEM_SELECT, Item, item};
use super::ratings::{Level, SUBJECT};
use super::{AppError, Shared, not_found};
use crate::dj::{self, Candidate, Played, Rng};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::{Form, Json};
use minijinja::value::Serde;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Serialize, Clone, Debug)]
pub struct Source {
    collection: i64,
    name: String,
    albums: i64,
}

#[derive(Serialize, Debug)]
pub struct Station {
    id: i64,
    name: String,
    owner: String,
    mine: bool,
    editable: bool,
    sources: Vec<Source>,
}

fn sources(conn: &Connection, station: i64) -> rusqlite::Result<Vec<Source>> {
    conn.prepare(
        "SELECT c.id, c.name, (SELECT count(*) FROM collection_album a WHERE a.collection_id = c.id)
         FROM station_source ss JOIN collection c ON c.id = ss.collection_id
         WHERE ss.station_id = ? ORDER BY lower(c.name)",
    )?
    .query_map([station], |r| {
        Ok(Source {
            collection: r.get(0)?,
            name: r.get(1)?,
            albums: r.get(2)?,
        })
    })?
    .collect()
}

/// Every station: yours first, then everyone else's.
pub fn stations(conn: &Connection, user: &User) -> anyhow::Result<Vec<Station>> {
    let heads: Vec<(i64, String, String, i64)> = conn
        .prepare(
            "SELECT s.id, s.name, u.name, s.owner FROM station s JOIN user u ON u.id = s.owner
             ORDER BY s.owner != ?1, lower(s.name)",
        )?
        .query_map([user.id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    heads
        .into_iter()
        .map(|(id, name, owner, owner_id)| {
            Ok(Station {
                id,
                name,
                owner,
                mine: owner_id == user.id,
                editable: owner_id == user.id || user.admin,
                sources: sources(conn, id)?,
            })
        })
        .collect()
}

fn station(conn: &Connection, user: &User, id: i64) -> anyhow::Result<Option<Station>> {
    Ok(stations(conn, user)?.into_iter().find(|s| s.id == id))
}

// ---------- the DJ ----------

/// The tracks the DJ would draw from these collections (for tests).
#[cfg(test)]
pub fn candidate_tracks(conn: &Connection, collections: &[i64]) -> rusqlite::Result<Vec<String>> {
    Ok(candidates(conn, collections)?
        .into_iter()
        .map(|(c, _)| c.track)
        .collect())
}

/// Every track in `collections`, once each, with those of them it's in.
fn candidates(
    conn: &Connection,
    collections: &[i64],
) -> rusqlite::Result<Vec<(Candidate, Vec<i64>)>> {
    let marks = vec!["?"; collections.len()].join(",");
    let mut out: Vec<(Candidate, Vec<i64>)> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut stmt = conn.prepare(&format!(
        "SELECT t.id, {SUBJECT}, coalesce(nullif(t.artist, ''), d.albumartist, ''), coalesce(d.release_id, d.folder),
                t.work_id, coalesce(t.title, ''), ct.collection_id
         FROM collection_track ct
         JOIN track t ON t.id = ct.track_id
         JOIN disc d ON d.folder = t.folder
         WHERE ct.collection_id IN ({marks})"
    ))?;
    let mut rows = stmt.query(rusqlite::params_from_iter(collections))?;
    while let Some(r) = rows.next()? {
        let track: String = r.get(0)?;
        let coll: i64 = r.get(6)?;
        if let Some(&i) = index.get(&track) {
            out[i].1.push(coll);
            continue;
        }
        index.insert(track.clone(), out.len());
        out.push((
            Candidate {
                track,
                subject: r.get(1)?,
                artist: r.get(2)?,
                album: r.get(3)?,
                work: r.get(4)?,
                title: r.get(5)?,
                rating: 0,
            },
            vec![coll],
        ));
    }
    Ok(out)
}

/// Fill in each candidate's rating: the station's, else its collections' (👎 in any of them
/// wins, else 👍 in any), else general. As `ratings::inherited`, for many songs at once.
fn rate(
    conn: &Connection,
    user: i64,
    station: Option<i64>,
    cands: Vec<(Candidate, Vec<i64>)>,
) -> rusqlite::Result<Vec<Candidate>> {
    let mut ratings: HashMap<(String, String), i64> = HashMap::new();
    let mut stmt = conn.prepare("SELECT scope, subject, value FROM rating WHERE user_id = ?")?;
    let mut rows = stmt.query([user])?;
    while let Some(r) = rows.next()? {
        ratings.insert((r.get(0)?, r.get(1)?), r.get(2)?);
    }
    let get = |scope: &str, subject: &str| {
        ratings
            .get(&(scope.to_string(), subject.to_string()))
            .copied()
    };
    // The collections' say on each song, over every album it's on.
    let mut from: HashMap<String, i64> = HashMap::new();
    for (c, colls) in &cands {
        for &id in colls {
            if let Some(v) = get(&Level::Collection(id).scope(), &c.subject) {
                from.entry(c.subject.clone())
                    .and_modify(|x| *x = (*x).min(v))
                    .or_insert(v);
            }
        }
    }
    let station = station.map(|s| Level::Station(s).scope());
    Ok(cands
        .into_iter()
        .map(|(mut c, _)| {
            c.rating = station
                .as_deref()
                .and_then(|s| get(s, &c.subject))
                .or_else(|| from.get(&c.subject).copied())
                .or_else(|| get("", &c.subject))
                .unwrap_or(0);
            c
        })
        .collect())
}

const PLAYED: &str =
    "SELECT coalesce(nullif(t.artist, ''), d.albumartist, ''), coalesce(d.release_id, d.folder),
        t.work_id, coalesce(t.title, '')
     FROM track t JOIN disc d ON d.folder = t.folder";

fn played(r: &rusqlite::Row) -> rusqlite::Result<Played> {
    let work: Option<String> = r.get(2)?;
    let title: String = r.get(3)?;
    Ok(Played {
        artist: dj::artist_key(&r.get::<_, String>(0)?),
        album: r.get(1)?,
        song: dj::song_key(work.as_deref(), &title),
    })
}

/// The user's last plays anywhere (oldest first), then what's already queued.
fn recent(conn: &Connection, user: i64, upcoming: &[String]) -> rusqlite::Result<Vec<Played>> {
    let mut out: Vec<Played> = conn
        .prepare(&format!(
            "{PLAYED} JOIN (SELECT track_id, at FROM event WHERE user_id = ? AND kind = 'start'
                             ORDER BY at DESC LIMIT {}) e ON e.track_id = t.id
             ORDER BY e.at",
            dj::SPACING.song
        ))?
        .query_map([user], played)?
        .collect::<rusqlite::Result<_>>()?;
    let mut one = conn.prepare(&format!("{PLAYED} WHERE t.id = ?"))?;
    for id in upcoming.iter().take(500) {
        if let Some(p) = one.query_row([id], played).optional()? {
            out.push(p);
        }
    }
    Ok(out)
}

#[derive(Deserialize)]
pub struct DjRequest {
    station: Option<i64>,
    collection: Option<i64>,
    n: Option<usize>,
    /// What's playing and queued already, in order: spaced from like recent plays.
    #[serde(default)]
    upcoming: Vec<String>,
}

impl DjRequest {
    /// The next `n` for a station, with nothing queued (Sonos programmed radio).
    pub fn station(id: i64, n: usize) -> Self {
        DjRequest {
            station: Some(id),
            collection: None,
            n: Some(n),
            upcoming: Vec::new(),
        }
    }

    /// With what's already queued, so the picks are spaced from it.
    pub fn with_upcoming(mut self, upcoming: Vec<String>) -> Self {
        self.upcoming = upcoming;
        self
    }

    /// The next `n` from one collection.
    pub fn collection(id: i64, n: usize) -> Self {
        DjRequest {
            station: None,
            collection: Some(id),
            n: Some(n),
            upcoming: Vec::new(),
        }
    }
}

#[derive(Serialize)]
struct DjItem {
    #[serde(flatten)]
    item: Item,
    scope: String,
}

/// Pick the next songs. Pure function of the library, ratings and history, so the
/// client can ask again any time (and the phone can ask for a long run to take away).
pub fn next(
    conn: &Connection,
    user: i64,
    req: &DjRequest,
) -> anyhow::Result<Option<serde_json::Value>> {
    let (level, collections): (Level, Vec<i64>) = match (req.station, req.collection) {
        (Some(id), _) => {
            let src = sources(conn, id)?;
            let exists: bool = conn
                .query_row("SELECT 1 FROM station WHERE id = ?", [id], |_| Ok(true))
                .optional()?
                .is_some();
            if !exists {
                return Ok(None);
            }
            (
                Level::Station(id),
                src.iter().map(|s| s.collection).collect(),
            )
        }
        (None, Some(id)) => (Level::Collection(id), vec![id]),
        (None, None) => return Ok(None),
    };
    let Some(label) = level.name(conn)? else {
        return Ok(None);
    };
    let level = level.for_user(conn, user)?;
    let cands = if collections.is_empty() {
        Vec::new()
    } else {
        candidates(conn, &collections)?
    };
    let station = match level {
        Level::Station(id) => Some(id),
        _ => None,
    };
    let st = dj::Station::new(rate(conn, user, station, cands)?);
    let history = recent(conn, user, &req.upcoming)?;
    let n = req.n.unwrap_or(10).clamp(1, 200);
    let picks = st.pick(&history, n, &mut Rng::new());
    let mut one = conn.prepare(&format!("{ITEM_SELECT} WHERE t.id = ?"))?;
    let scope = level.scope();
    let mut items = Vec::new();
    for id in picks {
        if let Some(item) = one.query_row([&id], item).optional()? {
            items.push(DjItem {
                item,
                scope: scope.clone(),
            });
        }
    }
    Ok(Some(serde_json::json!({
        "scope": scope,
        "label": label,
        "songs": st.songs(),
        "items": items,
    })))
}

/// `POST /api/dj` with `{station | collection, n, upcoming}`.
pub async fn dj(
    State(app): State<Shared>,
    user: User,
    Json(req): Json<DjRequest>,
) -> Result<Response, AppError> {
    let out = tokio::task::spawn_blocking(move || next(&app.db()?, user.id, &req)).await??;
    Ok(match out {
        Some(v) => Json(v).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    })
}

// ---------- pages ----------

#[derive(Deserialize)]
pub struct Flash {
    msg: Option<String>,
    err: Option<String>,
}

#[derive(Deserialize)]
pub struct ListQuery {
    q: Option<String>,
    msg: Option<String>,
    err: Option<String>,
}

pub async fn list(
    State(app): State<Shared>,
    user: User,
    Query(f): Query<ListQuery>,
) -> Result<Response, AppError> {
    let conn = app.db()?;
    let all = stations(&conn, &user)?;
    let colls = super::lists::collections(&conn, &user)?;
    let likes = super::strips::Likes::load(&conn, &user)?;
    let mut strips = HashMap::new();
    for s in &all {
        let src: Vec<i64> = s.sources.iter().map(|x| x.collection).collect();
        strips.insert(
            s.id.to_string(),
            super::strips::station(&conn, &likes, s.id, &src)?,
        );
    }
    let q = f.q.unwrap_or_default().trim().to_string();
    // Searching: the stations whose name or collections' names match, or that play a match.
    let has = |name: &str| name.to_lowercase().contains(&q.to_lowercase());
    let named: Vec<i64> = all
        .iter()
        .filter(|s| has(&s.name) || s.sources.iter().any(|c| has(&c.name)))
        .map(|s| s.id)
        .collect();
    let hits: HashMap<String, super::find::Hits> = super::find::in_stations(&conn, &q)?
        .into_iter()
        .map(|(id, h)| (id.to_string(), h))
        .collect();
    let ctx = minijinja::context! { section => "stations", q, named, hits => Serde(&hits),
        user => Serde(&user), stations => Serde(&all), collections => Serde(&colls), strips => Serde(&strips),
        msg => f.msg, err => f.err,
    };
    Ok(app.render("stations.html", ctx)?.into_response())
}

#[derive(Deserialize)]
pub struct CreateForm {
    name: String,
    collection: Option<i64>,
}

pub async fn create(
    State(app): State<Shared>,
    user: User,
    Form(f): Form<CreateForm>,
) -> Result<Response, AppError> {
    let name = f.name.trim();
    if name.is_empty() {
        return Ok(Redirect::to("/stations?err=Give+the+station+a+name.").into_response());
    }
    let conn = app.db()?;
    conn.execute(
        "INSERT INTO station (name, owner) VALUES (?, ?)",
        params![name, user.id],
    )?;
    let id = conn.last_insert_rowid();
    if let Some(c) = f.collection {
        conn.execute(
            "INSERT INTO station_source (station_id, collection_id)
             SELECT ?, id FROM collection WHERE id = ?",
            params![id, c],
        )?;
    }
    Ok(Redirect::to(&format!("/stations/{id}")).into_response())
}

pub async fn page(
    State(app): State<Shared>,
    user: User,
    Path(id): Path<i64>,
    Query(f): Query<Flash>,
) -> Result<Response, AppError> {
    let conn = app.db()?;
    let Some(st) = station(&conn, &user, id)? else {
        return Ok(not_found());
    };
    let used: Vec<i64> = st.sources.iter().map(|s| s.collection).collect();
    // Every collection, in two lists: those it plays, and the rest to add.
    let all = super::lists::collections(&conn, &user)?;
    let mut strips = HashMap::new();
    for c in &all {
        strips.insert(c.id.to_string(), super::strips::collection(&conn, c.id)?);
    }
    let (mut playing, others): (Vec<_>, Vec<_>) =
        all.into_iter().partition(|c| used.contains(&c.id));
    playing.sort_by_key(|c| c.name.to_lowercase());
    let likes = super::strips::Likes::load(&conn, &user)?;
    let banner = super::strips::station(&conn, &likes, id, &used)?;
    let ctx = minijinja::context! { section => "stations",
        user => Serde(&user), station => Serde(&st), playing => Serde(&playing), others => Serde(&others),
        strips => Serde(&strips), banner, msg => f.msg, err => f.err,
    };
    Ok(app.render("station.html", ctx)?.into_response())
}

/// Put collections in a station, or take them out.
fn change(conn: &Connection, station: i64, collections: &[i64], add: bool) -> rusqlite::Result<()> {
    let mut stmt = conn.prepare(if add {
        "INSERT OR IGNORE INTO station_source (station_id, collection_id)
         SELECT ?1, id FROM collection WHERE id = ?2"
    } else {
        "DELETE FROM station_source WHERE station_id = ?1 AND collection_id = ?2"
    })?;
    for c in collections {
        stmt.execute([station, *c])?;
    }
    Ok(())
}

/// The station page's forms: `action` is `add` or `remove` (with a `pick` per
/// collection, or one as `add:3`), `rename` (with `name`) or `delete`.
pub async fn manage(
    State(app): State<Shared>,
    user: User,
    Path(id): Path<i64>,
    Form(form): Form<Vec<(String, String)>>,
) -> Result<Response, AppError> {
    let mut conn = app.db()?;
    let Some(st) = station(&conn, &user, id)? else {
        return Ok(not_found());
    };
    if !st.editable {
        return Ok((StatusCode::FORBIDDEN, "You can't change that.").into_response());
    }
    let field = |k: &str| {
        form.iter()
            .find(|(f, _)| f == k)
            .map(|(_, v)| v.trim().to_string())
    };
    let action = field("action").unwrap_or_default();
    let (action, one) = match action.split_once(':') {
        Some((a, c)) => (a, c.parse::<i64>().ok()),
        None => (action.as_str(), None),
    };
    match action {
        "delete" => {
            conn.execute("DELETE FROM station WHERE id = ?", [id])?;
            let msg = format!("Deleted the station {}.", st.name);
            return Ok(Redirect::to(&format!("/stations?msg={}", encode(&msg))).into_response());
        }
        "rename" => {
            if let Some(name) = field("name").filter(|n| !n.is_empty()) {
                conn.execute(
                    "UPDATE station SET name = ? WHERE id = ?",
                    params![name, id],
                )?;
            }
        }
        "add" | "remove" => {
            let picks: Vec<i64> = match one {
                Some(c) => vec![c],
                None => form
                    .iter()
                    .filter(|(k, _)| k == "pick")
                    .filter_map(|(_, v)| v.parse().ok())
                    .collect(),
            };
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            change(&tx, id, &picks, action == "add")?;
            tx.commit()?;
        }
        _ => return Ok((StatusCode::BAD_REQUEST, "Unknown action.").into_response()),
    }
    Ok(Redirect::to(&format!("/stations/{id}")).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_dj_plays_a_station() {
        let dir = std::env::temp_dir().join(format!("khz-dj-test-{}", std::process::id()));
        let conn = crate::db::open(&dir.join("t.db")).unwrap();
        conn.execute_batch(
            "INSERT INTO user (name, password_hash) VALUES ('a', 'x');
             INSERT INTO collection (id, name, owner) VALUES (1, 'Top', 1), (2, 'Rest', 1);
             INSERT INTO station (id, name, owner) VALUES (1, 'Evening', 1);
             INSERT INTO station_source VALUES (1, 1), (1, 2);",
        )
        .unwrap();
        for a in 0..12 {
            let folder = format!("cd/{a}");
            conn.execute(
                "INSERT INTO disc (folder, media, fingerprint, album, albumartist) VALUES (?1, 'cd', '', ?1, ?2)",
                params![folder, format!("Artist {a}")],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO collection_album (collection_id, album_key) VALUES (?, ?)",
                params![if a < 6 { 1 } else { 2 }, folder],
            )
            .unwrap();
            for s in 1..=3 {
                conn.execute(
                    "INSERT INTO track (id, folder, position, file, title, recording_id, tags)
                     VALUES (?1, ?2, ?3, ?1, ?4, ?1, '{}')",
                    params![format!("{folder}/0{s}"), folder, s, format!("Song {a} {s}")],
                )
                .unwrap();
            }
        }
        // 👎 in general mutes everywhere; 👍 at the station overrides a 👎 below it.
        conn.execute_batch(
            "INSERT INTO rating (user_id, scope, subject, value) VALUES
               (1, '', 'rec:cd/0/01', -1), (1, '', 'rec:cd/0/02', -1), (1, 'station:1', 'rec:cd/0/02', 1);",
        )
        .unwrap();
        let req = |n, upcoming: Vec<&str>| DjRequest {
            station: Some(1),
            collection: None,
            n: Some(n),
            upcoming: upcoming.into_iter().map(String::from).collect(),
        };
        let out = next(&conn, 1, &req(30, vec![])).unwrap().unwrap();
        assert_eq!(out["label"], "Evening");
        assert_eq!(out["songs"], 35);
        let items = out["items"].as_array().unwrap();
        assert_eq!(items.len(), 30);
        assert_eq!(items[0]["scope"], "station:1");
        assert!(items.iter().all(|i| i["id"] != "cd/0/01"));
        // 👎 in one of its collections mutes too, and 👍 in another doesn't undo it.
        conn.execute_batch(
            "INSERT INTO collection_album (collection_id, album_key) VALUES (1, 'cd/7');
             INSERT INTO rating (user_id, scope, subject, value) VALUES
               (1, 'collection:2', 'rec:cd/7/01', -1), (1, 'collection:1', 'rec:cd/7/01', 1);",
        )
        .unwrap();
        let out = next(&conn, 1, &req(1, vec![])).unwrap().unwrap();
        assert_eq!(out["songs"], 34);
        conn.execute_batch(
            "DELETE FROM rating WHERE subject = 'rec:cd/7/01';
             DELETE FROM collection_album WHERE collection_id = 1 AND album_key = 'cd/7';",
        )
        .unwrap();
        // Collections go in once, and come out.
        change(&conn, 1, &[2, 99], true).unwrap();
        assert_eq!(sources(&conn, 1).unwrap().len(), 2);
        change(&conn, 1, &[2], false).unwrap();
        assert_eq!(sources(&conn, 1).unwrap()[0].name, "Top");
        change(&conn, 1, &[2], true).unwrap();
        // What's queued counts as just played: the next pick isn't that artist.
        for _ in 0..10 {
            let out = next(&conn, 1, &req(1, vec!["cd/3/01"])).unwrap().unwrap();
            assert!(!out["items"][0]["id"].as_str().unwrap().starts_with("cd/3/"));
        }
        // One collection alone, rated at its own level.
        let one = DjRequest {
            station: None,
            collection: Some(2),
            n: Some(5),
            upcoming: vec![],
        };
        let out = next(&conn, 1, &one).unwrap().unwrap();
        assert_eq!(
            (out["label"].as_str(), out["songs"].as_i64()),
            (Some("Rest"), Some(18))
        );
        assert_eq!(out["items"][0]["scope"], "collection:2");
        let none = DjRequest {
            station: Some(9),
            collection: None,
            n: None,
            upcoming: vec![],
        };
        assert!(next(&conn, 1, &none).unwrap().is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
