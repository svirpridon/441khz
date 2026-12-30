//! Review → Covers: covers found for albums without one (`khz covers`, or the button
//! here), each waiting for a yes or no. "Use this" saves it to every disc of the album as
//! a cover edit would; "None of these" sets the album's candidates aside.

use super::auth::User;
use super::library::encode;
use super::{AppError, Shared};
use crate::{covers, mb};
use axum::Form;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use minijinja::value::Serde;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::sync::Mutex;

/// Albums shown at once; more appear as these are settled.
const PAGE: usize = 40;

/// The search the button started: where it is, and whether it's still going.
static SEARCH: Mutex<Option<(covers::Progress, bool)>> = Mutex::new(None);

#[derive(Deserialize)]
pub struct Flash {
    msg: Option<String>,
    err: Option<String>,
}

#[derive(Serialize)]
struct Choice {
    id: i64,
    thumb: String,
    note: String,
}

#[derive(Serialize)]
struct AlbumRow {
    key: String,
    title: String,
    artist: String,
    choices: Vec<Choice>,
}

fn forbidden() -> Response {
    (
        StatusCode::FORBIDDEN,
        "Only an admin can change the library.",
    )
        .into_response()
}

fn back(msg: Result<String, String>) -> Response {
    let q = match msg {
        Ok(m) => format!("msg={}", encode(&m)),
        Err(e) => format!("err={}", encode(&e)),
    };
    Redirect::to(&format!("/review/covers?{q}")).into_response()
}

pub async fn page(
    State(app): State<Shared>,
    user: User,
    Query(flash): Query<Flash>,
) -> Result<Response, AppError> {
    if !user.admin {
        return Ok(forbidden());
    }
    let conn = app.db()?;
    // Albums still without a cover: (key, title, artist).
    let coverless = "SELECT coalesce(release_id, folder) AS k, coalesce(max(album), '') AS title,
                            coalesce(max(albumartist), '') AS artist
                     FROM disc WHERE cover IS NULL GROUP BY k";
    let rows: Vec<(String, String, String, i64, String, String)> = conn
        .prepare(&format!(
            "SELECT a.k, a.title, a.artist, c.id, c.thumb, c.note
             FROM ({coverless}) a JOIN cover_candidate c ON c.album = a.k AND c.status = 'new'
             ORDER BY a.artist COLLATE NOCASE, a.title COLLATE NOCASE, a.k, c.id"
        ))?
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut albums: Vec<AlbumRow> = Vec::new();
    for (key, title, artist, id, thumb, note) in rows {
        if albums.last().is_none_or(|a| a.key != key) {
            albums.push(AlbumRow {
                key,
                title,
                artist,
                choices: vec![],
            });
        }
        albums
            .last_mut()
            .expect("just pushed")
            .choices
            .push(Choice { id, thumb, note });
    }
    let waiting = albums.len();
    albums.truncate(PAGE);
    let (total, unsearched, nothing): (i64, i64, i64) = conn.query_row(
        &format!(
            "SELECT count(*),
                    sum(a.k NOT IN (SELECT album FROM cover_search)),
                    sum(a.k IN (SELECT album FROM cover_search)
                        AND a.k NOT IN (SELECT album FROM cover_candidate WHERE status = 'new'))
             FROM ({coverless}) a"
        ),
        [],
        |r| {
            Ok((
                r.get(0)?,
                r.get::<_, Option<i64>>(1)?.unwrap_or(0),
                r.get::<_, Option<i64>>(2)?.unwrap_or(0),
            ))
        },
    )?;
    let search = SEARCH.lock().unwrap_or_else(|p| p.into_inner()).clone();
    let ctx = minijinja::context! {
        user => Serde(&user), albums => Serde(&albums), waiting, total, unsearched, nothing,
        searching => search.as_ref().is_some_and(|s| s.1),
        progress => search.map(|s| Serde(s.0)),
        msg => flash.msg, err => flash.err,
    };
    Ok(app.render("review_covers.html", ctx)?.into_response())
}

#[derive(Deserialize)]
pub struct FindForm {
    #[serde(default)]
    again: Option<String>,
}

/// Start looking for covers in the background (one search at a time).
pub async fn find(
    State(app): State<Shared>,
    user: User,
    Form(f): Form<FindForm>,
) -> Result<Response, AppError> {
    if !user.admin {
        return Ok(forbidden());
    }
    {
        let mut s = SEARCH.lock().unwrap_or_else(|p| p.into_inner());
        if s.as_ref().is_some_and(|s| s.1) {
            return Ok(back(Err("Already looking.".into())));
        }
        *s = Some((covers::Progress::default(), true));
    }
    let again = f.again.is_some();
    std::thread::spawn(move || {
        let result = (|| -> anyhow::Result<covers::Progress> {
            let conn = app.db()?;
            let albums = covers::todo(&conn, again)?;
            let (mut mb, mut caa) = (mb::Mb::new(), covers::Caa::new());
            covers::run(&conn, &mut mb, &mut caa, &albums, |p, _| {
                *SEARCH.lock().unwrap_or_else(|p| p.into_inner()) = Some((p.clone(), true));
            })
        })();
        let mut s = SEARCH.lock().unwrap_or_else(|p| p.into_inner());
        match result {
            Ok(p) => *s = Some((p, false)),
            Err(e) => {
                eprintln!("covers: {e:#}");
                let mut p = s.take().map(|s| s.0).unwrap_or_default();
                p.errors += 1;
                *s = Some((p, false));
            }
        }
    });
    Ok(Redirect::to("/review/covers").into_response())
}

/// Save a candidate as its album's cover.
pub async fn use_one(
    State(app): State<Shared>,
    user: User,
    Path(id): Path<i64>,
) -> Result<Response, AppError> {
    if !user.admin {
        return Ok(forbidden());
    }
    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<String> {
        let (album, url): (String, String) = app.db()?.query_row(
            "SELECT album, url FROM cover_candidate WHERE id = ?",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let bytes = super::edit::fetch_image(&url)?;
        let msg = super::edit::save_cover(&app, &album, &bytes)?;
        let conn = app.db()?;
        conn.execute(
            "UPDATE cover_candidate SET status = CASE id WHEN ? THEN 'used' ELSE 'rejected' END
             WHERE album = ? AND status = 'new'",
            params![id, album],
        )?;
        Ok(msg)
    })
    .await?;
    Ok(back(result.map_err(|e| format!("{e:#}"))))
}

#[derive(Deserialize)]
pub struct NoneForm {
    album: String,
}

/// None of an album's candidates is right.
pub async fn none(
    State(app): State<Shared>,
    user: User,
    Form(f): Form<NoneForm>,
) -> Result<Response, AppError> {
    if !user.admin {
        return Ok(forbidden());
    }
    app.db()?.execute(
        "UPDATE cover_candidate SET status = 'rejected' WHERE album = ? AND status = 'new'",
        [&f.album],
    )?;
    Ok(Redirect::to("/review/covers").into_response())
}
