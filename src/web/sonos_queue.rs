//! Sonos cloud queue for stations, and for lists sent from a Play button (an album, a
//! playlist, a collection: `sonos_list`, all queued at the start, then it ends). The portal's "Radio endpoint" is
//! `<public base>/smapi/radio/v2.3`. A speaker uses it for a program whose ID has the
//! `smapicontainer:` form (found by trying: `station:1` was played through SOAP
//! getMetadata instead). It then asks `GET …/<container>/context`, `…/version` and
//! `…/itemWindow`, and posts `…/timePlayed`.
//!
//! Each playback session (the `X-Sonos-Playback-Id` header) has one queue in the database
//! (migration 20). The DJ tops it up; the web UI finds a room's queue from the item the
//! room is playing, and can change it, bumping its version so the speaker refetches.

use super::smapi::{Ctx, anonymous_user, public_base, token_user};
use super::stations::DjRequest;
use super::{AppError, Shared};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::collections::HashMap;

/// Songs kept behind the one playing, and the most the speaker gets ahead.
const KEEP_PLAYED: i64 = 20;
const AHEAD_MAX: usize = 20;
const CONTEXT_VERSION: &str = "CV:1";

/// What a cloud queue plays.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Program {
    Station(i64),
    /// One collection's DJ.
    Collection(i64),
    /// A fixed list (`sonos_list`).
    List(i64),
}

/// A list sent to a speaker.
pub(super) struct SentList {
    pub title: String,
    pub context: String,
    pub tracks: Vec<String>,
}

/// Keep `tracks` as a list a speaker can play. Lists no speaker has used for a month go.
pub(super) fn send_list(conn: &Connection, user: i64, list: &SentList) -> anyhow::Result<Program> {
    conn.execute(
        "DELETE FROM sonos_list WHERE created_at < datetime('now', '-30 days')
           AND NOT EXISTS (SELECT 1 FROM sonos_queue q WHERE q.container = 'smapicontainer:l' || sonos_list.id)",
        [],
    )?;
    conn.execute(
        "INSERT INTO sonos_list (user_id, title, context, tracks) VALUES (?, ?, ?, ?)",
        params![
            user,
            list.title,
            list.context,
            serde_json::to_string(&list.tracks)?
        ],
    )?;
    Ok(Program::List(conn.last_insert_rowid()))
}

pub(super) fn sent_list(conn: &Connection, id: i64) -> anyhow::Result<Option<SentList>> {
    let row: Option<(String, String, String)> = conn
        .query_row(
            "SELECT title, context, tracks FROM sonos_list WHERE id = ?",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    row.map(|(title, context, tracks)| {
        Ok(SentList {
            title,
            context,
            tracks: serde_json::from_str(&tracks)?,
        })
    })
    .transpose()
}

impl Program {
    /// `smapicontainer:3` (station), `smapicontainer:c5` (collection DJ),
    /// `smapicontainer:l7` (a sent list); the older
    /// `station:3` / `cdj:5` IDs too (Sonos favorites made before the switch).
    pub(super) fn parse(id: &str) -> Option<Program> {
        let (kind, rest) = id.split_once(':')?;
        match kind {
            "smapicontainer" => match (rest.strip_prefix('c'), rest.strip_prefix('l')) {
                (Some(c), _) => c.parse().ok().map(Program::Collection),
                (_, Some(l)) => l.parse().ok().map(Program::List),
                _ => rest.parse().ok().map(Program::Station),
            },
            "station" => rest.parse().ok().map(Program::Station),
            "cdj" => rest.parse().ok().map(Program::Collection),
            _ => None,
        }
    }

    /// The ID Sonos is given.
    pub(super) fn id(self) -> String {
        match self {
            Program::Station(n) => format!("smapicontainer:{n}"),
            Program::Collection(n) => format!("smapicontainer:c{n}"),
            Program::List(n) => format!("smapicontainer:l{n}"),
        }
    }

    /// What to ask the DJ for its next songs (None for a fixed list: no DJ).
    pub(super) fn dj(self, n: usize, upcoming: Vec<String>) -> Option<DjRequest> {
        Some(
            match self {
                Program::Station(id) => DjRequest::station(id, n),
                Program::Collection(id) => DjRequest::collection(id, n),
                Program::List(_) => return None,
            }
            .with_upcoming(upcoming),
        )
    }

    /// Where it's played from in the web UI, for the listening log.
    pub(super) fn context(self, conn: &Connection) -> anyhow::Result<Option<String>> {
        Ok(match self {
            Program::Station(n) => Some(format!("/stations/{n}")),
            Program::Collection(n) => Some(format!("/collection/{n}")),
            Program::List(n) => sent_list(conn, n)?.map(|l| l.context),
        })
    }
}

/// `radio/v2.3/smapicontainer:1/itemWindow` → (`smapicontainer:1`, `itemWindow`);
/// ratings are `…/item/<id>/rating`.
fn parse(rest: &str) -> Option<(String, String)> {
    let mut parts: Vec<&str> = rest.split('/').filter(|s| !s.is_empty()).collect();
    if parts.first() == Some(&"radio") {
        parts.remove(0);
    }
    // Any version segments (ours in the base URL, maybe another added by the speaker).
    while parts
        .first()
        .is_some_and(|p| p.starts_with('v') && !p.contains(':'))
    {
        parts.remove(0);
    }
    let container = parts.first()?.to_string();
    let resource = parts[1..].join("/");
    Some((container, resource))
}

fn json_reply(status: StatusCode, v: Value) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        v.to_string(),
    )
        .into_response()
}

fn error(status: StatusCode, reason: &str) -> Response {
    json_reply(
        status,
        json!({"error": {"errors": [{"domain": "global", "reason": reason, "message": reason}],
                          "code": status.as_u16(), "message": reason}}),
    )
}

fn reports() -> Value {
    json!({"sendUpdateAfterMillis": 0, "sendPlaybackActions": true})
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

// ---------- the queue in the database ----------

struct Queue {
    id: i64,
    container: String,
    version: i64,
    current: Option<i64>,
    dropped: i64,
}

fn queue(conn: &Connection, player: &str) -> rusqlite::Result<Option<Queue>> {
    conn.query_row(
        "SELECT id, container, version, current, dropped FROM sonos_queue WHERE player = ?",
        [player],
        |r| {
            Ok(Queue {
                id: r.get(0)?,
                container: r.get(1)?,
                version: r.get(2)?,
                current: r.get(3)?,
                dropped: r.get(4)?,
            })
        },
    )
    .optional()
}

/// A fresh run of `container` in this room (version bumped past the last one).
fn start(conn: &Connection, player: &str, user: i64, container: &str) -> rusqlite::Result<Queue> {
    conn.execute(
        "INSERT INTO sonos_queue (player, user_id, container) VALUES (?1, ?2, ?3)
         ON CONFLICT (player) DO UPDATE SET user_id = ?2, container = ?3, version = version + 1,
           current = NULL, dropped = 0, updated_at = datetime('now')",
        params![player, user, container],
    )?;
    let q = queue(conn, player)?.expect("just written");
    conn.execute("DELETE FROM sonos_queue_item WHERE queue_id = ?", [q.id])?;
    // Rooms nobody has played for a week.
    conn.execute(
        "DELETE FROM sonos_queue WHERE updated_at < datetime('now', '-7 days')",
        [],
    )?;
    Ok(q)
}

/// The queue's items in order: (item id, track id).
fn items(conn: &Connection, queue: i64) -> rusqlite::Result<Vec<(i64, String)>> {
    conn.prepare("SELECT id, track_id FROM sonos_queue_item WHERE queue_id = ? ORDER BY pos, id")?
        .query_map([queue], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect()
}

fn append(conn: &Connection, queue: i64, tracks: &[String]) -> rusqlite::Result<()> {
    let mut ins = conn.prepare(
        "INSERT INTO sonos_queue_item (queue_id, pos, track_id)
         VALUES (?1, (SELECT coalesce(max(pos), 0) + 1 FROM sonos_queue_item WHERE queue_id = ?1), ?2)",
    )?;
    for t in tracks {
        ins.execute(params![queue, t])?;
    }
    Ok(())
}

/// `q12` → 12.
pub(super) fn item_number(id: &str) -> Option<i64> {
    id.strip_prefix('q')?.parse().ok()
}

/// Which queue a request is for: the playback session (`RINCON_<speaker>:<session>`,
/// unique per start of a program). Not the speaker alone: two rooms started from one
/// account both arrive as the same speaker. Without the header, the account and program.
fn player_of(playback: &str, user: i64, container: &str) -> String {
    if playback.starts_with("RINCON_") {
        playback.to_string()
    } else {
        format!("user:{user}:{container}")
    }
}

// ---------- requests ----------

/// Everything under `/smapi/radio/`.
pub async fn handle(
    app: Shared,
    method: Method,
    rest: String,
    query: HashMap<String, String>,
    headers: HeaderMap,
    body: String,
) -> Result<Response, AppError> {
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let token = auth
        .strip_prefix("Bearer ")
        .unwrap_or(auth)
        .trim()
        .to_string();
    let playback = headers
        .get("x-sonos-playback-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let mut q: Vec<String> = query.iter().map(|(k, v)| format!("{k}={v}")).collect();
    q.sort();
    eprintln!(
        "smapi radio {method} /{rest} ?{} playback={playback:?} auth={}",
        q.join("&"),
        if token.is_empty() { "none" } else { "yes" },
    );
    let Some((container, resource)) = parse(&rest) else {
        return Ok(error(StatusCode::NOT_FOUND, "notFound"));
    };
    let Some(program) = Program::parse(&container) else {
        return Ok(error(StatusCode::NOT_FOUND, "notFound"));
    };
    let Some(speakers) = app.cfg.speaker_url.clone() else {
        return Ok(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "KHZ_SPEAKER_URL not set",
        ));
    };
    let images = public_base(&headers).unwrap_or_else(|| speakers.clone());
    let res = tokio::task::spawn_blocking(move || -> anyhow::Result<Response> {
        let mut conn = app.db()?;
        let user = if token.is_empty() {
            anonymous_user(&conn)?
        } else {
            token_user(&conn, &token)?
        };
        let Some(user) = user else {
            return Ok(error(StatusCode::UNAUTHORIZED, "authError"));
        };
        let player = player_of(&playback, user, &container);
        match (method.as_str(), resource.as_str()) {
            ("GET", "version") => {
                let v = queue(&conn, &player)?
                    .filter(|q| q.container == container)
                    .map_or(0, |q| q.version);
                Ok(json_reply(
                    StatusCode::OK,
                    json!({"contextVersion": CONTEXT_VERSION, "queueVersion": format!("QV:{v}")}),
                ))
            }
            ("GET", "context") => {
                let cx = Ctx::new(&conn, &app, &speakers, &images, user);
                let label = match program {
                    Program::List(n) => sent_list(&conn, n)?.map(|l| l.title),
                    _ => match program.dj(1, Vec::new()) {
                        Some(req) => cx.dj_label(&req)?,
                        None => None,
                    },
                };
                let Some(label) = label else {
                    return Ok(error(StatusCode::NOT_FOUND, "notFound"));
                };
                let v = queue(&conn, &player)?
                    .filter(|q| q.container == container)
                    .map_or(0, |q| q.version);
                Ok(json_reply(
                    StatusCode::OK,
                    context(&container, &label, v, matches!(program, Program::List(_))),
                ))
            }
            ("GET", "itemWindow") => {
                let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                let out = {
                    let cx = Ctx::new(&tx, &app, &speakers, &images, user);
                    window(&cx, &player, user, &container, program, &query)?
                };
                tx.commit()?;
                Ok(out)
            }
            ("POST", "timePlayed") => {
                // Items are ours: map each back to its track and the program it came from.
                let mut v: Value = serde_json::from_str(&body).unwrap_or(json!({"items": []}));
                let q = queue(&conn, &player)?;
                if let Some(arr) = v["items"].as_array_mut() {
                    for it in arr.iter_mut() {
                        let Some(n) = it["id"].as_str().and_then(item_number) else {
                            continue;
                        };
                        let track: Option<String> = conn
                            .query_row(
                                "SELECT track_id FROM sonos_queue_item WHERE id = ?",
                                [n],
                                |r| r.get(0),
                            )
                            .optional()?;
                        // The speaker is on this item now (an update is for the one playing).
                        if it["type"] == "update"
                            && let Some(q) = &q
                        {
                            conn.execute(
                                "UPDATE sonos_queue SET current = ?, updated_at = datetime('now')
                                 WHERE id = ? AND EXISTS (SELECT 1 FROM sonos_queue_item WHERE id = ?1 AND queue_id = ?2)",
                                params![n, q.id],
                            )?;
                        }
                        if let (Some(obj), Some(track)) = (it.as_object_mut(), track) {
                            obj.remove("id");
                            obj.insert("objectId".into(), json!(format!("tr:{track}")));
                            obj.insert("containerId".into(), json!(program.id()));
                        }
                    }
                }
                let summary =
                    super::sonos_reports::ingest(&mut conn, user, &v.to_string(), now_ms())?;
                eprintln!("smapi radio report {summary}");
                Ok(json_reply(StatusCode::OK, json!({"reports": reports()})))
            }
            ("POST", r) if r.starts_with("item/") && r.ends_with("/rating") => {
                // Not wired to 441khz ratings yet; answer with the current window.
                let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                let out = {
                    let cx = Ctx::new(&tx, &app, &speakers, &images, user);
                    window(&cx, &player, user, &container, program, &HashMap::new())?
                };
                tx.commit()?;
                Ok(out)
            }
            _ => Ok(error(StatusCode::NOT_FOUND, "notFound")),
        }
    })
    .await??;
    Ok(res)
}

fn context(container: &str, label: &str, version: i64, fixed: bool) -> Value {
    json!({
        "contextVersion": CONTEXT_VERSION,
        "queueVersion": format!("QV:{version}"),
        "container": {
            "type": "trackList.program",
            "name": label,
            "id": {"objectId": container},
            "service": {"name": "441khz"},
        },
        "reports": reports(),
        "playbackPolicies": {
            "canSkip": true,
            // The DJ only goes forward; an album or playlist goes back too.
            "canSkipBack": fixed,
            "canSkipToItem": true,
            "canSeek": true,
            "canRepeat": false,
            "canRepeatOne": false,
            "canShuffle": false,
            "canCrossfade": true,
            "canResume": true,
            "limitedSkips": false,
            "showNNextTracks": 10,
            "showNPreviousTracks": 5,
        },
    })
}

/// `GET …/itemWindow?reason=&itemId=&previousWindowSize=&upcomingWindowSize=`.
fn window(
    cx: &Ctx,
    player: &str,
    user: i64,
    container: &str,
    program: Program,
    query: &HashMap<String, String>,
) -> anyhow::Result<Response> {
    let conn = cx.conn();
    let reason = query.get("reason").map_or("refresh", String::as_str);
    let item_id = query.get("itemId").cloned().unwrap_or_default();
    let size = |k: &str, d: usize| query.get(k).and_then(|v| v.parse().ok()).unwrap_or(d);
    let prev = size("previousWindowSize", 5).min(KEEP_PLAYED as usize);
    let ahead = size("upcomingWindowSize", 10).clamp(1, AHEAD_MAX);

    // A load with no item is a fresh start from the Sonos app; so is a different program.
    let fresh = reason.split('+').any(|r| r == "load") && item_id.is_empty();
    let mut q = match queue(conn, player)? {
        Some(q) if !fresh && q.container == container => q,
        _ => start(conn, player, user, container)?,
    };
    let mut list = items(conn, q.id)?;
    let asked = item_number(&item_id).and_then(|n| list.iter().position(|(i, _)| *i == n));
    // Unknown item (or none): where the speaker last was, else the start.
    let at = asked
        .or_else(|| {
            q.current
                .and_then(|c| list.iter().position(|(i, _)| *i == c))
        })
        .unwrap_or(0);

    let fixed = matches!(program, Program::List(_));
    if let Program::List(n) = program
        && list.is_empty()
    {
        if let Some(l) = sent_list(conn, n)? {
            append(conn, q.id, &l.tracks)?;
        }
        list = items(conn, q.id)?;
    }
    // Top up so `ahead` songs follow the one playing.
    let have = list.len().saturating_sub(at + 1);
    if !fixed && (list.is_empty() || have < ahead) {
        let upcoming: Vec<String> = list[at.min(list.len())..]
            .iter()
            .map(|(_, t)| t.clone())
            .collect();
        let n = (ahead + 1 - have.min(ahead)).max(10);
        if let Some(req) = program.dj(n, upcoming)
            && let Some(tracks) = cx.dj_track_ids(&req)?
        {
            append(conn, q.id, &tracks)?;
        }
        list = items(conn, q.id)?;
    }
    // Forget what's long played.
    let mut at = at;
    let cut = at as i64 - KEEP_PLAYED;
    if cut > 0 {
        let gone: Vec<i64> = list[..cut as usize].iter().map(|(i, _)| *i).collect();
        for g in &gone {
            conn.execute("DELETE FROM sonos_queue_item WHERE id = ?", [g])?;
        }
        q.dropped += cut;
        list.drain(..cut as usize);
        at -= cut as usize;
    }
    let current = list.get(at).map(|(i, _)| *i);
    conn.execute(
        "UPDATE sonos_queue SET current = ?, dropped = ?, updated_at = datetime('now') WHERE id = ?",
        params![current, q.dropped, q.id],
    )?;

    let from = at.saturating_sub(prev);
    let to = (at + 1 + ahead).min(list.len());
    let mut out_items = Vec::new();
    for (id, track_id) in &list[from..to] {
        let Some(t) = cx.track(track_id)? else {
            continue;
        };
        let mut track = json!({
            "mediaUrl": cx.stream(track_id),
            "contentType": t.mime,
            "name": t.title,
            "durationMillis": t.seconds * 1000,
            "trackNumber": t.number,
            "artist": {"name": t.artist},
            "album": {"name": t.album},
        });
        if let Some(art) = &t.art {
            track["imageUrl"] = json!(art);
        }
        out_items.push(json!({"id": format!("q{id}"), "track": track,
                              "policies": {"canSkip": true, "isVisible": true}}));
    }
    let mut out = json!({
        "includesBeginningOfQueue": q.dropped == 0 && from == 0,
        "includesEndOfQueue": fixed && to == list.len(),
        "contextVersion": CONTEXT_VERSION,
        "queueVersion": format!("QV:{}", q.version),
        "items": out_items,
    });
    // Unknown or no item: tell the speaker where it is.
    if asked.is_none()
        && let Some(c) = current
    {
        out["windowPlayhead"] = json!({"itemId": format!("q{c}"), "positionMillis": 0});
    }
    eprintln!(
        "smapi radio window {player} {container}: reason={reason} item={item_id:?} → {} items from #{}",
        to - from,
        q.dropped as usize + from
    );
    Ok(json_reply(StatusCode::OK, out))
}

/// `GET /smapi/{*rest}`: the cloud queue (everything else under `/smapi/` is POST).
pub async fn get(
    State(app): State<Shared>,
    Path(rest): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    if !rest.starts_with("radio/") {
        return Ok(error(StatusCode::NOT_FOUND, "notFound"));
    }
    handle(app, Method::GET, rest, query, headers, String::new()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_split_into_container_and_resource() {
        assert_eq!(
            parse("radio/v2.3/smapicontainer:1/itemWindow"),
            Some(("smapicontainer:1".into(), "itemWindow".into()))
        );
        assert_eq!(
            parse("radio/v2.3/smapicontainer:c4/item/q7/rating"),
            Some(("smapicontainer:c4".into(), "item/q7/rating".into()))
        );
        assert_eq!(parse("radio/v2.1"), None);
        assert_eq!(
            parse("radio/v2.3/v2.3/smapicontainer:1/context"),
            Some(("smapicontainer:1".into(), "context".into()))
        );
    }

    #[test]
    fn program_ids_round_trip() {
        for p in [
            Program::Station(3),
            Program::Collection(5),
            Program::List(7),
        ] {
            assert_eq!(Program::parse(&p.id()), Some(p));
        }
        assert_eq!(Program::parse("station:2"), Some(Program::Station(2)));
        assert_eq!(Program::parse("cdj:7"), Some(Program::Collection(7)));
        assert_eq!(Program::parse("album:x"), None);
        assert_eq!(Program::parse("smapicontainer:cx"), None);
        assert_eq!(
            player_of("RINCON_F0F6C1A5CA9001400:606716232", 1, "smapicontainer:1"),
            "RINCON_F0F6C1A5CA9001400:606716232"
        );
        assert_eq!(
            player_of("", 4, "smapicontainer:1"),
            "user:4:smapicontainer:1"
        );
    }

    #[test]
    fn a_room_keeps_one_queue_that_moves_on() {
        let dir = std::env::temp_dir().join(format!("khz-queue-test-{}", std::process::id()));
        let conn = crate::db::open(&dir.join("t.db")).unwrap();
        conn.execute_batch("INSERT INTO user (name, password_hash) VALUES ('a', 'x');")
            .unwrap();
        let q = start(&conn, "RINCON_X", 1, "smapicontainer:1").unwrap();
        append(&conn, q.id, &["a".into(), "b".into(), "c".into()]).unwrap();
        let l = items(&conn, q.id).unwrap();
        assert_eq!(
            l.iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>(),
            ["a", "b", "c"]
        );
        // Starting again (or another station) in the same room: a new run, newer version.
        let q2 = start(&conn, "RINCON_X", 1, "smapicontainer:2").unwrap();
        assert_eq!((q2.id, q2.version), (q.id, q.version + 1));
        assert!(items(&conn, q2.id).unwrap().is_empty());
        // Item IDs are never reused: a late report from the old run can't hit a new song.
        append(&conn, q2.id, &["d".into()]).unwrap();
        let first_new = items(&conn, q2.id).unwrap()[0].0;
        assert!(first_new > l.last().unwrap().0);
        assert_eq!(item_number("q12"), Some(12));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
