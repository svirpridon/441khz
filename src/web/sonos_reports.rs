//! Sonos play reports: the portal's "Reporting endpoint" is
//! `<public base>/smapi/reporting/v2.3`, so speakers `POST …/reporting/v2.3/timePlayed`
//! with JSON (any `/smapi/…/timePlayed` outside `radio/` is taken, so older settings still
//! work). We ask (in every reply) for a report as each song starts, then get one `final`
//! report when it stops. These become the same events the web player sends, with source
//! `sonos`:
//!
//! - the first report for a song → `start` (dated back by `timeSincePlaybackMillis`);
//! - `final` with `skip` and more than 10 s left → `skip` at that position;
//! - `final` within 10 s of the end (skipped or not) → `complete`;
//! - `final` anywhere else without `skip` (switched to something else, stopped) → nothing,
//!   as in the web player: choosing something else isn't a judgement.
//!
//! v2.1 reports carry no ID, so a repeat is spotted by time: the same song, same kind,
//! within a minute.

use super::events::{self, Incoming};
use super::{AppError, Shared};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, header};
use axum::response::{IntoResponse, Response};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;

/// What we ask the speakers for: a report as each song starts, and skips marked.
const REPLY: &str = r#"{"reports":{"sendUpdateAfterMillis":0,"sendPlaybackActions":true}}"#;

/// Within this much of the end, a song counts as played.
const END_SLACK_MS: u64 = 10_000;

#[derive(Deserialize)]
struct TimePlayed {
    #[serde(default)]
    items: Vec<Report>,
}

#[derive(Deserialize, Debug, Default)]
#[serde(rename_all = "camelCase")]
struct Report {
    #[serde(default)]
    container_id: String,
    #[serde(alias = "id")]
    object_id: Option<String>,
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    position_millis: u64,
    #[serde(default)]
    time_since_playback_millis: u64,
    /// v2.1 marks a skip as `"skip": {}`; v2.3 as `"actions": [{"skip": [...]}]`.
    skip: Option<serde_json::Value>,
    #[serde(default)]
    actions: Vec<serde_json::Value>,
}

impl Report {
    fn skipped(&self) -> bool {
        self.skip.is_some() || self.actions.iter().any(|a| a.get("skip").is_some())
    }
}

/// `album:<key>` → `/album/<key>`, `station:3` → `/stations/3`; other menus as `sonos:<id>`.
fn context(conn: &Connection, container: &str) -> anyhow::Result<Option<String>> {
    if container.is_empty() {
        return Ok(None);
    }
    if let Some(p) = super::sonos_queue::Program::parse(container) {
        return p.context(conn);
    }
    Ok(Some(match container.split_once(':') {
        Some(("album", k)) => format!("/album/{k}"),
        // Some tracks of an album, opened from a collection: played from that collection.
        Some(("palbum", rest)) => format!("/collection/{}", rest.split(':').next().unwrap_or("")),
        _ => format!("sonos:{container}"),
    }))
}

/// What a final report means, given the track's length (ms) if known.
fn outcome(r: &Report, length_ms: Option<u64>) -> Option<&'static str> {
    let near_end = length_ms.is_some_and(|l| r.position_millis + END_SLACK_MS >= l);
    match (near_end, r.skipped()) {
        (true, _) => Some("complete"),
        (false, true) => Some("skip"),
        (false, false) => None,
    }
}

/// An event like this one already logged within a minute of `at_ms`?
fn seen(
    conn: &Connection,
    user: i64,
    track: &str,
    kinds: &str,
    at_ms: i64,
) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM event WHERE user_id = ?1 AND track_id = ?2 AND source = 'sonos'
           AND instr(?3, ',' || kind || ',') > 0
           AND at BETWEEN strftime('%Y-%m-%dT%H:%M:%fZ', (?4 - 60000) / 1000.0, 'unixepoch')
                      AND strftime('%Y-%m-%dT%H:%M:%fZ', (?4 + 60000) / 1000.0, 'unixepoch'))",
        params![user, track, format!(",{kinds},"), at_ms],
        |r| r.get(0),
    )
}

fn iso(conn: &Connection, ms: i64) -> rusqlite::Result<String> {
    conn.query_row(
        "SELECT strftime('%Y-%m-%dT%H:%M:%fZ', ? / 1000.0, 'unixepoch')",
        [ms],
        |r| r.get(0),
    )
}

/// The track's length in ms, or `None` if it isn't ours or isn't known.
fn length_ms(conn: &Connection, track: &str) -> rusqlite::Result<Option<u64>> {
    Ok(conn
        .query_row(
            "SELECT samples, sample_rate FROM track WHERE id = ?",
            [track],
            |r| Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, Option<i64>>(1)?)),
        )
        .optional()?
        .and_then(|(s, rate)| match (s, rate) {
            (Some(s), Some(rate)) if rate > 0 => Some((s * 1000 / rate) as u64),
            _ => None,
        }))
}

/// Turn reports received at `now_ms` into new events.
fn convert(
    conn: &Connection,
    user: i64,
    items: &[Report],
    now_ms: i64,
) -> anyhow::Result<Vec<Incoming>> {
    let mut out = Vec::new();
    for r in items {
        let Some(track) = r.object_id.as_deref().and_then(|o| o.strip_prefix("tr:")) else {
            continue;
        };
        let length = length_ms(conn, track)?;
        let started = now_ms - r.time_since_playback_millis as i64;
        let event =
            |kind: &str, at_ms: i64, position_ms: Option<u64>| -> anyhow::Result<Incoming> {
                Ok(Incoming {
                    uuid: format!("sonos-{}", &super::random_token()?[..32]),
                    kind: kind.into(),
                    track: track.into(),
                    position: position_ms.map(|p| p as f64 / 1000.0),
                    duration: length.map(|l| l as f64 / 1000.0),
                    at: iso(conn, at_ms)?,
                    context: context(conn, &r.container_id)?,
                    device: Some("sonos".into()),
                    source: Some("sonos".into()),
                })
            };
        // A start for every song we hear about, once.
        if !seen(conn, user, track, "start", started)?
            && !out
                .iter()
                .any(|e: &Incoming| e.kind == "start" && e.track == track)
        {
            out.push(event("start", started, Some(0))?);
        }
        if r.kind == "final"
            && let Some(kind) = outcome(r, length)
            && !seen(conn, user, track, "complete,skip", now_ms)?
        {
            out.push(event(kind, now_ms, Some(r.position_millis))?);
        }
    }
    Ok(out)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// Reports (a `timePlayed` body) from `user`, received now: store them as events and
/// say what happened, for the log.
pub(super) fn ingest(
    conn: &mut Connection,
    user: i64,
    body: &str,
    now: i64,
) -> anyhow::Result<String> {
    let items = match serde_json::from_str::<TimePlayed>(body) {
        Ok(t) => t.items,
        Err(e) => return Ok(format!("unreadable ({e})")),
    };
    let batch = convert(conn, user, &items, now)?;
    let kinds: Vec<String> = batch
        .iter()
        .map(|e| format!("{} {}", e.kind, e.track))
        .collect();
    let (stored, rejected) = events::record(conn, user, batch)?;
    Ok(format!(
        "user {user}: {} report(s) → {stored} event(s) [{}]{}",
        items.len(),
        kinds.join(", "),
        if rejected.is_empty() {
            String::new()
        } else {
            format!(" rejected {rejected:?}")
        }
    ))
}

/// `POST /smapi/reporting/<version>/timePlayed` (or any other `…/timePlayed`);
/// `/smapi/radio/…` is the cloud queue.
pub async fn post(
    State(app): State<Shared>,
    Path(rest): Path<String>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    headers: HeaderMap,
    body: String,
) -> Result<Response, AppError> {
    if rest.starts_with("radio/") {
        return super::sonos_queue::handle(
            app,
            axum::http::Method::POST,
            rest,
            query,
            headers,
            body,
        )
        .await;
    }
    let reply = || ([(header::CONTENT_TYPE, "application/json")], REPLY).into_response();
    if !rest.ends_with("timePlayed") {
        eprintln!("smapi report /{rest}: not handled");
        return Ok(reply());
    }
    // The speakers send the account token as the bare Authorization value.
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let token = auth
        .strip_prefix("Bearer ")
        .unwrap_or(auth)
        .trim()
        .to_string();
    let now = now_ms();
    let summary = tokio::task::spawn_blocking(move || -> anyhow::Result<String> {
        let mut conn = app.db()?;
        let user = if token.is_empty() {
            super::smapi::anonymous_user(&conn)?
        } else {
            super::smapi::token_user(&conn, &token)?
        };
        let Some(user) = user else {
            return Ok("no account for this token".into());
        };
        ingest(&mut conn, user, &body, now)
    })
    .await??;
    eprintln!("smapi report {summary}");
    Ok(reply())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(json: &str) -> Report {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn reports_become_starts_skips_and_plays() {
        let dir =
            std::env::temp_dir().join(format!("khz-sonos-report-test-{}", std::process::id()));
        let mut conn = crate::db::open(&dir.join("t.db")).unwrap();
        conn.execute_batch(
            "INSERT INTO user (name, password_hash) VALUES ('a', 'x');
             INSERT INTO disc (folder, media, fingerprint) VALUES ('cd/1', 'cd', '');
             INSERT INTO track (id, folder, position, file, tags, samples, sample_rate) VALUES
               ('cd/1/01', 'cd/1', 1, 'cd/1/01.flac', '{}', 44100 * 200, 44100);",
        )
        .unwrap();
        let t0 = 1_798_560_000_000; // 2026-12-29T16:00:00Z
        let mut run = |json: &str, at: i64| {
            let r = report(json);
            let b = convert(&conn, 1, &[r], at).unwrap();
            let k: Vec<String> = b.iter().map(|e| e.kind.clone()).collect();
            events::record(&mut conn, 1, b).unwrap();
            k
        };
        let upd = r#"{"containerId":"station:1","objectId":"tr:cd/1/01","type":"update","positionMillis":3000,"timeSincePlaybackMillis":3000}"#;
        assert_eq!(run(upd, t0 + 3000), ["start"]);
        // The same start again (a retry) adds nothing.
        assert_eq!(run(upd, t0 + 3500), Vec::<String>::new());
        let skip = r#"{"containerId":"station:1","objectId":"tr:cd/1/01","type":"final","skip":{},"positionMillis":41000,"timeSincePlaybackMillis":41000}"#;
        assert_eq!(run(skip, t0 + 41000), ["skip"]);
        assert_eq!(run(skip, t0 + 41500), Vec::<String>::new());

        // Later: a final we never saw the start of, played to the end.
        let t1 = t0 + 3_600_000;
        let done = r#"{"containerId":"album:x","objectId":"tr:cd/1/01","type":"final","positionMillis":195000,"timeSincePlaybackMillis":196000}"#;
        assert_eq!(run(done, t1), ["start", "complete"]);
        // Switched away mid-song without a skip: a start, no judgement.
        let t2 = t1 + 3_600_000;
        let away = r#"{"containerId":"album:x","objectId":"tr:cd/1/01","type":"final","positionMillis":60000,"timeSincePlaybackMillis":60000}"#;
        assert_eq!(run(away, t2), ["start"]);

        let (src, ctx, pos): (String, String, f64) = conn
            .query_row(
                "SELECT source, context, position_s FROM event WHERE kind = 'skip'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            (src.as_str(), ctx.as_str(), pos),
            ("sonos", "/stations/1", 41.0)
        );
        let start: String = conn
            .query_row(
                "SELECT at FROM event WHERE kind = 'start' ORDER BY at LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(start, "2026-12-29T16:00:00.000Z");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn near_the_end_is_played_even_if_skipped() {
        let r = report(r#"{"type":"final","skip":{},"positionMillis":195000}"#);
        assert_eq!(outcome(&r, Some(200_000)), Some("complete"));
        assert_eq!(outcome(&r, None), Some("skip"));
        let v23 = report(
            r#"{"type":"final","actions":[{"skip":[{"positionMillis":2341}]}],"positionMillis":2341}"#,
        );
        assert_eq!(outcome(&v23, Some(200_000)), Some("skip"));
        let dir = std::env::temp_dir().join(format!("khz-context-test-{}", std::process::id()));
        let conn = crate::db::open(&dir.join("t.db")).unwrap();
        conn.execute(
            "INSERT INTO user (id, name, password_hash) VALUES (1, 'a', 'x')",
            [],
        )
        .unwrap();
        // A list sent from a Play button counts as played from the page it was sent from.
        let list = super::super::sonos_queue::SentList {
            title: "Road mix".into(),
            context: "/playlist/a/Road mix".into(),
            tracks: vec!["cd/1/01".into()],
        };
        let p = super::super::sonos_queue::send_list(&conn, 1, &list).unwrap();
        for (container, want) in [
            ("cdj:4", Some("/collection/4")),
            ("palbum:7:R", Some("/collection/7")),
            ("smapicontainer:2", Some("/stations/2")),
            (p.id().as_str(), Some("/playlist/a/Road mix")),
            ("smapicontainer:l99", None),
            ("artist:lib:X", Some("sonos:artist:lib:X")),
            ("", None),
        ] {
            assert_eq!(
                context(&conn, container).unwrap().as_deref(),
                want,
                "{container}"
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
