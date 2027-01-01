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
    /// Opens as a list of songs rather than albums.
    pub songs: bool,
    /// How many songs, for those.
    pub tracks: i64,
    pub editable: bool,
    pub mine: bool,
    /// The user's own "My music": rating while playing it is general.
    pub main: bool,
}

/// Every collection: yours, then public ones, then everyone else's.
pub fn collections(conn: &Connection, user: &User) -> anyhow::Result<Vec<Coll>> {
    Ok(conn
        .prepare(
            "SELECT c.id, c.name, u.name, c.owner, (SELECT count(*) FROM collection_album a WHERE a.collection_id = c.id), c.main, c.songs,
                    CASE WHEN c.songs THEN (SELECT count(*) FROM collection_track ct WHERE ct.collection_id = c.id) ELSE 0 END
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
                songs: r.get(6)?,
                tracks: r.get(7)?,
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

#[derive(Deserialize)]
pub struct ListQuery {
    q: Option<String>,
    msg: Option<String>,
    err: Option<String>,
}

pub async fn list(
    State(app): State<Shared>,
    user: User,
    Query(lq): Query<ListQuery>,
) -> Result<Response, AppError> {
    let conn = app.db()?;
    let colls = collections(&conn, &user)?;
    // What each guide has left, for the list.
    let mut sorting = std::collections::BTreeMap::new();
    for c in &colls {
        if let Some(n) = super::guide::to_sort(&conn, &user, c.id)? {
            sorting.insert(c.id.to_string(), n);
        }
    }
    let mut strips = std::collections::HashMap::new();
    for c in &colls {
        strips.insert(c.id.to_string(), super::strips::collection(&conn, c.id)?);
    }
    let q = lq.q.unwrap_or_default().trim().to_string();
    // Searching: the collections whose name matches or that hold a match, and what it is.
    let hits: std::collections::HashMap<String, super::find::Hits> =
        super::find::in_collections(&conn, &q)?
            .into_iter()
            .map(|(id, h)| (id.to_string(), h))
            .collect();
    let ctx = minijinja::context! { section => "collections", user => Serde(&user), collections => Serde(&colls), sources => Serde(&colls), sorting => Serde(&sorting), strips => Serde(&strips),
    q, hits => Serde(&hits), msg => lq.msg, err => lq.err };
    Ok(app.render("collections.html", ctx)?.into_response())
}

#[derive(Deserialize)]
pub struct CreateForm {
    name: String,
    public: Option<String>,
    /// Made of single songs.
    songs: Option<String>,
    /// Fill it with a guide from: `library` (the whole catalog) or a collection id.
    source: Option<String>,
}

fn create_collection(
    conn: &Connection,
    user: &User,
    name: &str,
    public: bool,
    songs: bool,
) -> anyhow::Result<i64> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 100 {
        anyhow::bail!("a collection name must be 1–100 characters");
    }
    conn.execute(
        "INSERT INTO collection (name, owner, songs) VALUES (?, ?, ?)",
        params![name, (!public).then_some(user.id), songs],
    )?;
    Ok(conn.last_insert_rowid())
}

pub async fn create(
    State(app): State<Shared>,
    user: User,
    Form(f): Form<CreateForm>,
) -> Result<Response, AppError> {
    let conn = app.db()?;
    let source = match f.source.as_deref().unwrap_or("") {
        "" => None,
        "library" => Some(None),
        s => match s
            .parse::<i64>()
            .ok()
            .and_then(|n| collection(&conn, &user, n).ok().flatten())
        {
            Some(c) => Some(Some(c.id)),
            None => {
                return Ok(back(
                    Some("/collections"),
                    Err("Pick a source collection.".into()),
                ));
            }
        },
    };
    match create_collection(
        &conn,
        &user,
        &f.name,
        f.public.is_some(),
        f.songs.as_deref() == Some("1"),
    ) {
        // A guide from a source: start sorting it right away.
        Ok(id) if source.is_some() => {
            conn.execute(
                "UPDATE collection SET guided = 1, source_id = ?, guide_since = datetime('now') WHERE id = ?",
                params![source.flatten(), id],
            )?;
            Ok(Redirect::to(&format!("/guide/{id}")).into_response())
        }
        Ok(id) => Ok(Redirect::to(&format!("/collection/{id}")).into_response()),
        Err(e) => Ok(back(Some("/collections"), Err(format!("{e:#}")))),
    }
}

/// Is `track` covered by one of `picks`? A pick of `<folder>/07` covers its segments.
fn covered(track: &str, picks: &[String]) -> bool {
    picks.iter().any(|p| {
        track == p
            || track
                .strip_prefix(p.as_str())
                .is_some_and(|rest| rest.starts_with('.'))
    })
}

/// An album's tracks, its collection state: in it at all, and its picks (empty = all).
pub struct AlbumState {
    key: String,
    tracks: Vec<String>,
    member: bool,
    picks: Vec<String>,
}

impl AlbumState {
    /// Holding only some of the album: does it play this track?
    pub fn leaves_out(&self, track: &str) -> bool {
        self.member && !self.picks.is_empty() && !covered(track, &self.picks)
    }
}

/// Put the album in the collection holding exactly these of its tracks (all of them: the
/// whole album). `false` if none of them is on it.
pub fn set_tracks(
    conn: &Connection,
    coll: i64,
    key: &str,
    want: &[&str],
) -> rusqlite::Result<bool> {
    let st = album_state(conn, coll, key)?;
    let picks: Vec<&String> = st
        .tracks
        .iter()
        .filter(|t| want.contains(&t.as_str()))
        .collect();
    if picks.is_empty() {
        return Ok(false);
    }
    conn.execute(
        "INSERT OR IGNORE INTO collection_album (collection_id, album_key) VALUES (?, ?)",
        params![coll, key],
    )?;
    let whole = picks.len() == st.tracks.len();
    set_picks(conn, coll, key, if whole { &[] } else { &picks })?;
    Ok(true)
}

pub fn album_state(conn: &Connection, coll: i64, key: &str) -> rusqlite::Result<AlbumState> {
    let tracks: Vec<String> = conn
        .prepare(
            "SELECT t.id FROM track t JOIN disc d ON d.folder = t.folder
             WHERE coalesce(d.release_id, d.folder) = ? ORDER BY d.medium, d.folder, t.position, t.segment",
        )?
        .query_map([key], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let member = conn
        .query_row(
            "SELECT 1 FROM collection_album WHERE collection_id = ? AND album_key = ?",
            params![coll, key],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    let mut picks: Vec<String> = conn
        .prepare("SELECT track_id FROM collection_pick WHERE collection_id = ? AND album_key = ?")?
        .query_map(params![coll, key], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    // Picks whose track has gone don't count; none left is the whole album.
    picks.retain(|p| tracks.iter().any(|t| covered(t, std::slice::from_ref(p))));
    Ok(AlbumState {
        key: key.to_string(),
        tracks,
        member,
        picks,
    })
}

/// Make the album's picks exactly `picks` (empty: the whole album).
pub fn set_picks(
    conn: &Connection,
    coll: i64,
    key: &str,
    picks: &[&String],
) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM collection_pick WHERE collection_id = ? AND album_key = ?",
        params![coll, key],
    )?;
    for p in picks {
        conn.execute(
            "INSERT OR IGNORE INTO collection_pick (collection_id, album_key, track_id) VALUES (?, ?, ?)",
            params![coll, key, p],
        )?;
    }
    Ok(())
}

/// Ticked tracks, grouped by album (in the order first seen).
fn by_album(conn: &Connection, tracks: &[&str]) -> rusqlite::Result<Vec<(String, Vec<String>)>> {
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    for t in tracks {
        let key: Option<String> = conn
            .query_row(
                "SELECT coalesce(d.release_id, d.folder) FROM track t JOIN disc d ON d.folder = t.folder WHERE t.id = ?",
                [t],
                |r| r.get(0),
            )
            .optional()?;
        let Some(key) = key else { continue };
        match out.iter_mut().find(|(k, _)| *k == key) {
            Some((_, v)) => v.push(t.to_string()),
            None => out.push((key, vec![t.to_string()])),
        }
    }
    Ok(out)
}

/// Add some tracks of albums to a collection. An album not in it joins with those
/// tracks only; one with picks gains them; one that's whole stays whole. Ticking every
/// track makes it whole. Returns (tracks added, albums already whole).
pub fn add_tracks(
    conn: &Connection,
    coll: i64,
    tracks: &[&str],
) -> rusqlite::Result<(usize, usize)> {
    let (mut added, mut whole) = (0, 0);
    for (key, ticked) in by_album(conn, tracks)? {
        let st = album_state(conn, coll, &key)?;
        if st.member && st.picks.is_empty() {
            whole += 1;
            continue;
        }
        let before: Vec<&String> = st
            .tracks
            .iter()
            .filter(|t| st.member && covered(t, &st.picks))
            .collect();
        let mut picks: Vec<String> = st.picks.clone();
        picks.extend(ticked);
        let after: Vec<&String> = st.tracks.iter().filter(|t| covered(t, &picks)).collect();
        added += after.len() - before.len();
        if !st.member {
            conn.execute(
                "INSERT INTO collection_album (collection_id, album_key) VALUES (?, ?)",
                params![coll, st.key],
            )?;
        }
        if after.len() == st.tracks.len() {
            set_picks(conn, coll, &st.key, &[])?;
        } else {
            set_picks(conn, coll, &st.key, &after)?;
        }
    }
    Ok((added, whole))
}

/// Take some tracks of albums out of a collection: a whole album keeps the other
/// tracks; with none left, the album leaves. Returns the number of tracks taken out.
pub fn remove_tracks(conn: &Connection, coll: i64, tracks: &[&str]) -> rusqlite::Result<usize> {
    let mut removed = 0;
    for (key, ticked) in by_album(conn, tracks)? {
        let st = album_state(conn, coll, &key)?;
        if !st.member {
            continue;
        }
        let now: Vec<&String> = st
            .tracks
            .iter()
            .filter(|t| st.picks.is_empty() || covered(t, &st.picks))
            .collect();
        let left: Vec<&String> = now
            .iter()
            .copied()
            .filter(|t| !ticked.contains(t))
            .collect();
        removed += now.len() - left.len();
        if left.is_empty() {
            conn.execute(
                "DELETE FROM collection_album WHERE collection_id = ? AND album_key = ?",
                params![coll, st.key],
            )?;
        } else if left.len() < now.len() {
            set_picks(conn, coll, &st.key, &left)?;
        }
    }
    Ok(removed)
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
    let tracks: Vec<&str> = fields
        .iter()
        .filter(|(k, _)| k == "track")
        .map(|(_, v)| v.as_str())
        .collect();
    let back_to = get("back");
    if albums.is_empty() && tracks.is_empty() {
        return Ok(back(back_to, Err("Tick something first.".into())));
    }
    let conn = app.db()?;
    let id = match get("collection") {
        Some("new") => {
            match create_collection(
                &conn,
                &user,
                get("new_name").unwrap_or(""),
                false,
                !tracks.is_empty(),
            ) {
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
    if !tracks.is_empty() {
        let (added, whole) = add_tracks(&conn, id, &tracks)?;
        let msg = if added == 0 && whole > 0 {
            format!("{} already has the whole album.", c.name)
        } else {
            format!(
                "Added {added} track{} to {}.",
                if added == 1 { "" } else { "s" },
                c.name
            )
        };
        return Ok(back(back_to, Ok(msg)));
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
    let tracks: Vec<&str> = fields
        .iter()
        .filter(|(k, _)| k == "track")
        .map(|(_, v)| v.as_str())
        .collect();
    if !tracks.is_empty() {
        let n = remove_tracks(&conn, id, &tracks)?;
        return Ok(back(
            get("back"),
            Ok(format!(
                "Took {n} track{} out of {}.",
                if n == 1 { "" } else { "s" },
                c.name
            )),
        ));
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
        "by_song" | "by_album" => {
            conn.execute(
                "UPDATE collection SET songs = ? WHERE id = ?",
                params![f.action == "by_song", id],
            )?;
            Ok(Redirect::to(&format!("/collection/{id}")).into_response())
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

/// The tracks of a collection, for the player: albums in artist order (a collection of
/// songs: by title), or shuffled.
pub async fn collection_tracks(
    State(app): State<Shared>,
    _user: User,
    Path(id): Path<i64>,
    Query(q): Query<TracksQuery>,
) -> Result<Response, AppError> {
    let conn = app.db()?;
    let by_song: bool = conn
        .query_row("SELECT songs FROM collection WHERE id = ?", [id], |r| {
            r.get(0)
        })
        .optional()?
        .unwrap_or(false);
    let order = if q.shuffle.is_some() {
        "random()"
    } else if by_song {
        super::songs::BY_TITLE
    } else {
        "lower(coalesce(d.albumartistsort, d.albumartist, '')), d.date, coalesce(d.release_id, d.folder), d.medium, t.position, t.segment"
    };
    let items: Vec<Item> = conn
        .prepare(&format!(
            "{ITEM_SELECT} WHERE t.id IN (SELECT track_id FROM collection_track WHERE collection_id = ?)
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
    /// What in it matches the search.
    hits: Option<super::find::Hits>,
}

pub async fn playlists(
    State(app): State<Shared>,
    user: User,
    Query(lq): Query<ListQuery>,
) -> Result<Response, AppError> {
    let lib = &app.cfg.library;
    let conn = app.db()?;
    let q = lq.q.unwrap_or_default().trim().to_string();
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
                hits: super::find::in_items(&items, &q),
                mine: owner == user.name,
                owner: owner.clone(),
                name,
                tracks: entries.len(),
                strip: super::strips::playlist(&conn, &items)?,
            });
        }
    }
    cards.sort_by_key(|c| (!c.mine, c.owner.to_lowercase(), c.name.to_lowercase()));
    let ctx = minijinja::context! { section => "playlists", user => Serde(&user), playlists => Serde(&cards), q, msg => lq.msg, err => lq.err };
    Ok(app.render("playlists.html", ctx)?.into_response())
}

#[derive(Deserialize)]
pub struct NewPlaylist {
    name: String,
}

/// A new, empty playlist of yours.
pub async fn create_playlist(
    State(app): State<Shared>,
    user: User,
    Form(f): Form<NewPlaylist>,
) -> Result<Response, AppError> {
    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<String> {
        let _guard = app.writer.lock().unwrap_or_else(|p| p.into_inner());
        let lib = &app.cfg.library;
        let name = playlist::check_name(&f.name)?;
        if playlist::path(lib, &user.name, &name)?.exists() {
            anyhow::bail!("You already have a playlist called {name}.");
        }
        playlist::write(lib, &user.name, &name, &[])?;
        Ok(format!(
            "/playlist/{}/{}",
            encode(&user.name),
            encode(&name)
        ))
    })
    .await?;
    Ok(match result {
        Ok(to) => Redirect::to(&to).into_response(),
        Err(e) => back(Some("/playlists"), Err(format!("{e:#}"))),
    })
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Album R (two discs: a/01–a/03, b/01 with a/02 split into a/02.1, a/02.2) and album c/x.
    fn db(tag: &str) -> (std::path::PathBuf, Connection) {
        let dir = std::env::temp_dir().join(format!("khz-picks-{tag}-{}", std::process::id()));
        let conn = crate::db::open(&dir.join("t.db")).unwrap();
        conn.execute_batch(
            "INSERT INTO user (name, password_hash) VALUES ('u', 'x');
             INSERT INTO collection (id, name, owner) VALUES (1, 'C', 1), (2, 'D', 1);
             INSERT INTO disc (folder, media, release_id, medium, fingerprint) VALUES
               ('a', 'cd', 'R', 1, ''), ('b', 'cd', 'R', 2, ''), ('x', 'cd', NULL, 1, '');
             INSERT INTO track (id, folder, position, segment, file, tags) VALUES
               ('a/01', 'a', 1, NULL, 'a/01.flac', '{}'),
               ('a/02.1', 'a', 2, 1, 'a/02.flac', '{}'), ('a/02.2', 'a', 2, 2, 'a/02.flac', '{}'),
               ('a/03', 'a', 3, NULL, 'a/03.flac', '{}'),
               ('b/01', 'b', 1, NULL, 'b/01.flac', '{}'),
               ('x/01', 'x', 1, NULL, 'x/01.flac', '{}');",
        )
        .unwrap();
        (dir, conn)
    }

    fn plays(conn: &Connection, coll: i64) -> Vec<String> {
        conn.prepare(
            "SELECT track_id FROM collection_track WHERE collection_id = ? ORDER BY track_id",
        )
        .unwrap()
        .query_map([coll], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
    }

    #[test]
    fn the_view_plays_whole_albums_or_picks() {
        let (dir, conn) = db("view");
        conn.execute_batch(
            "INSERT INTO collection_album (collection_id, album_key) VALUES (1, 'R'), (1, 'x'), (2, 'R');
             -- a pick of a split track covers its segments
             INSERT INTO collection_pick VALUES (2, 'R', 'a/02'), (2, 'R', 'b/01');",
        )
        .unwrap();
        assert_eq!(
            plays(&conn, 1),
            ["a/01", "a/02.1", "a/02.2", "a/03", "b/01", "x/01"]
        );
        assert_eq!(plays(&conn, 2), ["a/02.1", "a/02.2", "b/01"]);
        // Picks whose tracks have gone: the album counts as whole.
        conn.execute_batch(
            "DELETE FROM collection_pick; INSERT INTO collection_pick VALUES (2, 'R', 'zz/09');",
        )
        .unwrap();
        assert_eq!(
            plays(&conn, 2),
            ["a/01", "a/02.1", "a/02.2", "a/03", "b/01"]
        );
        // An album leaving takes its picks with it.
        conn.execute("DELETE FROM collection_album WHERE collection_id = 2", [])
            .unwrap();
        let n: i64 = conn
            .query_row("SELECT count(*) FROM collection_pick", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn adding_and_removing_tracks() {
        let (dir, conn) = db("edit");
        // Not in: joins with the ticked tracks only.
        assert_eq!(add_tracks(&conn, 1, &["a/01", "b/01"]).unwrap(), (2, 0));
        assert_eq!(plays(&conn, 1), ["a/01", "b/01"]);
        // More picks: added to them.
        assert_eq!(add_tracks(&conn, 1, &["a/03", "a/01"]).unwrap(), (1, 0));
        assert_eq!(plays(&conn, 1), ["a/01", "a/03", "b/01"]);
        // Every track: the album is whole again (no picks left).
        assert_eq!(add_tracks(&conn, 1, &["a/02.1", "a/02.2"]).unwrap(), (2, 0));
        let picks: i64 = conn
            .query_row("SELECT count(*) FROM collection_pick", [], |r| r.get(0))
            .unwrap();
        assert_eq!(picks, 0);
        // Whole already: nothing to add.
        assert_eq!(add_tracks(&conn, 1, &["a/01"]).unwrap(), (0, 1));
        // Removing from a whole album keeps the rest.
        assert_eq!(remove_tracks(&conn, 1, &["a/02.1", "b/01"]).unwrap(), 2);
        assert_eq!(plays(&conn, 1), ["a/01", "a/02.2", "a/03"]);
        // Removing the last ones takes the album out.
        assert_eq!(
            remove_tracks(&conn, 1, &["a/01", "a/02.2", "a/03"]).unwrap(),
            3
        );
        assert_eq!(plays(&conn, 1), Vec::<String>::new());
        let member: i64 = conn
            .query_row("SELECT count(*) FROM collection_album", [], |r| r.get(0))
            .unwrap();
        assert_eq!(member, 0);
        // Exactly these tracks, whatever was there; all of them is the whole album.
        assert!(set_tracks(&conn, 1, "R", &["a/03", "b/01", "x/01"]).unwrap());
        assert_eq!(plays(&conn, 1), ["a/03", "b/01"]);
        assert!(set_tracks(&conn, 1, "R", &["a/01"]).unwrap());
        assert_eq!(plays(&conn, 1), ["a/01"]);
        assert!(!set_tracks(&conn, 1, "R", &["x/01"]).unwrap());
        remove_tracks(&conn, 1, &["a/01"]).unwrap();
        // Tracks of an album not in the collection: nothing happens.
        assert_eq!(remove_tracks(&conn, 1, &["x/01"]).unwrap(), 0);
        // The DJ draws only picked tracks.
        add_tracks(&conn, 2, &["a/03"]).unwrap();
        let picked: Vec<String> = super::super::stations::candidate_tracks(&conn, &[2]).unwrap();
        assert_eq!(picked, ["a/03"]);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
