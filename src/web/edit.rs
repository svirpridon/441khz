//! Fixing tags and covers by hand. Changes go straight into the library files (the
//! source of truth): only tags whose value actually changed are rewritten, then the
//! album's folders are rescanned.

use super::auth::User;
use super::library::encode;
use super::{AppError, Shared, not_found};
use crate::import::rewrite_tags;
use crate::scan;
use axum::extract::{Multipart, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::Form;
use minijinja::value::Serde;
use rusqlite::{Connection, params};
use serde::Serialize;
use std::collections::BTreeMap;

const MAX_COVER: usize = 20 * 1024 * 1024;

#[derive(Serialize)]
struct EditTrack {
    file: String,
    id: String,
    position: i64,
    title: String,
    artist: String,
    /// Split into segments: titles live in splits.json (the split editor).
    split: bool,
}

#[derive(Serialize)]
struct EditDisc {
    folder: String,
    medium: Option<i64>,
    tracks: Vec<EditTrack>,
}

fn folders(conn: &Connection, key: &str) -> anyhow::Result<Vec<(String, Option<i64>)>> {
    Ok(conn
        .prepare("SELECT folder, medium FROM disc WHERE coalesce(release_id, folder) = ? ORDER BY medium, folder")?
        .query_map([key], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?)
}

/// file → its tags, for the album's files (one row per file, split or not).
fn file_tags(conn: &Connection, folder: &str) -> anyhow::Result<Vec<(String, String, i64, bool, BTreeMap<String, Vec<String>>)>> {
    let rows: Vec<(String, String, i64, i64, String)> = conn
        .prepare(
            "SELECT file, min(id), position, max(segment IS NOT NULL), min(tags) FROM track WHERE folder = ?
             GROUP BY file ORDER BY position",
        )?
        .query_map([folder], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
        .collect::<rusqlite::Result<_>>()?;
    rows.into_iter()
        .map(|(file, id, pos, split, tags)| Ok((file, id, pos, split != 0, serde_json::from_str(&tags)?)))
        .collect()
}

fn first(tags: &BTreeMap<String, Vec<String>>, k: &str) -> String {
    tags.get(k).and_then(|v| v.first()).cloned().unwrap_or_default()
}

pub async fn page(State(app): State<Shared>, user: User, Path(key): Path<String>) -> Result<Response, AppError> {
    let conn = app.db()?;
    let fs = folders(&conn, &key)?;
    if fs.is_empty() {
        return Ok(not_found());
    }
    let mut discs = Vec::new();
    let mut album_tags: Option<BTreeMap<String, Vec<String>>> = None;
    for (folder, medium) in fs {
        let rows = file_tags(&conn, &folder)?;
        if album_tags.is_none() {
            album_tags = rows.first().map(|r| r.4.clone());
        }
        let tracks = rows
            .into_iter()
            .map(|(file, id, position, split, tags)| EditTrack {
                title: first(&tags, "TITLE"),
                artist: first(&tags, "ARTIST"),
                file,
                id,
                position,
                split,
            })
            .collect();
        discs.push(EditDisc { folder, medium, tracks });
    }
    let t = album_tags.unwrap_or_default();
    let genre = t.get("GENRE").map(|g| g.join("; ")).unwrap_or_default();
    let cover: Option<String> = conn
        .query_row(
            "SELECT folder || '?v=' || substr(fingerprint, 1, 8) FROM disc WHERE coalesce(release_id, folder) = ? AND cover IS NOT NULL
             ORDER BY medium LIMIT 1",
            [&key],
            |r| r.get(0),
        )
        .ok();
    let identified = t.contains_key("MUSICBRAINZ_ALBUMID");
    let ctx = minijinja::context! {
        user => Serde(&user), key, discs => Serde(&discs), multi => discs.len() > 1,
        album => first(&t, "ALBUM"), albumartist => first(&t, "ALBUMARTIST"), date => first(&t, "DATE"), genre,
        cover => cover.map(|c| format!("/thumb/{c}")), identified,
    };
    Ok(app.render("edit.html", ctx)?.into_response())
}

fn admin_only(user: &User) -> Option<Response> {
    (!user.admin).then(|| (StatusCode::FORBIDDEN, "Only an admin can change the library.").into_response())
}

fn back(key: &str, msg: Result<String, String>) -> Response {
    let q = match msg {
        Ok(m) => format!("msg={}", encode(&m)),
        Err(e) => format!("err={}", encode(&e)),
    };
    Redirect::to(&format!("/album/{key}?{q}")).into_response()
}

/// The tag changes for one file: album-wide fields plus its own title/artist. A changed
/// artist drops the matching sort tag, which would otherwise contradict it.
fn changes(
    current: &BTreeMap<String, Vec<String>>,
    album: &BTreeMap<&'static str, Vec<String>>,
    title: Option<&str>,
    artist: Option<&str>,
) -> BTreeMap<&'static str, Vec<String>> {
    let mut out = BTreeMap::new();
    let mut want: Vec<(&'static str, Vec<String>)> = album.iter().map(|(k, v)| (*k, v.clone())).collect();
    let one = |s: &str| if s.trim().is_empty() { Vec::new() } else { vec![s.trim().to_string()] };
    if let Some(t) = title {
        want.push(("TITLE", one(t)));
    }
    if let Some(a) = artist {
        want.push(("ARTIST", one(a)));
    }
    for (k, v) in want {
        if current.get(k).cloned().unwrap_or_default() != v {
            match k {
                "ALBUMARTIST" => {
                    out.insert("ALBUMARTISTSORT", Vec::new());
                }
                "ARTIST" => {
                    out.insert("ARTISTSORT", Vec::new());
                }
                _ => {}
            }
            out.insert(k, v);
        }
    }
    out
}

pub async fn save(State(app): State<Shared>, user: User, Path(key): Path<String>, Form(fields): Form<Vec<(String, String)>>) -> Result<Response, AppError> {
    if let Some(r) = admin_only(&user) {
        return Ok(r);
    }
    let get = |k: &str| fields.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
    let one = |s: &str| if s.trim().is_empty() { Vec::new() } else { vec![s.trim().to_string()] };
    let mut album: BTreeMap<&'static str, Vec<String>> = BTreeMap::new();
    for (field, tag) in [("album", "ALBUM"), ("albumartist", "ALBUMARTIST"), ("date", "DATE")] {
        if let Some(v) = get(field) {
            album.insert(tag, one(v));
        }
    }
    if let Some(g) = get("genre") {
        album.insert("GENRE", g.split(';').map(str::trim).filter(|g| !g.is_empty()).map(str::to_string).collect());
    }
    let per_file: BTreeMap<String, (Option<String>, Option<String>)> = {
        let mut m: BTreeMap<String, (Option<String>, Option<String>)> = BTreeMap::new();
        for (k, v) in &fields {
            if let Some(f) = k.strip_prefix("title:") {
                m.entry(f.to_string()).or_default().0 = Some(v.clone());
            } else if let Some(f) = k.strip_prefix("artist:") {
                m.entry(f.to_string()).or_default().1 = Some(v.clone());
            }
        }
        m
    };
    let k2 = key.clone();
    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<String> {
        let _guard = app.writer.lock().unwrap_or_else(|p| p.into_inner());
        let mut conn = app.db()?;
        let fs = folders(&conn, &k2)?;
        let (mut files, mut tags_written) = (0, 0);
        for (folder, _) in &fs {
            for (file, _, _, _, current) in file_tags(&conn, folder)? {
                let (title, artist) = per_file.get(&file).cloned().unwrap_or_default();
                let ch = changes(&current, &album, title.as_deref(), artist.as_deref());
                if ch.is_empty() {
                    continue;
                }
                let path = app.cfg.library.join(&file);
                if !path.starts_with(&app.cfg.library) {
                    anyhow::bail!("{file} is outside the library");
                }
                rewrite_tags(&path, &ch)?;
                files += 1;
                tags_written += ch.len();
            }
        }
        let folders: Vec<String> = fs.into_iter().map(|f| f.0).collect();
        scan::rescan(&app.cfg, &mut conn, &folders)?;
        Ok(if files == 0 { "Nothing changed.".into() } else { format!("Saved {tags_written} tag changes in {files} files.") })
    })
    .await?;
    Ok(back(&key, result.map_err(|e| format!("{e:#}"))))
}

/// Image type from its first bytes; anything else is refused.
fn image_ext(b: &[u8]) -> Option<&'static str> {
    if b.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("jpg")
    } else if b.starts_with(&[0x89, b'P', b'N', b'G']) {
        Some("png")
    } else if b.len() > 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        Some("webp")
    } else {
        None
    }
}

/// A new cover for every disc of the album: written as `cover.<ext>`, other `cover.*`
/// files removed, `no_cover` flags closed.
pub async fn cover(State(app): State<Shared>, user: User, Path(key): Path<String>, mut form: Multipart) -> Result<Response, AppError> {
    if let Some(r) = admin_only(&user) {
        return Ok(r);
    }
    let mut bytes = None;
    while let Some(field) = form.next_field().await? {
        if field.name() == Some("cover") {
            bytes = Some(field.bytes().await?);
        }
    }
    let Some(bytes) = bytes.filter(|b| !b.is_empty()) else { return Ok(back(&key, Err("Choose an image file first.".into()))) };
    if bytes.len() > MAX_COVER {
        return Ok(back(&key, Err("That image is over 20 MB.".into())));
    }
    let Some(ext) = image_ext(&bytes) else { return Ok(back(&key, Err("Use a JPEG, PNG or WebP image.".into()))) };
    let k2 = key.clone();
    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<String> {
        let _guard = app.writer.lock().unwrap_or_else(|p| p.into_inner());
        let mut conn = app.db()?;
        let fs: Vec<String> = folders(&conn, &k2)?.into_iter().map(|f| f.0).collect();
        for folder in &fs {
            let dir = app.cfg.library.join(folder);
            if !dir.starts_with(&app.cfg.library) {
                anyhow::bail!("{folder} is outside the library");
            }
            for e in std::fs::read_dir(&dir)? {
                let p = e?.path();
                if p.file_stem().is_some_and(|s| s == "cover") && p.extension().is_some_and(|x| x != ext) {
                    std::fs::remove_file(p)?;
                }
            }
            let tmp = dir.join(format!("cover.{ext}.tmp"));
            std::fs::write(&tmp, &bytes)?;
            std::fs::rename(&tmp, dir.join(format!("cover.{ext}")))?;
            conn.execute(
                "UPDATE flag SET resolved_at = datetime('now'), resolution = 'fixed'
                 WHERE code = 'no_cover' AND resolved_at IS NULL
                   AND disc_id IN (SELECT disc_id FROM import WHERE folder = ?)",
                params![folder],
            )?;
        }
        scan::rescan(&app.cfg, &mut conn, &fs)?;
        Ok(format!("New cover saved for {} disc{}.", fs.len(), if fs.len() == 1 { "" } else { "s" }))
    })
    .await?;
    Ok(back(&key, result.map_err(|e| format!("{e:#}"))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_real_changes() {
        let mut cur: BTreeMap<String, Vec<String>> = BTreeMap::new();
        cur.insert("ALBUM".into(), vec!["Kick".into()]);
        cur.insert("ARTIST".into(), vec!["INXS".into()]);
        cur.insert("TITLE".into(), vec!["New Sensation".into()]);
        let mut album = BTreeMap::new();
        album.insert("ALBUM", vec!["Kick".to_string()]);
        assert!(changes(&cur, &album, Some("New Sensation"), Some("INXS")).is_empty());
        let ch = changes(&cur, &album, Some("New Sensation "), Some("I.N.X.S."));
        assert_eq!(ch.get("ARTIST"), Some(&vec!["I.N.X.S.".to_string()]));
        assert_eq!(ch.get("ARTISTSORT"), Some(&Vec::new()), "stale sort name dropped");
        assert!(!ch.contains_key("TITLE"), "trailing space is not a change");
    }

    #[test]
    fn images_by_magic() {
        assert_eq!(image_ext(&[0xFF, 0xD8, 0xFF, 0xE0]), Some("jpg"));
        assert_eq!(image_ext(b"\x89PNG\r\n"), Some("png"));
        assert_eq!(image_ext(b"GIF89a"), None);
    }
}
