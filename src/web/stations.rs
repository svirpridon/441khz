//! DJ stations: ordered collections with shares, and the DJ that plays them. A station is
//! edited by its owner; everyone can see and play it, with their own ratings.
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
    share: u32,
    percent: u32,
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
    let mut v: Vec<Source> = conn
        .prepare(
            "SELECT c.id, c.name, ss.share, (SELECT count(*) FROM collection_album a WHERE a.collection_id = c.id)
             FROM station_source ss JOIN collection c ON c.id = ss.collection_id
             WHERE ss.station_id = ? ORDER BY ss.position",
        )?
        .query_map([station], |r| {
            Ok(Source {
                collection: r.get(0)?,
                name: r.get(1)?,
                share: r.get(2)?,
                percent: 0,
                albums: r.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let total: u32 = v.iter().map(|s| s.share).sum::<u32>().max(1);
    for s in &mut v {
        s.percent = ((s.share as f64 * 100.0) / total as f64).round() as u32;
    }
    Ok(v)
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
        .map(|c| c.track)
        .collect())
}

/// Every track in `collections` (index = position in the station), once each, with the
/// positions of the collections it's in.
fn candidates(conn: &Connection, collections: &[i64]) -> rusqlite::Result<Vec<Candidate>> {
    let pos: HashMap<i64, usize> = collections
        .iter()
        .enumerate()
        .map(|(i, &c)| (c, i))
        .collect();
    let marks = vec!["?"; collections.len()].join(",");
    let mut out: Vec<Candidate> = Vec::new();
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
        let tier = pos[&r.get::<_, i64>(6)?];
        if let Some(&i) = index.get(&track) {
            out[i].tiers.push(tier);
            continue;
        }
        index.insert(track.clone(), out.len());
        out.push(Candidate {
            track,
            subject: r.get(1)?,
            artist: r.get(2)?,
            album: r.get(3)?,
            work: r.get(4)?,
            title: r.get(5)?,
            tiers: vec![tier],
            rating: 0,
        });
    }
    Ok(out)
}

/// Fill in each candidate's rating: the station's, else the collection it counts in,
/// else general.
fn rate(
    conn: &Connection,
    user: i64,
    station: Option<i64>,
    collections: &[i64],
    cands: &mut [Candidate],
) -> rusqlite::Result<()> {
    let mut ratings: HashMap<(String, String), i64> = HashMap::new();
    let mut stmt = conn.prepare("SELECT scope, subject, value FROM rating WHERE user_id = ?")?;
    let mut rows = stmt.query([user])?;
    while let Some(r) = rows.next()? {
        ratings.insert((r.get(0)?, r.get(1)?), r.get(2)?);
    }
    // Where each song counts: its highest collection over every album it's on.
    let mut top: HashMap<&str, usize> = HashMap::new();
    for c in cands.iter() {
        let t = c.tiers.iter().copied().min().unwrap_or(0);
        top.entry(&c.subject)
            .and_modify(|x| *x = (*x).min(t))
            .or_insert(t);
    }
    let top: HashMap<String, usize> = top.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
    let station_scope = station.map(|s| Level::Station(s).scope());
    let main = super::lists::main_collection(conn, user)?;
    for c in cands.iter_mut() {
        let id = collections[top[&c.subject]];
        let coll = if Some(id) == main {
            String::new()
        } else {
            Level::Collection(id).scope()
        };
        let get = |scope: &str| {
            ratings
                .get(&(scope.to_string(), c.subject.clone()))
                .copied()
        };
        c.rating = station_scope
            .as_deref()
            .and_then(get)
            .or_else(|| get(&coll))
            .or_else(|| get(""))
            .unwrap_or(0);
    }
    Ok(())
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
    let (level, collections, shares): (Level, Vec<i64>, Vec<u32>) =
        match (req.station, req.collection) {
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
                    src.iter().map(|s| s.share).collect(),
                )
            }
            (None, Some(id)) => (Level::Collection(id), vec![id], vec![100]),
            (None, None) => return Ok(None),
        };
    let Some(label) = level.name(conn)? else {
        return Ok(None);
    };
    let level = level.for_user(conn, user)?;
    let mut cands = if collections.is_empty() {
        Vec::new()
    } else {
        candidates(conn, &collections)?
    };
    let station = match level {
        Level::Station(id) => Some(id),
        _ => None,
    };
    rate(conn, user, station, &collections, &mut cands)?;
    let st = dj::Station::new(&shares, cands);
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

pub async fn list(
    State(app): State<Shared>,
    user: User,
    Query(f): Query<Flash>,
) -> Result<Response, AppError> {
    let conn = app.db()?;
    let all = stations(&conn, &user)?;
    let colls = super::lists::collections(&conn, &user)?;
    let likes = super::strips::Likes::load(&conn, &user)?;
    let mut strips = HashMap::new();
    for s in &all {
        let src: Vec<(i64, u32)> = s.sources.iter().map(|x| (x.collection, x.share)).collect();
        strips.insert(
            s.id.to_string(),
            super::strips::station(&conn, &likes, s.id, &src)?,
        );
    }
    let ctx = minijinja::context! { section => "stations",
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
            "INSERT INTO station_source (station_id, collection_id, position, share)
             SELECT ?, id, 0, 100 FROM collection WHERE id = ?",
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
    let addable: Vec<_> = super::lists::collections(&conn, &user)?
        .into_iter()
        .filter(|c| !used.contains(&c.id))
        .collect();
    let ctx = minijinja::context! { section => "stations",
        user => Serde(&user), station => Serde(&st), addable => Serde(&addable), msg => f.msg, err => f.err,
    };
    Ok(app.render("station.html", ctx)?.into_response())
}

/// One edit of a station's list: `(collection, share)` in order.
fn apply(mut list: Vec<(i64, u32)>, action: &str, add: Option<i64>) -> Vec<(i64, u32)> {
    let was_default =
        list.iter().map(|x| x.1).collect::<Vec<_>>() == dj::default_shares(list.len());
    let find = |list: &[(i64, u32)], id: &str| {
        id.parse::<i64>()
            .ok()
            .and_then(|id| list.iter().position(|x| x.0 == id))
    };
    let (verb, arg) = action.split_once(':').unwrap_or((action, ""));
    let mut reshaped = true;
    match verb {
        "add" => {
            if let Some(c) = add.filter(|c| !list.iter().any(|x| x.0 == *c)) {
                let share = list.last().map_or(100, |x| (x.1 / 2).max(1));
                list.push((c, share));
            }
        }
        "remove" => {
            if let Some(i) = find(&list, arg) {
                list.remove(i);
            }
        }
        "up" => {
            if let Some(i) = find(&list, arg).filter(|&i| i > 0) {
                list.swap(i, i - 1);
            }
        }
        "down" => {
            if let Some(i) = find(&list, arg).filter(|&i| i + 1 < list.len()) {
                list.swap(i, i + 1);
            }
        }
        "reset" => {
            let d = dj::default_shares(list.len());
            list.iter_mut().zip(d).for_each(|(x, s)| x.1 = s);
            reshaped = false;
        }
        _ => reshaped = false,
    }
    // Untouched default shares stay "halving down the list" as the list changes.
    if reshaped && was_default {
        let d = dj::default_shares(list.len());
        list.iter_mut().zip(d).for_each(|(x, s)| x.1 = s);
    }
    list
}

/// The station editor's form: `action`, `name`, `add`, and `share:<collection>` fields.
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
    if action == "delete" {
        conn.execute("DELETE FROM station WHERE id = ?", [id])?;
        let msg = format!("Deleted the station {}.", st.name);
        return Ok(Redirect::to(&format!("/stations?msg={}", encode(&msg))).into_response());
    }
    let mut list: Vec<(i64, u32)> = st.sources.iter().map(|s| (s.collection, s.share)).collect();
    for (c, share) in &mut list {
        if let Some(v) = field(&format!("share:{c}")).and_then(|v| v.parse::<u32>().ok()) {
            *share = v.clamp(1, 1000);
        }
    }
    let add = field("add").and_then(|v| v.parse().ok());
    let list = apply(list, &action, add);
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if let Some(name) = field("name").filter(|n| !n.is_empty()) {
        tx.execute(
            "UPDATE station SET name = ? WHERE id = ?",
            params![name, id],
        )?;
    }
    tx.execute("DELETE FROM station_source WHERE station_id = ?", [id])?;
    for (i, (c, share)) in list.iter().enumerate() {
        tx.execute(
            "INSERT INTO station_source (station_id, collection_id, position, share)
             SELECT ?, id, ?, ? FROM collection WHERE id = ?",
            params![id, i as i64, share, c],
        )?;
    }
    tx.commit()?;
    let to = if action == "save" {
        format!("/stations/{id}?msg=Saved.")
    } else {
        format!("/stations/{id}")
    };
    Ok(Redirect::to(&to).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editing_keeps_default_shares_halving() {
        let l = apply(vec![(1, 100)], "add", Some(2));
        assert_eq!(l, vec![(1, 67), (2, 33)]);
        let l = apply(l, "add", Some(3));
        assert_eq!(l, vec![(1, 57), (2, 29), (3, 14)]);
        let l = apply(l, "up:3", None);
        assert_eq!(l, vec![(1, 57), (3, 29), (2, 14)]);
        // Your own shares move with their collections.
        let l = apply(vec![(1, 50), (2, 50)], "down:1", None);
        assert_eq!(l, vec![(2, 50), (1, 50)]);
        let l = apply(l, "add", Some(3));
        assert_eq!(l, vec![(2, 50), (1, 50), (3, 25)]);
        assert_eq!(apply(l.clone(), "add", Some(3)), l);
        let l = apply(l, "remove:1", None);
        assert_eq!(l, vec![(2, 50), (3, 25)]);
        assert_eq!(apply(l, "reset", None), vec![(2, 67), (3, 33)]);
    }

    #[test]
    fn the_dj_plays_a_station() {
        let dir = std::env::temp_dir().join(format!("khz-dj-test-{}", std::process::id()));
        let conn = crate::db::open(&dir.join("t.db")).unwrap();
        conn.execute_batch(
            "INSERT INTO user (name, password_hash) VALUES ('a', 'x');
             INSERT INTO collection (id, name, owner) VALUES (1, 'Top', 1), (2, 'Rest', 1);
             INSERT INTO station (id, name, owner) VALUES (1, 'Evening', 1);
             INSERT INTO station_source VALUES (1, 1, 0, 50), (1, 2, 1, 50);",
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
