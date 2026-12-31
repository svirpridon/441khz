//! Browsing: the album grid, album pages, covers and thumbnails. Everything here reads
//! the library index (`disc`, `track`) that `khz scan` builds.

use super::auth::User;
use super::{AppError, Shared, not_found};
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use minijinja::value::Serde;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};

/// An album is a release (all its discs), or a single library folder when the release is
/// unknown. Its key is the release MBID or the folder.
const ALBUM_KEY: &str = "coalesce(d.release_id, d.folder)";

/// Which albums a browse page covers. **Library** (`/library`, `/library/artists`, …) is
/// your main collection; **Catalog** (`/catalog`, …) is everything on the server.
#[derive(Clone, Copy, PartialEq)]
pub enum Scope {
    Library,
    Catalog,
}

impl Scope {
    /// Prefix for the scope's pages, also the album grid's address.
    pub fn path(self) -> &'static str {
        match self {
            Scope::Library => "/library",
            Scope::Catalog => "/catalog",
        }
    }
    pub fn section(self) -> &'static str {
        match self {
            Scope::Library => "library",
            Scope::Catalog => "catalog",
        }
    }
}

/// SQL limiting disc `d` to a collection's albums (`?` = its id), for scoped lists.
const IN_COLLECTION: &str = "coalesce(d.release_id, d.folder) IN (SELECT album_key FROM collection_album WHERE collection_id = ?)";

#[derive(Serialize)]
struct AlbumCard {
    key: String,
    album: String,
    artist: String,
    year: String,
    discs: i64,
    cover: Option<String>, // thumbnail URL
}

/// Filters every album list understands.
#[derive(Deserialize, Default)]
pub struct AlbumFilter {
    sort: Option<String>,
    artist: Option<String>,
    genre: Option<String>,
    q: Option<String>,
    /// A collection's own page (`/collection/{id}`): only its albums.
    #[serde(skip)]
    in_: Option<i64>,
    /// The Library's collection, implied by the page rather than in the query string.
    #[serde(skip)]
    scope: Option<i64>,
    msg: Option<String>,
    err: Option<String>,
}

impl AlbumFilter {
    /// SQL over disc `x` and its parameters. Filters pick albums, then the whole album
    /// (every disc) is listed, so a two-disc set tagged with a genre on one disc still
    /// shows as two discs.
    fn clause(&self) -> (String, Vec<String>) {
        let mut conds = Vec::new();
        let mut args = Vec::new();
        if let Some(a) = self.artist.as_deref().filter(|a| !a.is_empty()) {
            conds.push("x.albumartist = ? COLLATE NOCASE");
            args.push(a.to_string());
        }
        if let Some(g) = self.genre.as_deref().filter(|g| !g.is_empty()) {
            conds.push("x.folder IN (SELECT folder FROM disc_genre WHERE genre = ?)");
            args.push(g.to_string());
        }
        if let Some(c) = self.collection().or(self.scope) {
            conds.push("coalesce(x.release_id, x.folder) IN (SELECT album_key FROM collection_album WHERE collection_id = ?)");
            args.push(c.to_string());
        }
        if let Some(q) = self.q.as_deref().map(str::trim).filter(|q| !q.is_empty()) {
            conds.push("(instr(lower(x.album), lower(?)) > 0 OR instr(lower(x.albumartist), lower(?)) > 0)");
            args.push(q.to_string());
            args.push(q.to_string());
        }
        if conds.is_empty() {
            return (String::new(), args);
        }
        (
            format!(
                "WHERE {ALBUM_KEY} IN (SELECT coalesce(x.release_id, x.folder) FROM disc x WHERE {})",
                conds.join(" AND ")
            ),
            args,
        )
    }

    fn collection(&self) -> Option<i64> {
        self.in_
    }

    /// The query string minus `sort`, for the sort links.
    fn base_query(&self) -> String {
        let mut parts = Vec::new();
        for (k, v) in [
            ("artist", &self.artist),
            ("genre", &self.genre),
            ("q", &self.q),
        ] {
            if let Some(v) = v.as_deref().filter(|v| !v.is_empty()) {
                parts.push(format!("{k}={}", encode(v)));
            }
        }
        parts.join("&")
    }
}

/// Percent-encode a query value.
pub fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn album_cards(conn: &rusqlite::Connection, f: &AlbumFilter) -> Result<Vec<AlbumCard>, AppError> {
    let order = match f.sort.as_deref() {
        Some("title") => "lower(album), lower(sortname)",
        Some("year") => "year DESC, lower(sortname), lower(album)",
        Some("added") => "added DESC",
        _ => "lower(sortname), year, lower(album)",
    };
    let (filter, args) = f.clause();
    let sql = format!(
        "SELECT {ALBUM_KEY} AS k, coalesce(min(d.album), min(d.folder)) AS album, coalesce(min(d.albumartist), '') AS artist,
                coalesce(substr(min(d.date), 1, 4), '') AS year, count(*),
                (SELECT c.folder || '?v=' || substr(c.fingerprint, 1, 8) FROM disc c
                  WHERE coalesce(c.release_id, c.folder) = {ALBUM_KEY} AND c.cover IS NOT NULL ORDER BY c.medium LIMIT 1),
                max(d.scanned_at) AS added,
                coalesce(min(d.albumartistsort), min(d.albumartist), '') AS sortname
         FROM disc d {filter} GROUP BY k ORDER BY {order}"
    );
    Ok(conn
        .prepare(&sql)?
        .query_map(rusqlite::params_from_iter(args), |r| {
            Ok(AlbumCard {
                key: r.get(0)?,
                album: r.get(1)?,
                artist: r.get(2)?,
                year: r.get(3)?,
                discs: r.get(4)?,
                cover: r
                    .get::<_, Option<String>>(5)?
                    .map(|c| format!("/thumb/{c}")),
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

pub async fn library_albums(
    State(app): State<Shared>,
    user: User,
    Query(f): Query<AlbumFilter>,
) -> Result<Response, AppError> {
    browse(app, user, f, Scope::Library)
}

pub async fn catalog_albums(
    State(app): State<Shared>,
    user: User,
    Query(f): Query<AlbumFilter>,
) -> Result<Response, AppError> {
    browse(app, user, f, Scope::Catalog)
}

/// `/collection/{id}`: a collection's albums.
pub async fn collection_albums(
    State(app): State<Shared>,
    user: User,
    Path(id): Path<i64>,
    Query(mut f): Query<AlbumFilter>,
) -> Result<Response, AppError> {
    f.in_ = Some(id);
    browse(app, user, f, Scope::Catalog)
}

fn browse(app: Shared, user: User, mut f: AlbumFilter, scope: Scope) -> Result<Response, AppError> {
    let conn = app.db()?;
    // A collection's page is its own view; otherwise the Library is your main collection.
    let explicit = f.collection().is_some();
    if scope == Scope::Library && !explicit {
        f.scope = super::lists::main_collection(&conn, user.id)?;
    }
    let cards = album_cards(&conn, &f)?;
    let coll = match f.collection().or(f.scope) {
        Some(id) => match super::lists::collection(&conn, &user, id)? {
            Some(c) => Some(c),
            None => return Ok(not_found()),
        },
        None => None,
    };
    let mut heading = match (&f.artist, &f.genre) {
        (Some(a), _) if !a.is_empty() => a.clone(),
        (_, Some(g)) if !g.is_empty() => format!("Genre: {g}"),
        _ if scope == Scope::Catalog => "Catalog".to_string(),
        _ => "Library".to_string(),
    };
    if let Some(c) = &coll
        && explicit
    {
        heading = if heading == "Catalog" {
            c.name.clone()
        } else {
            format!("{} in {}", heading, c.name)
        };
    }
    let sort = f.sort.clone().unwrap_or_else(|| "artist".into());
    // Collections you can add to (select mode), and the page's own address to come back to.
    let targets: Vec<super::lists::Coll> = super::lists::collections(&conn, &user)?
        .into_iter()
        .filter(|c| c.editable)
        .collect();
    let base = f.base_query();
    let path = match f.collection() {
        Some(id) => format!("/collection/{id}"),
        None => scope.path().to_string(),
    };
    let here = format!(
        "{}?{}",
        path,
        [base.as_str(), &format!("sort={sort}")]
            .iter()
            .filter(|s| !s.is_empty())
            .cloned()
            .collect::<Vec<_>>()
            .join("&")
    );
    // On a collection's page, albums it holds only some tracks of: "3 of 12".
    let partial: std::collections::HashMap<String, String> = match f.collection() {
        Some(id) => conn
            .prepare(&format!(
                "SELECT p.album_key,
                        (SELECT count(*) FROM collection_track ct WHERE ct.collection_id = ?1 AND ct.album_key = p.album_key),
                        (SELECT count(*) FROM track t JOIN disc d ON d.folder = t.folder WHERE {ALBUM_KEY} = p.album_key)
                 FROM collection_pick p WHERE p.collection_id = ?1 GROUP BY p.album_key"
            ))?
            .query_map([id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)))?
            .filter_map(Result::ok)
            .filter(|(_, n, of)| n < of)
            .map(|(k, n, of)| (k, format!("{n} of {of}")))
            .collect(),
        None => Default::default(),
    };
    let ctx = minijinja::context! {
        user => Serde(&user), albums => Serde(&cards), sort, heading, base, path,
        root => scope.path(), section => if explicit { "collections" } else { scope.section() },
        coll => Serde(&coll), targets => Serde(&targets), here, msg => f.msg, err => f.err,
        partial => Serde(&partial),
    };
    Ok(app.render("albums.html", ctx)?.into_response())
}

#[derive(Serialize)]
struct Named {
    name: String,
    albums: i64,
}

#[derive(Serialize)]
struct Letter {
    letter: String,
    items: Vec<Named>,
}

/// The collection a scoped list is limited to: the Library's, or none for the Catalog. A
/// user without a main collection gets an impossible id, so the Library is empty.
fn scope_filter(
    conn: &rusqlite::Connection,
    user: &User,
    scope: Scope,
) -> rusqlite::Result<(String, Vec<i64>)> {
    Ok(match scope {
        Scope::Catalog => (String::new(), Vec::new()),
        Scope::Library => (
            format!("AND {IN_COLLECTION}"),
            vec![super::lists::main_collection(conn, user.id)?.unwrap_or(-1)],
        ),
    })
}

pub async fn library_artists(State(app): State<Shared>, user: User) -> Result<Response, AppError> {
    artists_in(app, user, Scope::Library)
}

pub async fn catalog_artists(State(app): State<Shared>, user: User) -> Result<Response, AppError> {
    artists_in(app, user, Scope::Catalog)
}

/// Album artists, grouped by the first letter of their sort name.
fn artists_in(app: Shared, user: User, scope: Scope) -> Result<Response, AppError> {
    let conn = app.db()?;
    let (only, args) = scope_filter(&conn, &user, scope)?;
    let rows: Vec<(String, String, i64)> = conn
        .prepare(&format!(
            "SELECT d.albumartist, coalesce(min(d.albumartistsort), d.albumartist), count(DISTINCT {ALBUM_KEY})
             FROM disc d WHERE coalesce(d.albumartist, '') != '' {only}
             GROUP BY d.albumartist COLLATE NOCASE ORDER BY lower(coalesce(min(d.albumartistsort), d.albumartist))"
        ))?
        .query_map(rusqlite::params_from_iter(args), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut letters: Vec<Letter> = Vec::new();
    for (name, sort, albums) in rows {
        let first = sort
            .chars()
            .next()
            .map(|c| c.to_uppercase().next().unwrap_or(c))
            .unwrap_or('#');
        let letter = if first.is_alphabetic() {
            first.to_string()
        } else {
            "#".to_string()
        };
        if letters.last().is_none_or(|l| l.letter != letter) {
            letters.push(Letter {
                letter: letter.clone(),
                items: Vec::new(),
            });
        }
        letters
            .last_mut()
            .unwrap()
            .items
            .push(Named { name, albums });
    }
    let total: usize = letters.iter().map(|l| l.items.len()).sum();
    let ctx = minijinja::context! {
        user => Serde(&user), letters => Serde(&letters), total,
        root => scope.path(), path => scope.path(), section => scope.section(),
    };
    Ok(app.render("artists.html", ctx)?.into_response())
}

pub async fn library_genres(State(app): State<Shared>, user: User) -> Result<Response, AppError> {
    genres_in(app, user, Scope::Library)
}

pub async fn catalog_genres(State(app): State<Shared>, user: User) -> Result<Response, AppError> {
    genres_in(app, user, Scope::Catalog)
}

fn genres_in(app: Shared, user: User, scope: Scope) -> Result<Response, AppError> {
    let conn = app.db()?;
    let (only, args) = scope_filter(&conn, &user, scope)?;
    let genres: Vec<Named> = conn
        .prepare(&format!(
            "SELECT lower(min(g.genre)), count(DISTINCT {ALBUM_KEY}) FROM disc_genre g JOIN disc d ON d.folder = g.folder
             WHERE 1 {only}
             GROUP BY g.genre ORDER BY count(DISTINCT {ALBUM_KEY}) DESC, lower(min(g.genre))"
        ))?
        .query_map(rusqlite::params_from_iter(args), |r| Ok(Named { name: r.get(0)?, albums: r.get(1)? }))?
        .collect::<rusqlite::Result<_>>()?;
    let ctx = minijinja::context! {
        user => Serde(&user), genres => Serde(&genres),
        root => scope.path(), path => scope.path(), section => scope.section(),
    };
    Ok(app.render("genres.html", ctx)?.into_response())
}

#[derive(Serialize)]
struct Hit {
    id: String,
    title: String,
    artist: String,
    album: String,
    album_key: String,
    cover: Option<String>,
    seconds: f64,
    /// On an album in your Library.
    mine: bool,
}

#[derive(Deserialize)]
pub struct SearchQuery {
    q: Option<String>,
    msg: Option<String>,
    err: Option<String>,
}

/// One box: albums (by title or album artist), artists, and tracks (by title or artist).
pub async fn search(
    State(app): State<Shared>,
    user: User,
    Query(sq): Query<SearchQuery>,
) -> Result<Response, AppError> {
    let q = sq.q.unwrap_or_default().trim().to_string();
    let conn = app.db()?;
    // The whole catalog matches; what's in your Library comes first.
    let main = super::lists::main_collection(&conn, user.id)?.unwrap_or(-1);
    let (mut albums, mut artists, mut tracks) = (Vec::new(), Vec::new(), Vec::new());
    if !q.is_empty() {
        albums = album_cards(
            &conn,
            &AlbumFilter {
                q: Some(q.clone()),
                sort: Some("artist".into()),
                ..Default::default()
            },
        )?;
        artists = conn
            .prepare(&format!(
                "SELECT d.albumartist, count(DISTINCT {ALBUM_KEY}) FROM disc d
                 WHERE instr(lower(d.albumartist), lower(?1)) > 0
                 GROUP BY d.albumartist COLLATE NOCASE ORDER BY lower(coalesce(min(d.albumartistsort), d.albumartist)) LIMIT 50"
            ))?
            .query_map([&q], |r| Ok(Named { name: r.get(0)?, albums: r.get(1)? }))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        tracks = conn
            .prepare(&format!(
                "SELECT t.id, coalesce(t.title, ''), coalesce(t.artist, ''), coalesce(d.album, d.folder), {ALBUM_KEY},
                        CASE WHEN d.cover IS NOT NULL THEN '/thumb/' || d.folder || '?v=' || substr(d.fingerprint, 1, 8) END,
                        coalesce(t.samples, 0) * 1.0 / coalesce(t.sample_rate, 44100)
                 FROM track t JOIN disc d ON d.folder = t.folder
                 WHERE instr(lower(t.title), lower(?1)) > 0 OR instr(lower(t.artist), lower(?1)) > 0
                 ORDER BY {ALBUM_KEY} IN (SELECT album_key FROM collection_album WHERE collection_id = ?2) DESC,
                          lower(t.title), lower(t.artist) LIMIT 200"
            ))?
            .query_map(params![q, main], |r| {
                Ok(Hit {
                    id: r.get(0)?,
                    title: r.get(1)?,
                    artist: r.get(2)?,
                    album: r.get(3)?,
                    album_key: r.get(4)?,
                    cover: r.get(5)?,
                    seconds: r.get(6)?,
                    mine: false,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
    }
    let mine: std::collections::HashSet<String> = conn
        .prepare("SELECT album_key FROM collection_album WHERE collection_id = ?")?
        .query_map([main], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let (my_albums, albums): (Vec<AlbumCard>, Vec<AlbumCard>) =
        albums.into_iter().partition(|a| mine.contains(&a.key));
    for t in &mut tracks {
        t.mine = mine.contains(&t.album_key);
    }
    let targets: Vec<super::lists::Coll> = super::lists::collections(&conn, &user)?
        .into_iter()
        .filter(|c| c.editable)
        .collect();
    let ctx = minijinja::context! {
        user => Serde(&user), q, my_albums => Serde(&my_albums), albums => Serde(&albums),
        artists => Serde(&artists), tracks => Serde(&tracks), targets => Serde(&targets),
        msg => sq.msg, err => sq.err
    };
    Ok(app.render("search.html", ctx)?.into_response())
}

#[derive(Serialize)]
struct Disc {
    folder: String,
    medium: Option<i64>,
    tracks: Vec<Track>,
}

#[derive(Serialize, Clone)]
struct Track {
    id: String,
    position: i64,
    segment: Option<i64>,
    title: String,
    artist: String,
    seconds: f64,
    /// What a rating attaches to, and yours (0 = none).
    subject: String,
    rating: i64,
}

/// What the player needs per track; embedded in the page as JSON.
#[derive(Serialize)]
struct QueueItem<'a> {
    id: &'a str,
    title: &'a str,
    artist: &'a str,
    album: &'a str,
    cover: Option<&'a str>,
    seconds: f64,
}

#[derive(Deserialize)]
pub struct Flash {
    msg: Option<String>,
    err: Option<String>,
}

pub async fn album(
    State(app): State<Shared>,
    user: User,
    Path(key): Path<String>,
    Query(flash): Query<Flash>,
) -> Result<Response, AppError> {
    let conn = app.db()?;
    let head: Option<(String, String, String, Option<String>)> = conn
        .query_row(
            &format!(
                "SELECT coalesce(min(d.album), min(d.folder)), coalesce(min(d.albumartist), ''), coalesce(min(d.date), ''),
                        (SELECT c.folder || '?v=' || substr(c.fingerprint, 1, 8) FROM disc c
                          WHERE coalesce(c.release_id, c.folder) = ?1 AND c.cover IS NOT NULL ORDER BY c.medium LIMIT 1)
                 FROM disc d WHERE {ALBUM_KEY} = ?1 HAVING count(*) > 0"
            ),
            [&key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((title, artist, date, cover)) = head else {
        return Ok(not_found());
    };
    let thumb = cover.as_ref().map(|c| format!("/thumb/{c}"));
    let cover = cover.map(|c| format!("/cover/{c}"));
    let mut discs: Vec<Disc> = conn
        .prepare(&format!("SELECT d.folder, d.medium FROM disc d WHERE {ALBUM_KEY} = ? ORDER BY d.medium, d.folder"))?
        .query_map([&key], |r| Ok(Disc { folder: r.get(0)?, medium: r.get(1)?, tracks: Vec::new() }))?
        .collect::<rusqlite::Result<_>>()?;
    let mut stmt = conn.prepare(&format!(
        "SELECT id, position, segment, coalesce(title, ''), coalesce(artist, ''), coalesce(samples, 0), coalesce(sample_rate, 44100),
                s, coalesce((SELECT value FROM rating WHERE user_id = ?2 AND scope = '' AND subject = s), 0)
         FROM (SELECT t.*, {} AS s FROM track t WHERE t.folder = ?1) ORDER BY position, segment",
        super::ratings::SUBJECT
    ))?;
    for d in &mut discs {
        d.tracks = stmt
            .query_map(params![d.folder, user.id], |r| {
                Ok(Track {
                    id: r.get(0)?,
                    position: r.get(1)?,
                    segment: r.get(2)?,
                    title: r.get(3)?,
                    artist: r.get(4)?,
                    seconds: r.get::<_, i64>(5)? as f64 / r.get::<_, i64>(6)?.max(1) as f64,
                    subject: r.get(7)?,
                    rating: r.get(8)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
    }
    let all: Vec<&Track> = discs.iter().flat_map(|d| &d.tracks).collect();
    let queue: Vec<QueueItem> = all
        .iter()
        .map(|t| QueueItem {
            id: &t.id,
            title: &t.title,
            artist: &t.artist,
            album: &title,
            cover: thumb.as_deref(),
            seconds: t.seconds,
        })
        .collect();
    let genres: Vec<String> = conn
        .prepare(&format!(
            "SELECT lower(min(g.genre)) FROM disc_genre g JOIN disc d ON d.folder = g.folder WHERE {ALBUM_KEY} = ?
             GROUP BY g.genre ORDER BY lower(min(g.genre))"
        ))?
        .query_map([&key], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let all_colls = super::lists::collections(&conn, &user)?;
    let in_colls: Vec<i64> = conn
        .prepare("SELECT collection_id FROM collection_album WHERE album_key = ?")?
        .query_map([&key], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let member: Vec<&super::lists::Coll> = all_colls
        .iter()
        .filter(|c| in_colls.contains(&c.id))
        .collect();
    let targets: Vec<&super::lists::Coll> = all_colls
        .iter()
        .filter(|c| c.editable && !in_colls.contains(&c.id))
        .collect();
    // Selecting tracks: any collection you can edit, in it or not.
    let editable: Vec<&super::lists::Coll> = all_colls.iter().filter(|c| c.editable).collect();
    // Collections holding only some of the album: how many tracks, by collection id.
    let partial: std::collections::HashMap<String, i64> = conn
        .prepare(
            "SELECT ct.collection_id, count(*) FROM collection_track ct
             WHERE ct.album_key = ?1 AND ct.collection_id IN (SELECT collection_id FROM collection_pick WHERE album_key = ?1)
             GROUP BY ct.collection_id",
        )?
        .query_map([&key], |r| Ok((r.get::<_, i64>(0)?.to_string(), r.get(1)?)))?
        .filter_map(Result::ok)
        .filter(|(_, n)| (*n as usize) < all.len())
        .collect();
    let total: f64 = all.iter().map(|t| t.seconds).sum();
    let here = format!("/album/{key}");
    let multi = discs.len() > 1;
    // Artist and genre links stay in the Library when the album is in it.
    let main = super::lists::main_collection(&conn, user.id)?;
    let scope = if main.is_some_and(|m| in_colls.contains(&m)) {
        Scope::Library
    } else {
        Scope::Catalog
    };
    let ctx = minijinja::context! { user => Serde(&user), path => scope.path(), section => scope.section(), key, title => &title, artist, date, cover => &cover, discs => Serde(&discs), queue => Serde(&queue), total, multi, genres, msg => flash.msg, err => flash.err,
    member => Serde(&member), targets => Serde(&targets), editable => Serde(&editable), partial => Serde(&partial),
    here };
    Ok(app.render("album.html", ctx)?.into_response())
}

/// The disc's cover file and its path, if the index knows one.
fn cover_path(app: &Shared, folder: &str) -> Result<Option<std::path::PathBuf>, AppError> {
    let cover: Option<Option<String>> = app
        .db()?
        .query_row("SELECT cover FROM disc WHERE folder = ?", [folder], |r| {
            r.get(0)
        })
        .optional()?;
    Ok(cover
        .flatten()
        .map(|c| app.cfg.library.join(folder).join(c)))
}

fn image_response(bytes: Vec<u8>, path: &std::path::Path) -> Response {
    let mime = match crate::source::extension(path).as_deref() {
        Some("png") => "image/png",
        Some("webp") => "image/webp",
        _ => "image/jpeg",
    };
    // URLs carry ?v=<folder fingerprint>, so a changed cover gets a new URL.
    (
        [
            (header::CONTENT_TYPE, mime),
            (
                header::CACHE_CONTROL,
                "private, max-age=31536000, immutable",
            ),
        ],
        Body::from(bytes),
    )
        .into_response()
}

pub async fn cover(
    State(app): State<Shared>,
    _user: User,
    Path(folder): Path<String>,
) -> Result<Response, AppError> {
    let Some(path) = cover_path(&app, &folder)? else {
        return Ok(not_found());
    };
    let bytes = tokio::fs::read(&path).await?;
    Ok(image_response(bytes, &path))
}

/// A 320 px JPEG thumbnail, made once with ffmpeg and cached under KHZ_DATA/thumbs.
/// Full covers are ~1200 px; a grid of 1500 of them would be hundreds of megabytes.
pub async fn thumb(
    State(app): State<Shared>,
    _ok: super::signed::Allowed,
    Path(folder): Path<String>,
) -> Result<Response, AppError> {
    let Some(path) = cover_path(&app, &folder)? else {
        return Ok(not_found());
    };
    let meta = tokio::fs::metadata(&path).await?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());
    let key: String =
        Sha1::digest(format!("{}\t{}\t{mtime}", path.display(), meta.len()).as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
    let dir = app.cfg.data.join("thumbs");
    let out = dir.join(format!("{key}.jpg"));
    if !out.exists() {
        tokio::fs::create_dir_all(&dir).await?;
        let tmp = dir.join(format!("{key}.tmp.jpg"));
        let status = tokio::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-i"])
            .arg(&path)
            .args([
                "-vf",
                "scale=320:320:force_original_aspect_ratio=decrease",
                "-frames:v",
                "1",
                "-q:v",
                "4",
            ])
            .arg(&tmp)
            .status()
            .await?;
        if !status.success() {
            // An odd image ffmpeg can't read: fall back to the full cover.
            let bytes = tokio::fs::read(&path).await?;
            return Ok(image_response(bytes, &path));
        }
        tokio::fs::rename(&tmp, &out).await?;
    }
    Ok(image_response(tokio::fs::read(&out).await?, &out))
}
