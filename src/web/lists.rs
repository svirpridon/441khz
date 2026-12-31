//! Collections (chosen sets of albums, in SQLite) and playlists (ordered tracks, M3U8
//! files). Everyone sees and plays all of both. A collection is edited by its owner, or
//! by anyone when it's public; a playlist by its owner. Admins can edit everything.

use super::auth::User;
use super::library::encode;
use super::{AppError, Shared, not_found};
use crate::playlist::{self, Entry};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::{Form, Json};
use minijinja::value::Serde;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::json;

/// What the player needs per track.
#[derive(Serialize, Clone)]
pub struct Item {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub cover: Option<String>,
    pub seconds: f64,
}

pub const ITEM_SELECT: &str = "SELECT t.id, coalesce(t.title, ''), coalesce(t.artist, ''), coalesce(d.album, d.folder),
        CASE WHEN d.cover IS NOT NULL THEN '/thumb/' || d.folder || '?v=' || substr(d.fingerprint, 1, 8) END,
        coalesce(t.samples, 0) * 1.0 / coalesce(t.sample_rate, 44100)
     FROM track t JOIN disc d ON d.folder = t.folder";

pub fn item(r: &rusqlite::Row) -> rusqlite::Result<Item> {
    Ok(Item {
        id: r.get(0)?,
        title: r.get(1)?,
        artist: r.get(2)?,
        album: r.get(3)?,
        cover: r.get(4)?,
        seconds: r.get(5)?,
    })
}

/// An album's tracks for the player, in disc and track order.
pub fn album_items(conn: &Connection, key: &str) -> anyhow::Result<Vec<Item>> {
    Ok(conn
        .prepare(&format!(
            "{ITEM_SELECT} WHERE coalesce(d.release_id, d.folder) = ? ORDER BY d.medium, d.folder, t.position, t.segment"
        ))?
        .query_map([key], item)?
        .collect::<rusqlite::Result<_>>()?)
}

fn forbidden() -> Response {
    (StatusCode::FORBIDDEN, "You can't change that.").into_response()
}

/// Back to where the form came from (same-site paths only), with a message.
fn back(to: Option<&str>, msg: Result<String, String>) -> Response {
    let to = match to {
        Some(t) if t.starts_with('/') && !t.starts_with("//") => t,
        _ => "/collections",
    };
    let sep = if to.contains('?') { '&' } else { '?' };
    let q = match msg {
        Ok(m) => format!("msg={}", encode(&m)),
        Err(e) => format!("err={}", encode(&e)),
    };
    Redirect::to(&format!("{to}{sep}{q}")).into_response()
}

// ---------- collections ----------

#[derive(Serialize, Clone)]
pub struct Coll {
    pub id: i64,
    pub name: String,
    pub owner: Option<String>,
    pub albums: i64,
    pub editable: bool,
    pub mine: bool,
    /// The user's own "My music": rating while playing it is general.
    pub main: bool,
}

/// Every collection: yours, then public ones, then everyone else's.
pub fn collections(conn: &Connection, user: &User) -> anyhow::Result<Vec<Coll>> {
    Ok(conn
        .prepare(
            "SELECT c.id, c.name, u.name, c.owner, (SELECT count(*) FROM collection_album a WHERE a.collection_id = c.id), c.main
             FROM collection c LEFT JOIN user u ON u.id = c.owner
             ORDER BY CASE WHEN c.owner = ?1 THEN 0 WHEN c.owner IS NULL THEN 1 ELSE 2 END, lower(c.name)",
        )?
        .query_map([user.id], |r| {
            let owner_id: Option<i64> = r.get(3)?;
            Ok(Coll {
                id: r.get(0)?,
                name: r.get(1)?,
                owner: r.get(2)?,
                albums: r.get(4)?,
                editable: user.admin || owner_id.is_none() || owner_id == Some(user.id),
                mine: owner_id == Some(user.id),
                main: owner_id == Some(user.id) && r.get::<_, i64>(5)? == 1,
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

/// The user's main collection (the Library), which the home tab shows.
pub fn main_collection(conn: &Connection, user: i64) -> rusqlite::Result<Option<i64>> {
    use rusqlite::OptionalExtension;
    conn.query_row(
        "SELECT id FROM collection WHERE owner = ? AND main = 1 ORDER BY id LIMIT 1",
        [user],
        |r| r.get(0),
    )
    .optional()
}

pub fn collection(conn: &Connection, user: &User, id: i64) -> anyhow::Result<Option<Coll>> {
    Ok(collections(conn, user)?.into_iter().find(|c| c.id == id))
}

pub async fn list(State(app): State<Shared>, user: User) -> Result<Response, AppError> {
    let conn = app.db()?;
    let colls = collections(&conn, &user)?;
    // What each guide has left, for the list.
    let mut sorting = std::collections::BTreeMap::new();
    for c in &colls {
        if let Some(n) = super::guide::to_sort(&conn, &user, c.id)? {
            sorting.insert(c.id.to_string(), n);
        }
    }
    let likes = super::strips::Likes::load(&conn, &user)?;
    let mut strips = std::collections::HashMap::new();
    for c in &colls {
        strips.insert(
            c.id.to_string(),
            super::strips::collection(&conn, &likes, c.id, c.main)?,
        );
    }
    let ctx = minijinja::context! { section => "collections", user => Serde(&user), collections => Serde(&colls), sorting => Serde(&sorting), strips => Serde(&strips) };
    Ok(app.render("collections.html", ctx)?.into_response())
}

#[derive(Deserialize)]
pub struct CreateForm {
    name: String,
    public: Option<String>,
}

fn create_collection(
    conn: &Connection,
    user: &User,
    name: &str,
    public: bool,
) -> anyhow::Result<i64> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 100 {
        anyhow::bail!("a collection name must be 1–100 characters");
    }
    conn.execute(
        "INSERT INTO collection (name, owner) VALUES (?, ?)",
        params![name, (!public).then_some(user.id)],
    )?;
    Ok(conn.last_insert_rowid())
}

pub async fn create(
    State(app): State<Shared>,
    user: User,
    Form(f): Form<CreateForm>,
) -> Result<Response, AppError> {
    let conn = app.db()?;
    match create_collection(&conn, &user, &f.name, f.public.is_some()) {
        Ok(id) => Ok(Redirect::to(&format!("/collection/{id}")).into_response()),
        Err(e) => Ok(back(Some("/collections"), Err(format!("{e:#}")))),
    }
}

/// `collection` (an id, or `new` with `new_name`), `album` (repeated), `back`.
pub async fn add(
    State(app): State<Shared>,
    user: User,
    Form(fields): Form<Vec<(String, String)>>,
) -> Result<Response, AppError> {
    let get = |k: &str| fields.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
    let albums: Vec<&str> = fields
        .iter()
        .filter(|(k, _)| k == "album")
        .map(|(_, v)| v.as_str())
        .collect();
    let back_to = get("back");
    if albums.is_empty() {
        return Ok(back(back_to, Err("Tick some albums first.".into())));
    }
    let conn = app.db()?;
    let id = match get("collection") {
        Some("new") => {
            match create_collection(&conn, &user, get("new_name").unwrap_or(""), false) {
                Ok(id) => id,
                Err(e) => return Ok(back(back_to, Err(format!("{e:#}")))),
            }
        }
        Some(id) => id.parse::<i64>().unwrap_or(-1),
        None => -1,
    };
    let Some(c) = collection(&conn, &user, id)? else {
        return Ok(back(back_to, Err("Pick a collection.".into())));
    };
    if !c.editable {
        return Ok(forbidden());
    }
    let mut added = 0;
    for a in &albums {
        added += conn.execute(
            "INSERT OR IGNORE INTO collection_album (collection_id, album_key) VALUES (?, ?)",
            params![id, a],
        )?;
    }
    let msg = format!(
        "Added {added} album{} to {}.",
        if added == 1 { "" } else { "s" },
        c.name
    );
    Ok(back(back_to, Ok(msg)))
}

pub async fn remove(
    State(app): State<Shared>,
    user: User,
    Form(fields): Form<Vec<(String, String)>>,
) -> Result<Response, AppError> {
    let get = |k: &str| fields.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
    // On a collection's own page the form also has the "add to" menu named `collection`;
    // `collection_here` is the one being removed from.
    let id = get("collection_here")
        .or(get("collection"))
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(-1);
    let conn = app.db()?;
    let Some(c) = collection(&conn, &user, id)? else {
        return Ok(not_found());
    };
    if !c.editable {
        return Ok(forbidden());
    }
    let mut removed = 0;
    for (_, a) in fields.iter().filter(|(k, _)| k == "album") {
        removed += conn.execute(
            "DELETE FROM collection_album WHERE collection_id = ? AND album_key = ?",
            params![id, a],
        )?;
    }
    Ok(back(
        get("back"),
        Ok(format!("Removed {removed} from {}.", c.name)),
    ))
}

#[derive(Deserialize)]
pub struct ManageForm {
    action: String,
    name: Option<String>,
}

pub async fn manage(
    State(app): State<Shared>,
    user: User,
    Path(id): Path<i64>,
    Form(f): Form<ManageForm>,
) -> Result<Response, AppError> {
    let conn = app.db()?;
    let Some(c) = collection(&conn, &user, id)? else {
        return Ok(not_found());
    };
    if !c.editable {
        return Ok(forbidden());
    }
    match f.action.as_str() {
        "rename" => {
            let name = f.name.unwrap_or_default();
            let name = name.trim();
            if name.is_empty() {
                return Ok(back(
                    Some(&format!("/collection/{id}")),
                    Err("The name is empty.".into()),
                ));
            }
            conn.execute(
                "UPDATE collection SET name = ? WHERE id = ?",
                params![name, id],
            )?;
            Ok(back(
                Some(&format!("/collection/{id}")),
                Ok("Renamed.".into()),
            ))
        }
        // Only the owner (or an admin) may change who owns it.
        "public" if c.mine || user.admin => {
            conn.execute("UPDATE collection SET owner = NULL WHERE id = ?", [id])?;
            Ok(back(
                Some(&format!("/collection/{id}")),
                Ok("Now public: anyone can edit it.".into()),
            ))
        }
        "delete" => {
            conn.execute("DELETE FROM collection WHERE id = ?", [id])?;
            Ok(back(
                Some("/collections"),
                Ok(format!("Deleted {}.", c.name)),
            ))
        }
        _ => Ok(StatusCode::BAD_REQUEST.into_response()),
    }
}

#[derive(Deserialize)]
pub struct TracksQuery {
    shuffle: Option<String>,
}

/// The tracks of a collection, for the player. Albums in artist order, or shuffled.
pub async fn collection_tracks(
    State(app): State<Shared>,
    _user: User,
    Path(id): Path<i64>,
    Query(q): Query<TracksQuery>,
) -> Result<Response, AppError> {
    let conn = app.db()?;
    let order = if q.shuffle.is_some() {
        "random()"
    } else {
        "lower(coalesce(d.albumartistsort, d.albumartist, '')), d.date, coalesce(d.release_id, d.folder), d.medium, t.position, t.segment"
    };
    let items: Vec<Item> = conn
        .prepare(&format!(
            "{ITEM_SELECT} WHERE coalesce(d.release_id, d.folder) IN (SELECT album_key FROM collection_album WHERE collection_id = ?)
             ORDER BY {order} LIMIT 5000"
        ))?
        .query_map([id], item)?
        .collect::<rusqlite::Result<_>>()?;
    Ok(Json(items).into_response())
}

// ---------- playlists ----------

#[derive(Serialize)]
struct PlaylistCard {
    owner: String,
    name: String,
    tracks: usize,
    mine: bool,
    strip: Vec<String>,
}

pub async fn playlists(State(app): State<Shared>, user: User) -> Result<Response, AppError> {
    let lib = &app.cfg.library;
    let conn = app.db()?;
    let mut cards = Vec::new();
    for owner in playlist::owners(lib)? {
        for name in playlist::list(lib, &owner)? {
            let entries = playlist::read(lib, &owner, &name).unwrap_or_default();
            let items: Vec<Item> = entries
                .iter()
                .map(|e| resolve(&conn, e))
                .collect::<anyhow::Result<Vec<_>>>()?
                .into_iter()
                .flatten()
                .collect();
            cards.push(PlaylistCard {
                mine: owner == user.name,
                owner: owner.clone(),
                name,
                tracks: entries.len(),
                strip: super::strips::playlist(&conn, &items)?,
            });
        }
    }
    cards.sort_by_key(|c| (!c.mine, c.owner.to_lowercase(), c.name.to_lowercase()));
    let ctx = minijinja::context! { section => "playlists", user => Serde(&user), playlists => Serde(&cards) };
    Ok(app.render("playlists.html", ctx)?.into_response())
}

/// An entry as the index knows it now: by our ID, else by file (and start, for segments).
pub fn resolve(conn: &Connection, e: &Entry) -> anyhow::Result<Option<Item>> {
    if let Some(id) = &e.id
        && let Some(i) = conn
            .query_row(&format!("{ITEM_SELECT} WHERE t.id = ?"), [id], item)
            .optional()?
    {
        return Ok(Some(i));
    }
    let start = e.start.map(|s| (s * 44_100.0).round() as i64);
    Ok(conn
        .query_row(
            &format!("{ITEM_SELECT} WHERE t.file = ?1 ORDER BY (coalesce(t.start_sample, 0) = coalesce(?2, 0)) DESC, t.segment LIMIT 1"),
            params![e.file, start],
            item,
        )
        .optional()?)
}

/// A playlist's tracks for the player (Play on its card).
pub async fn playlist_tracks(
    State(app): State<Shared>,
    _user: User,
    Path((owner, name)): Path<(String, String)>,
) -> Result<Response, AppError> {
    let Ok(entries) = playlist::read(&app.cfg.library, &owner, &name) else {
        return Ok(not_found());
    };
    let conn = app.db()?;
    let items: Vec<Item> = entries
        .iter()
        .map(|e| resolve(&conn, e))
        .collect::<anyhow::Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect();
    Ok(Json(items).into_response())
}

#[derive(Serialize)]
struct Row {
    item: Option<Item>,
    title: String,
}

#[derive(Deserialize)]
pub struct Flash {
    msg: Option<String>,
    err: Option<String>,
}

pub async fn playlist_page(
    State(app): State<Shared>,
    user: User,
    Path((owner, name)): Path<(String, String)>,
    Query(flash): Query<Flash>,
) -> Result<Response, AppError> {
    let Ok(entries) = playlist::read(&app.cfg.library, &owner, &name) else {
        return Ok(not_found());
    };
    let conn = app.db()?;
    let rows: Vec<Row> = entries
        .iter()
        .map(|e| {
            Ok(Row {
                item: resolve(&conn, e)?,
                title: e.title.clone(),
            })
        })
        .collect::<anyhow::Result<_>>()?;
    let queue: Vec<&Item> = rows.iter().filter_map(|r| r.item.as_ref()).collect();
    let total: f64 = queue.iter().map(|i| i.seconds).sum();
    let editable = user.admin || owner == user.name;
    let ctx = minijinja::context! { section => "playlists",
        user => Serde(&user), owner, name, rows => Serde(&rows), queue => Serde(&queue), total, editable,
        msg => flash.msg, err => flash.err,
    };
    Ok(app.render("playlist.html", ctx)?.into_response())
}

#[derive(Deserialize)]
pub struct PlaylistForm {
    action: String,
    i: Option<usize>,
    name: Option<String>,
}

pub async fn playlist_edit(
    State(app): State<Shared>,
    user: User,
    Path((owner, name)): Path<(String, String)>,
    Form(f): Form<PlaylistForm>,
) -> Result<Response, AppError> {
    if !(user.admin || owner == user.name) {
        return Ok(forbidden());
    }
    let lib = app.cfg.library.clone();
    let here = format!("/playlist/{}/{}", encode(&owner), encode(&name));
    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<(String, String)> {
        let _guard = app.writer.lock().unwrap_or_else(|p| p.into_inner());
        let mut es = playlist::read(&lib, &owner, &name)?;
        let n = es.len();
        match (f.action.as_str(), f.i) {
            ("up", Some(i)) if i > 0 && i < n => es.swap(i - 1, i),
            ("down", Some(i)) if i + 1 < n => es.swap(i, i + 1),
            ("remove", Some(i)) if i < n => {
                es.remove(i);
            }
            ("rename", _) => {
                let new = playlist::check_name(f.name.as_deref().unwrap_or(""))?;
                if playlist::path(&lib, &owner, &new)?.exists() {
                    anyhow::bail!("{new} already exists");
                }
                std::fs::rename(
                    playlist::path(&lib, &owner, &name)?,
                    playlist::path(&lib, &owner, &new)?,
                )?;
                return Ok((
                    format!("/playlist/{}/{}", encode(&owner), encode(&new)),
                    "Renamed.".into(),
                ));
            }
            ("delete", _) => {
                std::fs::remove_file(playlist::path(&lib, &owner, &name)?)?;
                return Ok(("/playlists".into(), format!("Deleted {name}.")));
            }
            _ => anyhow::bail!("nothing to do"),
        }
        playlist::write(&lib, &owner, &name, &es)?;
        Ok((
            format!("/playlist/{}/{}", encode(&owner), encode(&name)),
            "Saved.".into(),
        ))
    })
    .await?;
    Ok(match result {
        Ok((to, msg)) => back(Some(&to), Ok(msg)),
        Err(e) => back(Some(&here), Err(format!("{e:#}"))),
    })
}

/// Entries for track IDs, in the order given; unknown IDs are skipped.
fn entries_for(conn: &Connection, ids: &[String]) -> anyhow::Result<Vec<Entry>> {
    let mut out = Vec::new();
    for id in ids {
        let row: Option<(String, String, String, i64, i64, Option<i64>, Option<i64>)> = conn
            .query_row(
                "SELECT file, coalesce(title, ''), coalesce(artist, ''), coalesce(samples, 0), coalesce(sample_rate, 44100),
                        start_sample, end_sample FROM track WHERE id = ?",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
            )
            .optional()?;
        let Some((file, title, artist, samples, rate, start, end)) = row else {
            continue;
        };
        let rate = rate.max(1) as f64;
        out.push(Entry {
            id: Some(id.clone()),
            file,
            title: if artist.is_empty() {
                title
            } else {
                format!("{artist} - {title}")
            },
            seconds: Some(samples as f64 / rate),
            start: start.map(|s| s as f64 / rate),
            stop: end.map(|s| s as f64 / rate),
        });
    }
    Ok(out)
}

#[derive(Deserialize)]
pub struct SaveQueue {
    name: String,
    ids: Vec<String>,
    /// Replace an existing playlist of that name instead of appending to it.
    #[serde(default)]
    replace: bool,
}

/// Save tracks (the player's queue) as one of your playlists: new, appended or replaced.
pub async fn save_queue(
    State(app): State<Shared>,
    user: User,
    Json(b): Json<SaveQueue>,
) -> Result<Response, AppError> {
    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<(String, String)> {
        let _guard = app.writer.lock().unwrap_or_else(|p| p.into_inner());
        let name = playlist::check_name(&b.name)?;
        let conn = app.db()?;
        let new = entries_for(&conn, &b.ids)?;
        let lib = &app.cfg.library;
        let exists = playlist::path(lib, &user.name, &name)?.exists();
        let mut es = if exists && !b.replace {
            playlist::read(lib, &user.name, &name)?
        } else {
            Vec::new()
        };
        let n = new.len();
        es.extend(new);
        playlist::write(lib, &user.name, &name, &es)?;
        let verb = if !exists {
            "Created"
        } else if b.replace {
            "Replaced"
        } else {
            "Added to"
        };
        Ok((
            format!("/playlist/{}/{}", encode(&user.name), encode(&name)),
            format!("{verb} {name} ({n} tracks)."),
        ))
    })
    .await?;
    Ok(match result {
        Ok((url, message)) => {
            Json(json!({ "ok": true, "message": message, "url": url })).into_response()
        }
        Err(e) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "ok": false, "message": format!("{e:#}") })),
        )
            .into_response(),
    })
}

/// Your playlists' names, for "add to playlist" menus.
pub async fn my_playlists(State(app): State<Shared>, user: User) -> Result<Response, AppError> {
    Ok(Json(playlist::list(&app.cfg.library, &user.name)?).into_response())
}
