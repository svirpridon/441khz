//! Browsing: the album grid, album pages, covers and thumbnails. Everything here reads
//! the library index (`disc`, `track`) that `khz scan` builds.

use super::auth::User;
use super::{AppError, Shared, not_found};
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use rusqlite::{OptionalExtension, params};
use minijinja::value::Serde;
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};

/// An album is a release (all its discs), or a single library folder when the release is
/// unknown. Its key is the release MBID or the folder.
const ALBUM_KEY: &str = "coalesce(d.release_id, d.folder)";

#[derive(Serialize)]
struct AlbumCard {
    key: String,
    album: String,
    artist: String,
    year: String,
    discs: i64,
    cover: Option<String>, // thumbnail URL
}

#[derive(Deserialize)]
pub struct AlbumsQuery {
    sort: Option<String>,
}

pub async fn albums(State(app): State<Shared>, user: User, Query(q): Query<AlbumsQuery>) -> Result<Response, AppError> {
    let sort = q.sort.as_deref().unwrap_or("artist");
    let order = match sort {
        "title" => "lower(album), lower(artist)",
        "year" => "year DESC, lower(artist), lower(album)",
        "added" => "added DESC",
        _ => "lower(artist), year, lower(album)",
    };
    let conn = app.db()?;
    let sql = format!(
        "SELECT {ALBUM_KEY} AS k, coalesce(min(d.album), min(d.folder)) AS album, coalesce(min(d.albumartist), '') AS artist,
                coalesce(substr(min(d.date), 1, 4), '') AS year, count(*),
                (SELECT c.folder || '?v=' || substr(c.fingerprint, 1, 8) FROM disc c
                  WHERE coalesce(c.release_id, c.folder) = {ALBUM_KEY} AND c.cover IS NOT NULL ORDER BY c.medium LIMIT 1),
                max(d.scanned_at) AS added
         FROM disc d GROUP BY k ORDER BY {order}"
    );
    let cards: Vec<AlbumCard> = conn
        .prepare(&sql)?
        .query_map([], |r| {
            Ok(AlbumCard {
                key: r.get(0)?,
                album: r.get(1)?,
                artist: r.get(2)?,
                year: r.get(3)?,
                discs: r.get(4)?,
                cover: r.get::<_, Option<String>>(5)?.map(|c| format!("/thumb/{c}")),
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let ctx = minijinja::context! { user => Serde(&user), albums => Serde(&cards), sort };
    Ok(app.render("albums.html", ctx)?.into_response())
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

pub async fn album(State(app): State<Shared>, user: User, Path(key): Path<String>) -> Result<Response, AppError> {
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
    let Some((title, artist, date, cover)) = head else { return Ok(not_found()) };
    let cover = cover.map(|c| format!("/cover/{c}"));
    let mut discs: Vec<Disc> = conn
        .prepare(&format!("SELECT d.folder, d.medium FROM disc d WHERE {ALBUM_KEY} = ? ORDER BY d.medium, d.folder"))?
        .query_map([&key], |r| Ok(Disc { folder: r.get(0)?, medium: r.get(1)?, tracks: Vec::new() }))?
        .collect::<rusqlite::Result<_>>()?;
    let mut stmt = conn.prepare(
        "SELECT id, position, segment, coalesce(title, ''), coalesce(artist, ''), coalesce(samples, 0), coalesce(sample_rate, 44100)
         FROM track WHERE folder = ? ORDER BY position, segment",
    )?;
    for d in &mut discs {
        d.tracks = stmt
            .query_map(params![d.folder], |r| {
                Ok(Track {
                    id: r.get(0)?,
                    position: r.get(1)?,
                    segment: r.get(2)?,
                    title: r.get(3)?,
                    artist: r.get(4)?,
                    seconds: r.get::<_, i64>(5)? as f64 / r.get::<_, i64>(6)?.max(1) as f64,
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
            cover: cover.as_deref(),
            seconds: t.seconds,
        })
        .collect();
    let total: f64 = all.iter().map(|t| t.seconds).sum();
    let multi = discs.len() > 1;
    let ctx = minijinja::context! { user => Serde(&user), key, title => &title, artist, date, cover => &cover, discs => Serde(&discs), queue => Serde(&queue), total, multi };
    Ok(app.render("album.html", ctx)?.into_response())
}

/// The disc's cover file and its path, if the index knows one.
fn cover_path(app: &Shared, folder: &str) -> Result<Option<std::path::PathBuf>, AppError> {
    let cover: Option<Option<String>> =
        app.db()?.query_row("SELECT cover FROM disc WHERE folder = ?", [folder], |r| r.get(0)).optional()?;
    Ok(cover.flatten().map(|c| app.cfg.library.join(folder).join(c)))
}

fn image_response(bytes: Vec<u8>, path: &std::path::Path) -> Response {
    let mime = match crate::source::extension(path).as_deref() {
        Some("png") => "image/png",
        Some("webp") => "image/webp",
        _ => "image/jpeg",
    };
    // URLs carry ?v=<folder fingerprint>, so a changed cover gets a new URL.
    ([(header::CONTENT_TYPE, mime), (header::CACHE_CONTROL, "private, max-age=31536000, immutable")], Body::from(bytes))
        .into_response()
}

pub async fn cover(State(app): State<Shared>, _user: User, Path(folder): Path<String>) -> Result<Response, AppError> {
    let Some(path) = cover_path(&app, &folder)? else { return Ok(not_found()) };
    let bytes = tokio::fs::read(&path).await?;
    Ok(image_response(bytes, &path))
}

/// A 320 px JPEG thumbnail, made once with ffmpeg and cached under KHZ_DATA/thumbs.
/// Full covers are ~1200 px; a grid of 1500 of them would be hundreds of megabytes.
pub async fn thumb(State(app): State<Shared>, _user: User, Path(folder): Path<String>) -> Result<Response, AppError> {
    let Some(path) = cover_path(&app, &folder)? else { return Ok(not_found()) };
    let meta = tokio::fs::metadata(&path).await?;
    let mtime = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
    let key: String = Sha1::digest(format!("{}\t{}\t{mtime}", path.display(), meta.len()).as_bytes())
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
            .args(["-vf", "scale=320:320:force_original_aspect_ratio=decrease", "-frames:v", "1", "-q:v", "4"])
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
