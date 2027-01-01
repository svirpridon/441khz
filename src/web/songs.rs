//! A collection as songs (`/collection/{id}/songs`): every track it plays, A–Z by title.
//! Searching there also finds songs in the rest of the catalog, to add one at a time. A
//! collection made for songs opens here (`collection.songs`).

use super::auth::User;
use super::library::encode;
use super::lists::{self, Item};
use super::{AppError, Shared, not_found};
use axum::Form;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use minijinja::value::Serde;
use rusqlite::{Connection, params_from_iter, types::Value};
use serde::{Deserialize, Serialize};

const PAGE: i64 = 500;
const OTHERS_SHOWN: i64 = 100;

#[derive(Serialize)]
pub struct Song {
    #[serde(flatten)]
    item: Item,
    album_key: String,
}

/// Title order: case and leading punctuation don't count.
pub const BY_TITLE: &str =
    "lower(ltrim(coalesce(t.title, ''), ' \"''“”‘’(.…')), lower(coalesce(t.artist, '')), t.id";

/// SQL for songs inside (or outside) the collection that hold every word of `q` in their
/// title, artist or album.
fn clause(coll: i64, inside: bool, q: &str) -> (String, Vec<Value>) {
    let mut sql = format!(
        "t.id {} (SELECT track_id FROM collection_track WHERE collection_id = ?)",
        if inside { "IN" } else { "NOT IN" }
    );
    let mut args: Vec<Value> = vec![coll.into()];
    for word in q.split_whitespace() {
        sql += " AND instr(lower(coalesce(t.title, '') || ' ' || coalesce(t.artist, '') || ' ' || coalesce(d.album, '')), lower(?)) > 0";
        args.push(word.to_string().into());
    }
    (sql, args)
}

fn count(conn: &Connection, coll: i64, q: &str) -> rusqlite::Result<i64> {
    let (sql, args) = clause(coll, true, q);
    conn.query_row(
        &format!("SELECT count(*) FROM track t JOIN disc d ON d.folder = t.folder WHERE {sql}"),
        params_from_iter(args),
        |r| r.get(0),
    )
}

fn songs(
    conn: &Connection,
    coll: i64,
    inside: bool,
    q: &str,
    limit: i64,
    offset: i64,
) -> rusqlite::Result<Vec<Song>> {
    let (sql, mut args) = clause(coll, inside, q);
    args.extend([limit.into(), offset.into()]);
    conn.prepare(&format!(
        "{} WHERE {sql} ORDER BY {BY_TITLE} LIMIT ? OFFSET ?",
        lists::ITEM_SELECT.replacen(
            "\n     FROM track",
            ", coalesce(d.release_id, d.folder)\n     FROM track",
            1
        )
    ))?
    .query_map(params_from_iter(args), |r| {
        Ok(Song {
            item: lists::item(r)?,
            album_key: r.get(6)?,
        })
    })?
    .collect()
}

#[derive(Deserialize)]
pub struct SongsQuery {
    q: Option<String>,
    page: Option<i64>,
    msg: Option<String>,
    err: Option<String>,
}

fn address(id: i64, q: &str, page: i64) -> String {
    let mut parts = Vec::new();
    if !q.is_empty() {
        parts.push(format!("q={}", encode(q)));
    }
    if page > 1 {
        parts.push(format!("page={page}"));
    }
    let sep = if parts.is_empty() { "" } else { "?" };
    format!("/collection/{id}/songs{sep}{}", parts.join("&"))
}

pub async fn page(
    State(app): State<Shared>,
    user: User,
    Path(id): Path<i64>,
    Query(sq): Query<SongsQuery>,
) -> Result<Response, AppError> {
    let conn = app.db()?;
    let Some(coll) = lists::collection(&conn, &user, id)? else {
        return Ok(not_found());
    };
    let q = sq.q.unwrap_or_default().trim().to_string();
    let total = count(&conn, id, &q)?;
    let pages = ((total + PAGE - 1) / PAGE).max(1);
    let page = sq.page.unwrap_or(1).clamp(1, pages);
    let inside = songs(&conn, id, true, &q, PAGE, (page - 1) * PAGE)?;
    // What else there is to add, for someone who can.
    let mut others = if coll.editable && !q.is_empty() {
        songs(&conn, id, false, &q, OTHERS_SHOWN + 1, 0)?
    } else {
        Vec::new()
    };
    let more = others.len() as i64 > OTHERS_SHOWN;
    others.truncate(OTHERS_SHOWN as usize);
    let targets: Vec<lists::Coll> = lists::collections(&conn, &user)?
        .into_iter()
        .filter(|c| c.editable)
        .collect();
    let root = format!("/collection/{id}");
    let ctx = minijinja::context! {
        section => "collections", user => Serde(&user), coll => Serde(&coll),
        here_path => format!("{root}/songs"), root, here => address(id, &q, page),
        prev => (page > 1).then(|| address(id, &q, page - 1)),
        next => (page < pages).then(|| address(id, &q, page + 1)),
        songs => Serde(&inside), others => Serde(&others), more, total, q, page_no => page, pages,
        targets => Serde(&targets), msg => sq.msg, err => sq.err,
    };
    Ok(app.render("songs.html", ctx)?.into_response())
}

#[derive(Deserialize)]
pub struct ChangeForm {
    action: String,
    song: String,
    q: Option<String>,
    page: Option<i64>,
}

/// The + and ✕ beside a song; answers with the list as it is now.
pub async fn change(
    State(app): State<Shared>,
    user: User,
    Path(id): Path<i64>,
    Form(f): Form<ChangeForm>,
) -> Result<Response, AppError> {
    let mut conn = app.db()?;
    let Some(coll) = lists::collection(&conn, &user, id)? else {
        return Ok(not_found());
    };
    if !coll.editable {
        return Ok((StatusCode::FORBIDDEN, "You can't change that collection.").into_response());
    }
    let tx = conn.transaction()?;
    match f.action.as_str() {
        "add" => {
            lists::add_tracks(&tx, id, &[&f.song])?;
        }
        "remove" => {
            lists::remove_tracks(&tx, id, &[&f.song])?;
        }
        _ => return Ok(StatusCode::BAD_REQUEST.into_response()),
    }
    tx.commit()?;
    let to = address(id, f.q.as_deref().unwrap_or(""), f.page.unwrap_or(1));
    Ok(Redirect::to(&to).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn songs_sort_by_title_and_search_both_sides() {
        let dir = std::env::temp_dir().join(format!("khz-songs-{}", std::process::id()));
        let conn = crate::db::open(&dir.join("t.db")).unwrap();
        conn.execute_batch(
            "INSERT INTO user (name, password_hash) VALUES ('u', 'x');
             INSERT INTO collection (id, name, owner, songs) VALUES (1, 'C', 1, 1);
             INSERT INTO disc (folder, media, medium, album, fingerprint) VALUES
               ('a', 'cd', 1, 'Hits', ''), ('b', 'cd', 1, 'Other', '');
             INSERT INTO track (id, folder, position, file, tags, title, artist) VALUES
               ('a/01', 'a', 1, 'a/01', '{}', 'zebra', 'Queen'),
               ('a/02', 'a', 2, 'a/02', '{}', '(Apple) Song', 'Queen'),
               ('a/03', 'a', 3, 'a/03', '{}', 'Mango', 'Queen'),
               ('b/01', 'b', 1, 'b/01', '{}', 'Banana', 'Abba');",
        )
        .unwrap();
        lists::add_tracks(&conn, 1, &["a/01", "a/02", "b/01"]).unwrap();
        let ids = |inside, q| -> Vec<String> {
            songs(&conn, 1, inside, q, 50, 0)
                .unwrap()
                .into_iter()
                .map(|s| s.item.id)
                .collect()
        };
        assert_eq!(ids(true, ""), ["a/02", "b/01", "a/01"]);
        assert_eq!(ids(true, "queen zeb"), ["a/01"]);
        assert_eq!(ids(true, "other"), ["b/01"]);
        assert_eq!(ids(false, "hits queen"), ["a/03"]);
        assert_eq!(count(&conn, 1, "queen").unwrap(), 2);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
