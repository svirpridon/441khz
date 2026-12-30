//! The Review page: open flags with their evidence, and the actions that settle them.
//! Actions run the same code as the CLI (`khz match`, keep tags, ignore), then import the
//! disc and rescan what was written, one writer at a time.

use super::auth::User;
use super::library::encode;
use super::{AppError, Shared, not_found};
use crate::{identify, import, manual, mb, scan};
use axum::Form;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use minijinja::value::Serde;
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

#[derive(Serialize)]
struct CodeCount {
    code: String,
    blocking: bool,
    discs: i64,
    about: &'static str,
}

/// What each flag means and what to do about it, in a sentence.
pub(super) fn about(code: &str) -> &'static str {
    match code {
        "not_in_musicbrainz" => {
            "MusicBrainz has no release with this disc's Disc ID. Paste a release URL if you find one, or keep the rip's own tags."
        }
        "weak_match" => {
            "Only releases with similar timing turned up, and the tags don't agree well enough to pick one."
        }
        "ambiguous" => "The Disc ID belongs to several different albums. Pick the right one.",
        "id_mismatch" => "The files' MusicBrainz ID disagrees with what the Disc ID says.",
        "bad_tracks" => {
            "The track numbering doesn't make one whole disc (a partial disc, or discs mixed in one folder) and Repair couldn't verify a fix."
        }
        "unaligned" => {
            "A track length isn't a whole number of CD frames, so no Disc ID could be computed."
        }
        "not_cd" => "Not CD audio (MP3, hi-res, …). Match it to its release, or keep its tags.",
        "duplicate_disc" => "The same CD was ripped more than once; one copy is kept.",
        "other_pressing" => {
            "Same album as a MusicBrainz release, but some track lengths match no pressing it lists. Tagged from that release; add this Disc ID to MusicBrainz if you can."
        }
        "damaged_audio" => {
            "A file doesn't decode cleanly. The disc is imported as it is; re-rip it when you can."
        }
        "no_cover" => "Neither the Cover Art Archive nor the files had a cover.",
        "no_genre" => "Neither MusicBrainz nor the files had a genre.",
        "duplicate_file" => "Two files in the folder were the same track; one was kept.",
        _ => "",
    }
}

#[derive(Deserialize)]
pub struct ListQuery {
    code: Option<String>,
}

#[derive(Serialize)]
struct Row {
    flag_id: i64,
    disc_id: i64,
    folder: String,
    album: String,
    artist: String,
    detail: String,
    album_key: Option<String>,
}

pub async fn list(
    State(app): State<Shared>,
    user: User,
    Query(q): Query<ListQuery>,
) -> Result<Response, AppError> {
    if !user.admin {
        return Ok((
            axum::http::StatusCode::FORBIDDEN,
            "Only an admin can do that.",
        )
            .into_response());
    }
    let conn = app.db()?;
    let counts: Vec<CodeCount> = conn
        .prepare(
            "SELECT code, max(blocking), count(DISTINCT disc_id) FROM flag WHERE resolved_at IS NULL
             GROUP BY code ORDER BY max(blocking) DESC, count(DISTINCT disc_id) DESC",
        )?
        .query_map([], |r| {
            let code: String = r.get(0)?;
            Ok(CodeCount { about: about(&code), code, blocking: r.get(1)?, discs: r.get(2)? })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let code = q
        .code
        .or_else(|| counts.first().map(|c| c.code.clone()))
        .unwrap_or_default();
    let rows: Vec<Row> = conn
        .prepare(
            "SELECT f.id, d.id, d.folder, coalesce(d.album, ''), coalesce(d.artist, ''), f.detail,
                    (SELECT coalesce(x.release_id, x.folder) FROM import i JOIN disc x ON x.folder = i.folder
                      WHERE i.disc_id = d.id LIMIT 1)
             FROM flag f JOIN source_disc d ON d.id = f.disc_id
             WHERE f.resolved_at IS NULL AND f.code = ? ORDER BY d.folder, d.disc_in_folder",
        )?
        .query_map([&code], |r| {
            Ok(Row {
                flag_id: r.get(0)?,
                disc_id: r.get(1)?,
                folder: r.get(2)?,
                album: r.get(3)?,
                artist: r.get(4)?,
                detail: r.get(5)?,
                album_key: r.get(6)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let proposals: i64 = conn.query_row(
        "SELECT count(DISTINCT album) FROM proposal WHERE status = 'new'",
        [],
        |r| r.get(0),
    )?;
    let ctx = minijinja::context! {
        user => Serde(&user), counts => Serde(&counts), code => &code, about => about(&code), rows => Serde(&rows),
        proposals,
    };
    Ok(app.render("review.html", ctx)?.into_response())
}

#[derive(Serialize)]
struct Flag {
    id: i64,
    code: String,
    blocking: bool,
    detail: String,
    resolved_at: Option<String>,
    resolution: Option<String>,
    about: &'static str,
}

#[derive(Serialize)]
struct LocalTrack {
    n: usize,
    file: String,
    title: String,
    seconds: f64,
}

/// One line of a candidate's side-by-side comparison.
#[derive(Serialize)]
struct Compare {
    n: usize,
    ours: String,
    ours_s: Option<f64>,
    theirs: String,
    theirs_s: Option<f64>,
    /// Seconds apart, when both lengths are known.
    diff: Option<f64>,
}

#[derive(Serialize)]
struct Candidate {
    #[serde(flatten)]
    e: identify::Evidence,
    rows: Vec<Compare>,
}

#[derive(Deserialize)]
pub struct DiscQuery {
    msg: Option<String>,
    err: Option<String>,
}

pub async fn disc(
    State(app): State<Shared>,
    user: User,
    Path(id): Path<i64>,
    Query(q): Query<DiscQuery>,
) -> Result<Response, AppError> {
    if !user.admin {
        return Ok((
            axum::http::StatusCode::FORBIDDEN,
            "Only an admin can do that.",
        )
            .into_response());
    }
    let conn = app.db()?;
    type Head = (
        String,
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let head: Option<Head> = conn
        .query_row(
            "SELECT folder, disc_in_folder, album, artist, discid, mb_album_id, toc_source, toc FROM source_disc WHERE id = ?",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)),
        )
        .optional()?;
    let Some((folder, disc_in_folder, album, artist, discid, mb_album_id, toc_source, toc)) = head
    else {
        return Ok(not_found());
    };
    // MusicBrainz's "attach this CD" page takes the TOC as "first last leadout offsets…".
    let attach = discid.as_ref().zip(toc.as_ref()).map(|(d, t)| {
        let n = t.split('+').nth(1).unwrap_or("0");
        format!("https://musicbrainz.org/cdtoc/attach?id={d}&tracks={n}&toc={t}")
    });
    let flags: Vec<Flag> = conn
        .prepare(
            "SELECT id, code, blocking, detail, resolved_at, resolution FROM flag WHERE disc_id = ?
             ORDER BY resolved_at IS NOT NULL, blocking DESC, id",
        )?
        .query_map([id], |r| {
            let code: String = r.get(1)?;
            Ok(Flag {
                id: r.get(0)?,
                about: about(&code),
                code,
                blocking: r.get(2)?,
                detail: r.get(3)?,
                resolved_at: r.get(4)?,
                resolution: r.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let tracks: Vec<LocalTrack> = conn
        .prepare("SELECT position, path, tags, coalesce(samples, 0) FROM source_track WHERE disc_id = ? ORDER BY position")?
        .query_map([id], |r| {
            let path: String = r.get(1)?;
            let tags: String = r.get(2)?;
            let title = serde_json::from_str::<serde_json::Value>(&tags)
                .ok()
                .and_then(|t| t["TITLE"][0].as_str().map(str::to_string))
                .unwrap_or_default();
            Ok(LocalTrack {
                n: r.get::<_, i64>(0)? as usize,
                file: path.rsplit('/').next().unwrap_or(&path).to_string(),
                title,
                seconds: r.get::<_, i64>(3)? as f64 / 44_100.0,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let (_, evidence) = identify::evidence(&conn, id)?;
    let candidates: Vec<Candidate> = evidence
        .into_iter()
        .map(|e| Candidate {
            rows: compare(&tracks, &e),
            e,
        })
        .collect();
    let imported: Vec<(String, Option<String>)> = conn
        .prepare(
            "SELECT i.folder, (SELECT coalesce(x.release_id, x.folder) FROM disc x WHERE x.folder = i.folder)
             FROM import i WHERE i.disc_id = ? AND i.folder NOT LIKE 'duplicate:%'",
        )?
        .query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let plan: Option<(String, Option<String>, Option<i64>)> = conn
        .query_row(
            "SELECT via, release_id, medium FROM plan WHERE disc_id = ? ORDER BY id DESC LIMIT 1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let fixes: Vec<(String, String, String)> = conn
        .prepare("SELECT kind, detail, created_at FROM autofix WHERE disc_id = ? AND undone_at IS NULL ORDER BY id")?
        .query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let open_blocking = flags.iter().any(|f| f.blocking && f.resolved_at.is_none());
    let ctx = minijinja::context! {
        user => Serde(&user), id, folder, disc_in_folder, album, artist, discid, mb_album_id, toc_source, attach,
        flags => Serde(&flags), tracks => Serde(&tracks), candidates => Serde(&candidates),
        imported, plan, fixes, open_blocking, msg => q.msg, err => q.err,
    };
    Ok(app.render("review_disc.html", ctx)?.into_response())
}

fn compare(ours: &[LocalTrack], e: &identify::Evidence) -> Vec<Compare> {
    (0..ours.len().max(e.tracks.len()))
        .map(|i| {
            let o = ours.get(i);
            let t = e.tracks.get(i);
            let ours_s = o.map(|o| o.seconds);
            let theirs_s = t.and_then(|t| t.1).map(|ms| ms as f64 / 1000.0);
            Compare {
                n: i + 1,
                ours: o.map(|o| o.title.clone()).unwrap_or_default(),
                ours_s,
                theirs: t.map(|t| t.0.clone()).unwrap_or_default(),
                theirs_s,
                diff: ours_s.zip(theirs_s).map(|(a, b)| a - b),
            }
        })
        .collect()
}

fn back(id: i64, result: Result<String, String>) -> Response {
    let q = match result {
        Ok(m) => format!("msg={}", encode(&m)),
        Err(e) => format!("err={}", encode(&e)),
    };
    Redirect::to(&format!("/review/{id}?{q}")).into_response()
}

fn admin_only(user: &User) -> Option<Response> {
    (!user.admin).then(|| {
        (
            StatusCode::FORBIDDEN,
            "Only an admin can change the library.",
        )
            .into_response()
    })
}

/// Run a library-changing job on a blocking thread, one at a time, then import what's
/// now decided for that disc's source folder and rescan the library folders written.
async fn act<F>(app: Shared, disc_id: i64, job: F) -> Result<Response, AppError>
where
    F: FnOnce(&crate::config::Config, &mut Connection) -> anyhow::Result<String> + Send + 'static,
{
    let result = tokio::task::spawn_blocking(move || apply(&app, disc_id, job)).await?;
    Ok(back(disc_id, result.map_err(|e| format!("{e:#}"))))
}

/// The blocking part of `act`, for other pages' actions (Review → Cards).
pub(super) fn apply<F>(app: &super::App, disc_id: i64, job: F) -> anyhow::Result<String>
where
    F: FnOnce(&crate::config::Config, &mut Connection) -> anyhow::Result<String>,
{
    let _guard = app.writer.lock().unwrap_or_else(|p| p.into_inner());
    let mut conn = app.db()?;
    let msg = job(&app.cfg, &mut conn)?;
    let source: String = conn.query_row(
        "SELECT folder FROM source_disc WHERE id = ?",
        [disc_id],
        |r| r.get(0),
    )?;
    let mut online = mb::Mb::new();
    let opts = import::Options {
        dry_run: false,
        limit: None,
        folders: Some(vec![source]),
    };
    let s = import::run(&app.cfg, &mut conn, &mut online, &opts)?;
    scan::rescan(&app.cfg, &mut conn, &s.written)?;
    Ok(if s.imported > 0 {
        format!("{msg} Imported into the library.")
    } else {
        msg
    })
}

#[derive(Deserialize)]
pub struct MatchForm {
    release: String,
    medium: Option<String>,
}

pub async fn do_match(
    State(app): State<Shared>,
    user: User,
    Path(id): Path<i64>,
    Form(f): Form<MatchForm>,
) -> Result<Response, AppError> {
    if let Some(r) = admin_only(&user) {
        return Ok(r);
    }
    let medium = f
        .medium
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(str::parse::<u32>)
        .transpose();
    let Ok(medium) = medium else {
        return Ok(back(id, Err("The medium must be a number.".into())));
    };
    act(app, id, move |cfg, conn| {
        let mut online = mb::Mb::new();
        let m = manual::run(
            cfg,
            conn,
            &mut online,
            &id.to_string(),
            None,
            &f.release,
            medium,
        )?;
        Ok(format!(
            "Matched to {}, medium {} of {}.",
            m.release, m.medium, m.media_count
        ))
    })
    .await
}

pub async fn keep(
    State(app): State<Shared>,
    user: User,
    Path(id): Path<i64>,
) -> Result<Response, AppError> {
    if let Some(r) = admin_only(&user) {
        return Ok(r);
    }
    act(app, id, move |_, conn| {
        manual::keep_tags(conn, id)?;
        Ok("Keeping the rip's own tags.".to_string())
    })
    .await
}

#[derive(Deserialize)]
pub struct IgnoreForm {
    disc: i64,
}

pub async fn ignore(
    State(app): State<Shared>,
    user: User,
    Path(flag): Path<i64>,
    Form(f): Form<IgnoreForm>,
) -> Result<Response, AppError> {
    if let Some(r) = admin_only(&user) {
        return Ok(r);
    }
    manual::ignore(&app.db()?, flag)?;
    Ok(back(f.disc, Ok("Flag closed.".into())))
}
