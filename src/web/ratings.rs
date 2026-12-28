//! 👍/👎, per user, on the recording: rate a song once and it counts wherever that
//! recording appears. Tracks without a recording ID are rated on their own.

use super::auth::User;
use super::{AppError, Shared};
use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::json;

/// SQL for a track's rating subject; `t` is the track table.
pub const SUBJECT: &str =
    "CASE WHEN coalesce(t.recording_id, '') != '' THEN 'rec:' || t.recording_id
     ELSE 'track:' || t.file || '#' || coalesce(t.start_sample, 0) END";

/// A track's subject and this user's rating of it (0 = none); `None` if no such track.
pub fn of_track(
    conn: &Connection,
    user: i64,
    track: &str,
) -> rusqlite::Result<Option<(String, i64)>> {
    conn.query_row(
        &format!(
            "SELECT s, coalesce((SELECT value FROM rating WHERE user_id = ?1 AND subject = s), 0)
             FROM (SELECT {SUBJECT} AS s FROM track t WHERE t.id = ?2)"
        ),
        params![user, track],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()
}

/// Set (+1 / −1) or clear (0) a rating.
pub fn set(conn: &Connection, user: i64, subject: &str, value: i64) -> rusqlite::Result<()> {
    if value == 0 {
        conn.execute(
            "DELETE FROM rating WHERE user_id = ? AND subject = ?",
            params![user, subject],
        )?;
    } else {
        conn.execute(
            "INSERT INTO rating (user_id, subject, value) VALUES (?1, ?2, ?3)
             ON CONFLICT (user_id, subject) DO UPDATE SET value = ?3, at = excluded.at",
            params![user, subject, value.signum()],
        )?;
    }
    Ok(())
}

/// `GET /api/rating/<track id>`: `{subject, value}` for the player bar.
pub async fn get(
    State(app): State<Shared>,
    user: User,
    Path(track): Path<String>,
) -> Result<Response, AppError> {
    Ok(match of_track(&app.db()?, user.id, &track)? {
        Some((subject, value)) => {
            Json(json!({ "subject": subject, "value": value })).into_response()
        }
        None => StatusCode::NOT_FOUND.into_response(),
    })
}

#[derive(Deserialize)]
pub struct Rate {
    value: i64,
}

/// `PUT /api/rating/<track id>` with `{"value": 1 | -1 | 0}`.
pub async fn put(
    State(app): State<Shared>,
    user: User,
    Path(track): Path<String>,
    Json(r): Json<Rate>,
) -> Result<Response, AppError> {
    if !(-1..=1).contains(&r.value) {
        return Ok((StatusCode::UNPROCESSABLE_ENTITY, "value must be 1, -1 or 0").into_response());
    }
    let conn = app.db()?;
    let Some((subject, _)) = of_track(&conn, user.id, &track)? else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    set(&conn, user.id, &subject, r.value)?;
    Ok(Json(json!({ "ok": true, "subject": subject, "value": r.value })).into_response())
}

#[cfg(test)]
mod tests {
    #[test]
    fn ratings_follow_the_recording() {
        let dir = std::env::temp_dir().join(format!("khz-rating-test-{}", std::process::id()));
        let conn = crate::db::open(&dir.join("t.db")).unwrap();
        conn.execute_batch(
            "INSERT INTO user (name, password_hash) VALUES ('a', 'x'), ('b', 'x');
             INSERT INTO disc (folder, media, fingerprint) VALUES ('cd/1', 'cd', ''), ('cd/2', 'cd', '');
             INSERT INTO track (id, folder, position, file, recording_id, tags) VALUES
               ('cd/1/01', 'cd/1', 1, 'cd/1/01.flac', 'rec-x', '{}'),
               ('cd/2/05', 'cd/2', 5, 'cd/2/05.flac', 'rec-x', '{}'),
               ('cd/2/06', 'cd/2', 6, 'cd/2/06.flac', NULL, '{}');",
        )
        .unwrap();
        let (s, v) = super::of_track(&conn, 1, "cd/1/01").unwrap().unwrap();
        assert_eq!((s.as_str(), v), ("rec:rec-x", 0));
        super::set(&conn, 1, &s, 1).unwrap();
        // Same recording on another album: same rating. Another user: their own.
        assert_eq!(super::of_track(&conn, 1, "cd/2/05").unwrap().unwrap().1, 1);
        assert_eq!(super::of_track(&conn, 2, "cd/2/05").unwrap().unwrap().1, 0);
        let (s6, _) = super::of_track(&conn, 1, "cd/2/06").unwrap().unwrap();
        assert_eq!(s6, "track:cd/2/06.flac#0");
        super::set(&conn, 1, &s, -1).unwrap();
        assert_eq!(super::of_track(&conn, 1, "cd/1/01").unwrap().unwrap().1, -1);
        super::set(&conn, 1, &s, 0).unwrap();
        assert_eq!(super::of_track(&conn, 1, "cd/1/01").unwrap().unwrap().1, 0);
        assert!(super::of_track(&conn, 1, "nope").unwrap().is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
