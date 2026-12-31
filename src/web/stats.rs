//! Your listening, summed up (`/history/stats`), and everything that's yours as JSON
//! (`/api/export`): the no-lock-in promise for listening data, ratings and collections.

use super::auth::User;
use super::{AppError, Shared};
use axum::Json;
use axum::extract::{Query, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use minijinja::value::Serde;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// What a listening event is about: the recording when known, else the exact track, so
/// plays of one song on two albums add up (like ratings).
const EVENT_SUBJECT: &str = "CASE WHEN coalesce(recording_id, '') != '' THEN 'rec:' || recording_id
     ELSE 'track:' || coalesce(file, track_id) || '#' || coalesce(start_sample, 0) END";

/// One song's numbers over the chosen period. The first six fields are what the player
/// needs to queue it.
#[derive(Serialize, Clone)]
struct Song {
    id: String,
    title: String,
    artist: String,
    album: String,
    cover: Option<String>,
    seconds: f64,
    album_key: Option<String>,
    plays: i64,
    completes: i64,
    skips: i64,
    /// Average position of the skips, in seconds.
    skip_at: Option<f64>,
    /// Restarts plus returns: times you went back for it.
    again: i64,
    last: String,
}

#[derive(Serialize)]
struct Artist {
    name: String,
    completes: i64,
}

#[derive(Serialize, Default)]
struct Totals {
    plays: i64,
    completes: i64,
    skips: i64,
    hours: f64,
    songs: i64,
}

#[derive(Deserialize)]
pub struct Period {
    days: Option<String>,
}

/// `30`, `365` or everything.
fn since(p: &Period) -> (String, &'static str) {
    match p.days.as_deref() {
        Some("30") => ("-30 days".into(), "30"),
        Some("365") => ("-365 days".into(), "365"),
        _ => (String::new(), "all"),
    }
}

/// Current details for a song: its last-played track if that still exists, else any
/// track of the same recording (a file split since keeps its recording).
fn describe(
    conn: &Connection,
    track: &str,
    subject: &str,
) -> rusqlite::Result<Option<(String, String, String, String, Option<String>, f64, String)>> {
    const SELECT: &str = "SELECT t.id, coalesce(t.title, ''), coalesce(t.artist, ''), coalesce(d.album, d.folder),
            CASE WHEN d.cover IS NOT NULL THEN '/thumb/' || d.folder || '?v=' || substr(d.fingerprint, 1, 8) END,
            coalesce(t.samples, 0) * 1.0 / coalesce(t.sample_rate, 44100), coalesce(d.release_id, d.folder)
         FROM track t JOIN disc d ON d.folder = t.folder";
    let row = |r: &rusqlite::Row| {
        Ok((
            r.get(0)?,
            r.get(1)?,
            r.get(2)?,
            r.get(3)?,
            r.get(4)?,
            r.get(5)?,
            r.get(6)?,
        ))
    };
    if let Some(found) = conn
        .query_row(&format!("{SELECT} WHERE t.id = ?"), [track], row)
        .optional()?
    {
        return Ok(Some(found));
    }
    match subject.strip_prefix("rec:") {
        Some(rec) => conn
            .query_row(
                &format!("{SELECT} WHERE t.recording_id = ? LIMIT 1"),
                [rec],
                row,
            )
            .optional(),
        None => Ok(None),
    }
}

fn songs(conn: &Connection, user: i64, from: &str) -> anyhow::Result<Vec<Song>> {
    let mut stmt = conn.prepare(&format!(
        "WITH e AS (SELECT *, {EVENT_SUBJECT} AS subj FROM event
                     WHERE user_id = ?1 AND (?2 = '' OR at >= strftime('%Y-%m-%dT%H:%M:%fZ', 'now', ?2)))
         SELECT subj, sum(kind = 'start'), sum(kind = 'complete'), sum(kind = 'skip'),
                avg(CASE WHEN kind = 'skip' THEN position_s END), sum(kind IN ('restart', 'return')), max(at),
                (SELECT e2.track_id FROM e e2 WHERE e2.subj = e.subj ORDER BY e2.at DESC LIMIT 1)
         FROM e GROUP BY subj"
    ))?;
    let raw: Vec<(String, i64, i64, i64, Option<f64>, i64, String, String)> = stmt
        .query_map(params![user, from], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::with_capacity(raw.len());
    for (subj, plays, completes, skips, skip_at, again, last, track) in raw {
        let (id, title, artist, album, cover, seconds, album_key) =
            match describe(conn, &track, &subj)? {
                Some((id, t, a, al, c, s, k)) => (id, t, a, al, c, s, Some(k)),
                // Gone from the library: still counted, shown by its old track ID.
                None => (
                    track.clone(),
                    track,
                    String::new(),
                    String::new(),
                    None,
                    0.0,
                    None,
                ),
            };
        out.push(Song {
            id,
            title,
            artist,
            album,
            cover,
            seconds,
            album_key,
            plays,
            completes,
            skips,
            skip_at,
            again,
            last,
        });
    }
    Ok(out)
}

fn top(
    songs: &[Song],
    keep: impl Fn(&Song) -> bool,
    key: impl Fn(&Song) -> (i64, String),
) -> Vec<Song> {
    let mut v: Vec<Song> = songs.iter().filter(|s| keep(s)).cloned().collect();
    v.sort_by_key(|s| std::cmp::Reverse(key(s)));
    v.truncate(25);
    v
}

pub async fn page(
    State(app): State<Shared>,
    user: User,
    Query(p): Query<Period>,
) -> Result<Response, AppError> {
    let conn = app.db()?;
    let (from, period) = since(&p);
    let all = songs(&conn, user.id, &from)?;
    let played = top(&all, |s| s.completes > 0, |s| (s.completes, s.last.clone()));
    let skipped = top(&all, |s| s.skips > 0, |s| (s.skips, s.last.clone()));
    let again = top(&all, |s| s.again > 0, |s| (s.again, s.last.clone()));
    let artists: Vec<Artist> = conn
        .prepare(
            "SELECT coalesce(nullif(t.artist, ''), '(unknown)'), count(*) FROM event e JOIN track t ON t.id = e.track_id
             WHERE e.user_id = ?1 AND e.kind = 'complete' AND (?2 = '' OR e.at >= strftime('%Y-%m-%dT%H:%M:%fZ', 'now', ?2))
             GROUP BY 1 ORDER BY 2 DESC, 1 LIMIT 15",
        )?
        .query_map(params![user.id, from], |r| Ok(Artist { name: r.get(0)?, completes: r.get(1)? }))?
        .collect::<rusqlite::Result<_>>()?;
    let totals = conn.query_row(
        "SELECT count(*) FILTER (WHERE kind = 'start'), count(*) FILTER (WHERE kind = 'complete'),
                count(*) FILTER (WHERE kind = 'skip'),
                coalesce(sum(CASE kind WHEN 'complete' THEN duration_s WHEN 'skip' THEN position_s END), 0) / 3600.0
         FROM event WHERE user_id = ?1 AND (?2 = '' OR at >= strftime('%Y-%m-%dT%H:%M:%fZ', 'now', ?2))",
        params![user.id, from],
        |r| Ok(Totals { plays: r.get(0)?, completes: r.get(1)?, skips: r.get(2)?, hours: r.get(3)?, songs: 0 }),
    )?;
    let totals = Totals {
        songs: all.iter().filter(|s| s.plays > 0).count() as i64,
        ..totals
    };
    let ctx = minijinja::context! { section => "history",
        user => Serde(&user), period, totals => Serde(&totals), played => Serde(&played),
        skipped => Serde(&skipped), again => Serde(&again), artists => Serde(&artists),
    };
    Ok(app.render("stats.html", ctx)?.into_response())
}

// ---------- export ----------

fn rows(conn: &Connection, sql: &str, args: impl rusqlite::Params) -> anyhow::Result<Vec<Value>> {
    let mut stmt = conn.prepare(sql)?;
    let names: Vec<String> = stmt.column_names().map(str::to_string).collect();
    let out = stmt
        .query_map(args, |r| {
            let mut m = serde_json::Map::new();
            for (i, n) in names.iter().enumerate() {
                let v = match r.get_ref(i)? {
                    rusqlite::types::ValueRef::Null => Value::Null,
                    rusqlite::types::ValueRef::Integer(x) => json!(x),
                    rusqlite::types::ValueRef::Real(x) => json!(x),
                    rusqlite::types::ValueRef::Text(t) => json!(String::from_utf8_lossy(t)),
                    rusqlite::types::ValueRef::Blob(_) => Value::Null,
                };
                m.insert(n.clone(), v);
            }
            Ok(Value::Object(m))
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(out)
}

/// Everything that belongs to you, as one JSON document.
pub fn export(conn: &Connection, library: &std::path::Path, user: &User) -> anyhow::Result<Value> {
    let ratings = rows(
        conn,
        "SELECT r.subject, r.value, r.at,
                CASE WHEN r.scope = '' THEN 'general'
                     WHEN r.scope LIKE 'collection:%' THEN 'collection: ' || coalesce((SELECT c.name FROM collection c WHERE 'collection:' || c.id = r.scope), r.scope)
                     WHEN r.scope LIKE 'station:%' THEN 'station: ' || coalesce((SELECT s.name FROM station s WHERE 'station:' || s.id = r.scope), r.scope)
                     ELSE r.scope END AS level,
                (SELECT t.title FROM track t WHERE 'rec:' || t.recording_id = r.subject
                    OR 'track:' || t.file || '#' || coalesce(t.start_sample, 0) = r.subject LIMIT 1) AS title,
                (SELECT t.artist FROM track t WHERE 'rec:' || t.recording_id = r.subject
                    OR 'track:' || t.file || '#' || coalesce(t.start_sample, 0) = r.subject LIMIT 1) AS artist
         FROM rating r WHERE r.user_id = ? ORDER BY r.at",
        [user.id],
    )?;
    let events = rows(
        conn,
        "SELECT uuid, kind, track_id, file, start_sample, recording_id, position_s, duration_s, at, received_at,
                device, source, context
         FROM event WHERE user_id = ? ORDER BY at, rowid",
        [user.id],
    )?;
    let mut collections = rows(
        conn,
        "SELECT c.id, c.name, c.created_at, c.main = 1 AS main, c.guided = 1 AS guided,
                CASE WHEN c.guided = 1 THEN coalesce((SELECT s.name FROM collection s WHERE s.id = c.source_id), 'library') END AS guide_source
         FROM collection c WHERE c.owner = ? ORDER BY c.id",
        [user.id],
    )?;
    for c in &mut collections {
        let id = c["id"].as_i64().unwrap_or(-1);
        let albums = rows(
            conn,
            "SELECT a.album_key, a.added_at,
                    (SELECT coalesce(min(d.album), min(d.folder)) FROM disc d WHERE coalesce(d.release_id, d.folder) = a.album_key) AS album,
                    (SELECT min(d.albumartist) FROM disc d WHERE coalesce(d.release_id, d.folder) = a.album_key) AS artist,
                    (SELECT json_group_array(json_object('track', p.track_id, 'title', t.title))
                       FROM collection_pick p LEFT JOIN track t ON t.id = p.track_id
                      WHERE p.collection_id = a.collection_id AND p.album_key = a.album_key) AS only_tracks
             FROM collection_album a WHERE a.collection_id = ? ORDER BY a.added_at",
            [id],
        )?;
        // Only some tracks: a list of them; the whole album: no `only_tracks`.
        let mut albums = albums;
        for a in &mut albums {
            let o = a.as_object_mut().expect("rows are objects");
            let picks: Value = o
                .remove("only_tracks")
                .and_then(|v| v.as_str().and_then(|s| serde_json::from_str(s).ok()))
                .unwrap_or(Value::Null);
            if picks.as_array().is_some_and(|p| !p.is_empty()) {
                o.insert("only_tracks".into(), picks);
            }
        }
        let decisions = rows(
            conn,
            "SELECT album_key, decision, decided_at FROM collection_review WHERE collection_id = ? ORDER BY decided_at",
            [id],
        )?;
        let o = c.as_object_mut().expect("rows are objects");
        o.remove("id");
        o.insert("albums".into(), Value::Array(albums));
        o.insert("guide_answers".into(), Value::Array(decisions));
    }
    let mut stations = rows(
        conn,
        "SELECT id, name, created_at FROM station WHERE owner = ? ORDER BY id",
        [user.id],
    )?;
    for st in &mut stations {
        let id = st["id"].as_i64().unwrap_or(-1);
        let sources = rows(
            conn,
            "SELECT c.name AS collection, ss.share FROM station_source ss JOIN collection c ON c.id = ss.collection_id
             WHERE ss.station_id = ? ORDER BY ss.position",
            [id],
        )?;
        let o = st.as_object_mut().expect("rows are objects");
        o.remove("id");
        o.insert("collections".into(), Value::Array(sources));
    }
    let playlists: Vec<Value> = crate::playlist::list(library, &user.name)?
        .into_iter()
        .map(|name| json!({ "name": name, "file": format!("playlists/{}/{name}.m3u8", user.name) }))
        .collect();
    Ok(json!({
        "format": "441khz-export/1",
        "user": user.name,
        "exported_at": conn.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%SZ', 'now')", [], |r| r.get::<_, String>(0))?,
        "server_version": crate::version::long(),
        "notes": "Ratings and events name songs by MusicBrainz recording ('rec:<id>') or by library file \
                  and start sample ('track:<file>#<sample>'). Albums are keyed by MusicBrainz release ID, \
                  or library folder when unknown. A rating's level is general, or a collection or station \
                  it was given in (the most specific one counts there). Playlists are M3U8 files in the library.",
        "ratings": ratings,
        "events": events,
        "collections": collections,
        "stations": stations,
        "playlists": playlists,
    }))
}

pub async fn download(State(app): State<Shared>, user: User) -> Result<Response, AppError> {
    let conn = app.db()?;
    let doc = export(&conn, &app.cfg.library, &user)?;
    let day = doc["exported_at"]
        .as_str()
        .unwrap_or("")
        .get(..10)
        .unwrap_or("")
        .to_string();
    let name = format!("441khz-{}-{day}.json", user.name);
    Ok((
        [(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{name}\""),
        )],
        Json(doc),
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plays_add_up_by_recording_and_export_has_everything() {
        let dir = std::env::temp_dir().join(format!("khz-stats-test-{}", std::process::id()));
        let conn = crate::db::open(&dir.join("t.db")).unwrap();
        conn.execute_batch(
            "INSERT INTO user (name, password_hash) VALUES ('a', 'x');
             INSERT INTO disc (folder, media, fingerprint, album) VALUES ('cd/1', 'cd', '', 'One'), ('cd/2', 'cd', '', 'Two');
             INSERT INTO track (id, folder, position, file, recording_id, title, tags) VALUES
               ('cd/1/01', 'cd/1', 1, 'cd/1/01.flac', 'rec-x', 'Song', '{}'),
               ('cd/2/05', 'cd/2', 5, 'cd/2/05.flac', 'rec-x', 'Song', '{}');
             INSERT INTO event (uuid, user_id, kind, track_id, recording_id, position_s, duration_s, at) VALUES
               ('1', 1, 'start', 'cd/1/01', 'rec-x', 0, 200, '2026-12-01T00:00:00Z'),
               ('2', 1, 'complete', 'cd/1/01', 'rec-x', 200, 200, '2026-12-01T00:03:20Z'),
               ('3', 1, 'start', 'cd/2/05', 'rec-x', 0, 200, '2026-12-02T00:00:00Z'),
               ('4', 1, 'skip', 'cd/2/05', 'rec-x', 30, 200, '2026-12-02T00:00:30Z'),
               ('5', 1, 'start', 'gone/01', NULL, 0, 100, '2026-12-03T00:00:00Z');
             INSERT INTO rating (user_id, subject, value) VALUES (1, 'rec:rec-x', 1);
             INSERT INTO collection (name, owner, main) VALUES ('Mine', 1, 1);
             INSERT INTO collection_album (collection_id, album_key) VALUES (1, 'cd/1');",
        )
        .unwrap();
        let s = songs(&conn, 1, "").unwrap();
        assert_eq!(s.len(), 2);
        let song = s.iter().find(|x| x.title == "Song").unwrap();
        assert_eq!(
            (song.plays, song.completes, song.skips, song.skip_at),
            (2, 1, 1, Some(30.0))
        );
        assert_eq!(
            song.id, "cd/2/05",
            "shown as the most recently played track"
        );
        assert!(s.iter().any(|x| x.id == "gone/01" && x.album_key.is_none()));
        let u = User {
            id: 1,
            name: "a".into(),
            admin: false,
        };
        let doc = export(&conn, &dir, &u).unwrap();
        assert_eq!(doc["events"].as_array().unwrap().len(), 5);
        assert_eq!(doc["ratings"][0]["title"], "Song");
        assert_eq!(doc["collections"][0]["albums"][0]["album"], "One");
        assert_eq!(doc["collections"][0]["main"], 1);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
