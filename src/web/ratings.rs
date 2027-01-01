//! 👍/👎, per user, on the recording: rate a song once and it counts wherever that
//! recording appears. Tracks without a recording ID are rated on their own.
//!
//! A rating has a level: general ("my music"), a collection (given while playing it) or a
//! station (given while its DJ plays). The most specific one counts; a station falls back
//! to the collection the song counts in there, then to general.

use super::auth::User;
use super::{AppError, Shared};
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::json;

/// SQL for a track's rating subject; `t` is the track table.
pub const SUBJECT: &str =
    "CASE WHEN coalesce(t.recording_id, '') != '' THEN 'rec:' || t.recording_id
     ELSE 'track:' || t.file || '#' || coalesce(t.start_sample, 0) END";

/// Where a rating applies.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Level {
    General,
    Collection(i64),
    Station(i64),
}

impl Level {
    /// `""`, `collection:<id>` or `station:<id>`; anything else is `None`.
    pub fn parse(s: &str) -> Option<Level> {
        match s.split_once(':') {
            None if s.is_empty() => Some(Level::General),
            Some(("collection", id)) => id.parse().ok().map(Level::Collection),
            Some(("station", id)) => id.parse().ok().map(Level::Station),
            _ => None,
        }
    }

    pub fn scope(self) -> String {
        match self {
            Level::General => String::new(),
            Level::Collection(id) => format!("collection:{id}"),
            Level::Station(id) => format!("station:{id}"),
        }
    }

    /// Your own main collection (the Library) is the general level.
    pub fn for_user(self, conn: &Connection, user: i64) -> rusqlite::Result<Level> {
        Ok(match self {
            Level::Collection(id) if super::lists::main_collection(conn, user)? == Some(id) => {
                Level::General
            }
            l => l,
        })
    }

    /// The collection or station's name, for "👍 in Evening"; `None` for general or
    /// one that no longer exists.
    pub fn name(self, conn: &Connection) -> rusqlite::Result<Option<String>> {
        let (sql, id) = match self {
            Level::General => return Ok(None),
            Level::Collection(id) => ("SELECT name FROM collection WHERE id = ?", id),
            Level::Station(id) => ("SELECT name FROM station WHERE id = ?", id),
        };
        conn.query_row(sql, [id], |r| r.get(0)).optional()
    }
}

/// A track's rating subject; `None` if no such track.
pub fn subject_of(conn: &Connection, track: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        &format!("SELECT {SUBJECT} FROM track t WHERE t.id = ?"),
        [track],
        |r| r.get(0),
    )
    .optional()
}

/// This user's rating of `subject` at exactly `level` (0 = none).
pub fn value(conn: &Connection, user: i64, level: Level, subject: &str) -> rusqlite::Result<i64> {
    Ok(conn
        .query_row(
            "SELECT value FROM rating WHERE user_id = ? AND scope = ? AND subject = ?",
            params![user, level.scope(), subject],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(0))
}

/// What a station's collections say of a song, when it has no rating at the station: 👎 in
/// any of those holding it wins (muted is muted), else 👍 in any. The main collection
/// rates generally, so it isn't one of these.
fn from_collections(
    conn: &Connection,
    user: i64,
    station: i64,
    subject: &str,
) -> rusqlite::Result<i64> {
    conn.query_row(
        &format!(
            "SELECT min(r.value) FROM station_source ss
               JOIN rating r ON r.scope = 'collection:' || ss.collection_id AND r.user_id = ?3 AND r.subject = ?2
             WHERE ss.station_id = ?1 AND EXISTS (
               SELECT 1 FROM collection_track ct JOIN track t ON t.id = ct.track_id
               WHERE ct.collection_id = ss.collection_id AND {SUBJECT} = ?2)"
        ),
        params![station, subject, user],
        |r| Ok(r.get::<_, Option<i64>>(0)?.unwrap_or(0)),
    )
}

/// What a song inherits at `level` when it has no rating of its own there.
pub fn inherited(
    conn: &Connection,
    user: i64,
    level: Level,
    subject: &str,
) -> rusqlite::Result<i64> {
    let general = || value(conn, user, Level::General, subject);
    match level {
        Level::General => Ok(0),
        Level::Collection(_) => general(),
        Level::Station(id) => {
            let v = from_collections(conn, user, id, subject)?;
            if v != 0 {
                return Ok(v);
            }
            general()
        }
    }
}

/// Set (+1 / −1) or clear (0) a rating at a level.
pub fn set(
    conn: &Connection,
    user: i64,
    level: Level,
    subject: &str,
    value: i64,
) -> rusqlite::Result<()> {
    if value == 0 {
        conn.execute(
            "DELETE FROM rating WHERE user_id = ? AND scope = ? AND subject = ?",
            params![user, level.scope(), subject],
        )?;
    } else {
        conn.execute(
            "INSERT INTO rating (user_id, scope, subject, value) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (user_id, scope, subject) DO UPDATE SET value = ?4, at = excluded.at",
            params![user, level.scope(), subject, value.signum()],
        )?;
    }
    Ok(())
}

#[derive(Deserialize)]
pub struct ScopeQuery {
    #[serde(default)]
    scope: String,
}

fn bad_scope() -> Response {
    (StatusCode::UNPROCESSABLE_ENTITY, "unknown scope").into_response()
}

/// `{subject, value, inherited, scope, label}` for a rate box.
fn describe(
    conn: &Connection,
    user: i64,
    level: Level,
    subject: String,
) -> rusqlite::Result<serde_json::Value> {
    Ok(json!({
        "value": value(conn, user, level, &subject)?,
        "inherited": inherited(conn, user, level, &subject)?,
        "scope": level.scope(),
        "label": level.name(conn)?,
        "subject": subject,
    }))
}

/// `GET /api/rating/<track id>?scope=…`: this level's rating and what it inherits.
pub async fn get(
    State(app): State<Shared>,
    user: User,
    Path(track): Path<String>,
    Query(q): Query<ScopeQuery>,
) -> Result<Response, AppError> {
    let Some(level) = Level::parse(&q.scope) else {
        return Ok(bad_scope());
    };
    let conn = app.db()?;
    let level = level.for_user(&conn, user.id)?;
    Ok(match subject_of(&conn, &track)? {
        Some(subject) => Json(describe(&conn, user.id, level, subject)?).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    })
}

#[derive(Deserialize)]
pub struct Rate {
    value: i64,
    #[serde(default)]
    scope: String,
}

/// `PUT /api/rating/<track id>` with `{"value": 1 | -1 | 0, "scope": "…"}`.
pub async fn put(
    State(app): State<Shared>,
    user: User,
    Path(track): Path<String>,
    Json(r): Json<Rate>,
) -> Result<Response, AppError> {
    if !(-1..=1).contains(&r.value) {
        return Ok((StatusCode::UNPROCESSABLE_ENTITY, "value must be 1, -1 or 0").into_response());
    }
    let Some(level) = Level::parse(&r.scope) else {
        return Ok(bad_scope());
    };
    let conn = app.db()?;
    let level = level.for_user(&conn, user.id)?;
    let Some(subject) = subject_of(&conn, &track)? else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    if level != Level::General && level.name(&conn)?.is_none() {
        return Ok(bad_scope());
    }
    set(&conn, user.id, level, &subject, r.value)?;
    Ok(Json(describe(&conn, user.id, level, subject)?).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ratings_follow_the_recording_and_fall_back_by_level() {
        let dir = std::env::temp_dir().join(format!("khz-rating-test-{}", std::process::id()));
        let conn = crate::db::open(&dir.join("t.db")).unwrap();
        conn.execute_batch(
            "INSERT INTO user (name, password_hash) VALUES ('a', 'x'), ('b', 'x');
             INSERT INTO disc (folder, media, fingerprint) VALUES ('cd/1', 'cd', ''), ('cd/2', 'cd', '');
             INSERT INTO track (id, folder, position, file, recording_id, tags) VALUES
               ('cd/1/01', 'cd/1', 1, 'cd/1/01.flac', 'rec-x', '{}'),
               ('cd/2/05', 'cd/2', 5, 'cd/2/05.flac', 'rec-x', '{}'),
               ('cd/2/06', 'cd/2', 6, 'cd/2/06.flac', NULL, '{}');
             INSERT INTO collection (id, name, owner) VALUES (1, 'Rock', 1), (2, 'Quiet', 1);
             INSERT INTO collection_album (collection_id, album_key) VALUES (1, 'cd/1'), (2, 'cd/2');
             INSERT INTO station (id, name, owner) VALUES (1, 'Evening', 1);
             INSERT INTO station_source VALUES (1, 2), (1, 1);",
        )
        .unwrap();
        let g = Level::General;
        let s = subject_of(&conn, "cd/1/01").unwrap().unwrap();
        assert_eq!(s, "rec:rec-x");
        set(&conn, 1, g, &s, 1).unwrap();
        // Same recording on another album: same rating. Another user: their own.
        let s5 = subject_of(&conn, "cd/2/05").unwrap().unwrap();
        assert_eq!(value(&conn, 1, g, &s5).unwrap(), 1);
        assert_eq!(value(&conn, 2, g, &s5).unwrap(), 0);
        assert_eq!(
            subject_of(&conn, "cd/2/06").unwrap().unwrap(),
            "track:cd/2/06.flac#0"
        );
        assert!(subject_of(&conn, "nope").unwrap().is_none());

        // Evening plays Quiet and Rock, and the song is in both: 👍 in one shows through,
        // and 👎 in either wins.
        let ev = Level::Station(1);
        assert_eq!(inherited(&conn, 1, ev, &s).unwrap(), 1);
        set(&conn, 1, Level::Collection(1), &s, -1).unwrap();
        assert_eq!(inherited(&conn, 1, ev, &s).unwrap(), -1);
        set(&conn, 1, Level::Collection(2), &s, 1).unwrap();
        assert_eq!(inherited(&conn, 1, ev, &s).unwrap(), -1);
        set(&conn, 1, Level::Collection(1), &s, 1).unwrap();
        set(&conn, 1, g, &s, -1).unwrap();
        assert_eq!(inherited(&conn, 1, ev, &s).unwrap(), 1);
        set(&conn, 1, g, &s, 1).unwrap();
        assert_eq!(inherited(&conn, 1, Level::Collection(2), &s).unwrap(), 1);
        set(&conn, 1, ev, &s, 1).unwrap();
        assert_eq!(value(&conn, 1, ev, &s).unwrap(), 1);
        assert_eq!(value(&conn, 1, g, &s).unwrap(), 1);

        // Deleting a station or collection takes its ratings with it.
        conn.execute("DELETE FROM station WHERE id = 1", [])
            .unwrap();
        conn.execute("DELETE FROM collection WHERE id = 2", [])
            .unwrap();
        let n: i64 = conn
            .query_row("SELECT count(*) FROM rating", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 2); // general + Rock
        set(&conn, 1, g, &s, 0).unwrap();
        assert_eq!(value(&conn, 1, g, &s).unwrap(), 0);

        assert_eq!(Level::parse("station:3"), Some(Level::Station(3)));
        assert_eq!(Level::parse(""), Some(Level::General));
        assert_eq!(Level::parse("collection:x"), None);
        assert_eq!(Level::parse("rock"), None);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
