//! `/mcp`: a Model Context Protocol endpoint, so an assistant (Claude Code, say) can look
//! through the library and leave notes in Review. Streamable HTTP with plain JSON replies:
//! one JSON-RPC message per POST, no event stream, no sessions.
//!
//! Callers send `Authorization: Bearer <token>` with a token from `khz user token <name>`;
//! only admins' tokens work. The endpoint is meant for the LAN or a tailnet: the gateway
//! doesn't pass `/mcp` (gateway.rs). Tools read, or propose: proposals wait on Review
//! (the cards) for a person to approve or reject, and nothing else changes the library.

use super::review::about;
use super::{AppError, Shared};
use crate::import::RELEASE_INC;
use crate::{manual, matching, mb};
use anyhow::{Context, Result, anyhow, bail};
use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};

/// Protocol versions we speak, newest first. The tools use nothing newer than 2025-03-26.
const VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26"];

/// Most rows one list call returns.
const MAX_LIMIT: i64 = 200;

const INSTRUCTIONS: &str = "441khz is a self-hosted CD library. Start with `summary`. \
An album's key is its MusicBrainz release ID, or its library folder when it isn't matched \
(unmatched albums are one disc each). `album` shows an album's discs, tracks, where each \
disc came from, and proposals already waiting; `source_disc` shows a ripped disc as found. \
To identify a disc, use its TOC (a MusicBrainz lookup URL is given), its tags and track \
lengths. Then propose what you found: `propose_match` (a MusicBrainz release; check that \
track order and lengths fit, since a different edition gets wrong titles; the reply \
says what the card's comparison will show, and the reason shouldn't claim more), \
`propose_keep_tags` (nothing in MusicBrainz fits), `propose_covers` (images to pick from; a URL once rejected can't be offered again), \
or `add_note` (anything else, such as what a person needs to do). Albums whose covers were \
all rejected (`albums` filter covers_rejected) need a harder look (the artist's site, \
Discogs, a store page); if nothing turns up, add a note saying so, which puts the album \
back in front of a person to supply a cover themselves. Each becomes part of the \
album's card on Review, where a person approves or rejects it; nothing changes \
until then.";

/// The admin a token belongs to.
struct Caller {
    name: String,
}

pub async fn post(
    State(app): State<Shared>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, AppError> {
    // Browsers send Origin; MCP clients don't. Turning browsers away keeps a web page from
    // using a token someone pasted into it, and DNS rebinding out.
    if headers.contains_key(header::ORIGIN) {
        return Ok((StatusCode::FORBIDDEN, "Not for browsers.").into_response());
    }
    let warm = app.clone();
    let reply = tokio::task::spawn_blocking(move || -> Result<Response> {
        let conn = app.db()?;
        let Some(who) = caller(&conn, &headers)? else {
            return Ok((
                StatusCode::UNAUTHORIZED,
                [(header::WWW_AUTHENTICATE, "Bearer")],
                "This needs an admin's API token: khz user token <name>.",
            )
                .into_response());
        };
        let msg: Value = match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(e) => return Ok(rpc_error(Value::Null, -32700, &format!("not JSON: {e}"))),
        };
        Ok(handle(&conn, &who, msg))
    })
    .await??;
    // Anything just proposed gets its images fetched ahead of the card.
    super::previews::warm(warm);
    Ok(reply)
}

/// No event stream (GET) and no sessions to end (DELETE).
pub async fn other() -> Response {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(header::ALLOW, "POST")],
        "POST JSON-RPC messages here.",
    )
        .into_response()
}

fn caller(conn: &Connection, headers: &HeaderMap) -> Result<Option<Caller>> {
    let Some(token) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
    else {
        return Ok(None);
    };
    let found: Option<(i64, String)> = conn
        .query_row(
            "SELECT t.id, u.name FROM api_token t JOIN user u ON u.id = t.user_id
             WHERE t.token_hash = ? AND u.admin = 1",
            [super::gateway::key_hash(token.trim())],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((id, name)) = found else {
        return Ok(None);
    };
    // For `khz user tokens`; at most one write per token per 5 minutes.
    conn.execute(
        "UPDATE api_token SET last_used = datetime('now')
         WHERE id = ? AND (last_used IS NULL OR last_used < datetime('now', '-5 minutes'))",
        [id],
    )?;
    Ok(Some(Caller { name }))
}

fn handle(conn: &Connection, who: &Caller, msg: Value) -> Response {
    if msg.is_array() {
        return rpc_error(Value::Null, -32600, "one message per request, please");
    }
    let method = msg["method"].as_str().unwrap_or("");
    // Notifications (initialized, cancelled) and responses carry nothing to answer.
    let Some(id) = msg.get("id").cloned().filter(|_| !method.is_empty()) else {
        return StatusCode::ACCEPTED.into_response();
    };
    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
    let result = match method {
        "initialize" => initialize(&params),
        "ping" => json!({}),
        "tools/list" => json!({ "tools": tools() }),
        "tools/call" => call(conn, who, &params),
        _ => return rpc_error(id, -32601, &format!("no method {method}")),
    };
    Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })).into_response()
}

fn rpc_error(id: Value, code: i64, message: &str) -> Response {
    Json(json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } }))
        .into_response()
}

fn initialize(params: &Value) -> Value {
    let asked = params["protocolVersion"].as_str().unwrap_or("");
    let version = VERSIONS
        .iter()
        .find(|v| **v == asked)
        .unwrap_or(&VERSIONS[0]);
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": { "listChanged": false } },
        "serverInfo": { "name": "441khz", "version": env!("CARGO_PKG_VERSION") },
        "instructions": INSTRUCTIONS,
    })
}

fn tools() -> Value {
    let read = json!({ "readOnlyHint": true, "openWorldHint": false });
    let page = json!({
        "limit": { "type": "integer", "description": "Rows to return (default 50, at most 200)." },
        "offset": { "type": "integer", "description": "Rows to skip, for the next page." },
    });
    let with_page = |props: Value| {
        let mut m = props.as_object().cloned().unwrap_or_default();
        m.extend(page.as_object().cloned().unwrap_or_default());
        Value::Object(m)
    };
    json!([
        {
            "name": "summary",
            "description": "Library counts (discs, albums, unmatched albums, albums without a cover, ripped discs never imported) and open Review flags by code, with what each code means.",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": read,
        },
        {
            "name": "albums",
            "description": "List albums: key, title, artist, date, disc count, whether matched to MusicBrainz, whether it has a cover, and open flag codes. Sorted by artist, then title.",
            "inputSchema": { "type": "object", "properties": with_page(json!({
                "filter": { "type": "string", "enum": ["all", "unmatched", "coverless", "covers_rejected", "flagged"], "description": "Which albums (default all). covers_rejected: still without a cover after a person rejected every cover offered, with nothing else waiting; look harder, or add_note to say nothing was found. flagged: with an open Review flag." },
                "code": { "type": "string", "description": "Only albums with an open flag of this code (see summary)." },
                "query": { "type": "string", "description": "Text to find in the title or artist." },
            })) },
            "annotations": read,
        },
        {
            "name": "album",
            "description": "One album in full: its discs (library folder, Disc ID, cover), tracks (title, artist, length in seconds, MusicBrainz recording), the album-level tags, where each disc was ripped from with its TOC and Review flags, and cover candidates waiting for a decision.",
            "inputSchema": { "type": "object", "properties": {
                "key": { "type": "string", "description": "The album's key, from albums." },
            }, "required": ["key"] },
            "annotations": read,
        },
        {
            "name": "flags",
            "description": "Review flags on ripped discs, newest problems first within each code: flag id, code, whether it blocks import, the detail, the source disc and its tags, and the album key if the disc was imported.",
            "inputSchema": { "type": "object", "properties": with_page(json!({
                "code": { "type": "string", "description": "Only this code (see summary)." },
                "closed": { "type": "boolean", "description": "Include closed flags (default false)." },
            })) },
            "annotations": read,
        },
        {
            "name": "source_disc",
            "description": "A ripped disc as found in the source folder, imported or not: TOC, Disc ID, a MusicBrainz lookup URL for the TOC, its tracks with lengths (seconds, assuming CD audio) and tags, its flags, and the album key if imported.",
            "inputSchema": { "type": "object", "properties": {
                "id": { "type": "integer", "description": "The source disc id (from flags or album)." },
            }, "required": ["id"] },
            "annotations": read,
        },
        {
            "name": "propose_covers",
            "description": "Offer cover images for an album without one. They wait on the album's card on Review, where a person picks one (or none); nothing changes until then. Give direct image URLs (about 500 px or larger), best first, each with where it came from.",
            "inputSchema": { "type": "object", "properties": {
                "key": { "type": "string", "description": "The album's key (from albums)." },
                "covers": { "type": "array", "maxItems": 12, "items": { "type": "object", "properties": {
                    "url": { "type": "string", "description": "A direct https link to the image." },
                    "note": { "type": "string", "description": "Where it's from and why it fits, briefly." },
                }, "required": ["url", "note"] } },
            }, "required": ["key", "covers"] },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false },
        },
        {
            "name": "propose_match",
            "description": "Propose matching an album's ripped disc to a MusicBrainz release. The release is fetched and stored now, so the card can show your disc's tracks beside it. Refused when no medium of the release has the disc's track count. Matching re-tags the disc from MusicBrainz, so only propose a release whose track order and lengths fit; a different edition belongs in a note instead.",
            "inputSchema": { "type": "object", "properties": {
                "key": { "type": "string", "description": "The album's key (from albums)." },
                "release": { "type": "string", "description": "A MusicBrainz release ID or URL." },
                "medium": { "type": "integer", "description": "Which disc of the release, when it has several with the same track count." },
                "source_disc": { "type": "integer", "description": "Which ripped disc, when the album has several." },
                "reason": { "type": "string", "description": "Why it fits, briefly (titles, lengths, label, year)." },
            }, "required": ["key", "release", "reason"] },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": true, "openWorldHint": true },
        },
        {
            "name": "propose_keep_tags",
            "description": "Propose keeping an album's ripped disc as it was tagged, because nothing in MusicBrainz fits. Approving closes its identification flags.",
            "inputSchema": { "type": "object", "properties": {
                "key": { "type": "string", "description": "The album's key (from albums)." },
                "source_disc": { "type": "integer", "description": "Which ripped disc, when the album has several." },
                "reason": { "type": "string", "description": "What you checked, briefly." },
            }, "required": ["key", "reason"] },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false },
        },
        {
            "name": "add_note",
            "description": "Put a note on an album's card: anything that isn't a match, a keep-tags or a cover, such as what a person needs to do (re-rip, photograph the booklet) or a release that's the same album but a different edition. A person reads it and marks it done.",
            "inputSchema": { "type": "object", "properties": {
                "key": { "type": "string", "description": "The album's key (from albums)." },
                "note": { "type": "string", "description": "The note, in plain words (at most 2000 characters)." },
            }, "required": ["key", "note"] },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": false },
        },
    ])
}

fn call(conn: &Connection, who: &Caller, params: &Value) -> Value {
    let name = params["name"].as_str().unwrap_or("");
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let out = match name {
        "summary" => summary(conn),
        "albums" => albums(conn, &args),
        "album" => album(conn, &args),
        "flags" => flags(conn, &args),
        "source_disc" => source_disc(conn, &args),
        "propose_covers" => propose_covers(conn, &args),
        "propose_match" => propose_match(conn, who, &args),
        "propose_keep_tags" => propose_keep_tags(conn, who, &args),
        "add_note" => add_note(conn, who, &args),
        _ => Err(anyhow!("no tool {name}")),
    };
    match out {
        Ok(v) => json!({ "content": [{ "type": "text", "text": v.to_string() }] }),
        Err(e) => {
            json!({ "content": [{ "type": "text", "text": format!("{e:#}") }], "isError": true })
        }
    }
}

fn text<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn number(args: &Value, key: &str, default: i64, max: i64) -> i64 {
    args.get(key)
        .and_then(Value::as_i64)
        .unwrap_or(default)
        .clamp(0, max)
}

/// Tags without the noise: ReplayGain values, and per-track ones when `album` is set.
fn tags(json_tags: &str, album: bool) -> Value {
    let parsed: Map<String, Value> = serde_json::from_str(json_tags).unwrap_or_default();
    let per_track = ["TITLE", "TRACKNUMBER", "ARTIST", "ISRC", "LYRICS"];
    Value::Object(
        parsed
            .into_iter()
            .filter(|(k, _)| !k.starts_with("REPLAYGAIN_"))
            .filter(|(k, _)| !album || !per_track.contains(&k.as_str()))
            .collect(),
    )
}

fn seconds(samples: Option<i64>, rate: Option<i64>) -> Option<f64> {
    let (s, r) = (samples?, rate.filter(|r| *r > 0)?);
    Some((s as f64 / r as f64 * 10.0).round() / 10.0)
}

fn summary(conn: &Connection) -> Result<Value> {
    let (discs, albums, unmatched, coverless): (i64, i64, i64, i64) = conn.query_row(
        "SELECT count(*), count(DISTINCT coalesce(release_id, folder)),
                coalesce(sum(release_id IS NULL), 0),
                count(DISTINCT CASE WHEN cover IS NULL THEN coalesce(release_id, folder) END)
         FROM disc",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    let waiting: i64 = conn.query_row(
        "SELECT count(DISTINCT album) FROM proposal WHERE status = 'new'",
        [],
        |r| r.get(0),
    )?;
    let not_imported: i64 = conn.query_row(
        "SELECT count(*) FROM source_disc d
         WHERE NOT EXISTS (SELECT 1 FROM import i WHERE i.disc_id = d.id)",
        [],
        |r| r.get(0),
    )?;
    let flags: Vec<Value> = conn
        .prepare(
            "SELECT code, max(blocking), count(DISTINCT disc_id) FROM flag WHERE resolved_at IS NULL
             GROUP BY code ORDER BY max(blocking) DESC, count(DISTINCT disc_id) DESC",
        )?
        .query_map([], |r| {
            let code: String = r.get(0)?;
            Ok(json!({
                "code": code,
                "blocking": r.get::<_, bool>(1)?,
                "discs": r.get::<_, i64>(2)?,
                "about": about(&code),
            }))
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(json!({
        "discs": discs,
        "albums": albums,
        "unmatched_albums": unmatched,
        "albums_without_cover": coverless,
        "ripped_discs_not_imported": not_imported,
        "albums_with_proposals_waiting": waiting,
        "open_flags": flags,
    }))
}

/// Albums (`a`) and the open flags on their discs (`open`), for `albums`.
const ALBUM_CTE: &str = "WITH a AS (
        SELECT coalesce(release_id, folder) AS k, coalesce(max(album), '') AS title,
               coalesce(max(albumartist), '') AS artist, coalesce(max(date), '') AS date,
               count(*) AS discs, max(release_id IS NOT NULL) AS matched,
               min(cover IS NOT NULL) AS has_cover
        FROM disc GROUP BY k),
    open AS (
        SELECT coalesce(x.release_id, x.folder) AS k, f.code
        FROM flag f JOIN import i ON i.disc_id = f.disc_id JOIN disc x ON x.folder = i.folder
        WHERE f.resolved_at IS NULL)";

fn albums(conn: &Connection, args: &Value) -> Result<Value> {
    let which = match text(args, "filter").unwrap_or("all") {
        "all" => "1",
        "unmatched" => "a.matched = 0",
        "coverless" => "a.has_cover = 0",
        "covers_rejected" => {
            "a.has_cover = 0
             AND a.k IN (SELECT album FROM cover_candidate WHERE status = 'rejected')
             AND a.k NOT IN (SELECT album FROM cover_candidate WHERE status = 'new')
             AND a.k NOT IN (SELECT album FROM proposal WHERE status = 'new')"
        }
        "flagged" => "a.k IN (SELECT k FROM open)",
        other => {
            bail!("filter is all, unmatched, coverless, covers_rejected or flagged, not {other}")
        }
    };
    let code = text(args, "code");
    let query = text(args, "query").map(|q| format!("%{q}%"));
    let filter = format!(
        "{which} AND (?1 IS NULL OR a.k IN (SELECT k FROM open WHERE code = ?1))
         AND (?2 IS NULL OR a.title LIKE ?2 OR a.artist LIKE ?2)"
    );
    let total: i64 = conn.query_row(
        &format!("{ALBUM_CTE} SELECT count(*) FROM a WHERE {filter}"),
        params![code, query],
        |r| r.get(0),
    )?;
    let rows: Vec<Value> = conn
        .prepare(&format!(
            "{ALBUM_CTE}
             SELECT a.k, a.title, a.artist, a.date, a.discs, a.matched, a.has_cover,
                    (SELECT group_concat(DISTINCT o.code) FROM open o WHERE o.k = a.k)
             FROM a WHERE {filter}
             ORDER BY a.artist COLLATE NOCASE, a.title COLLATE NOCASE, a.k
             LIMIT ?3 OFFSET ?4"
        ))?
        .query_map(
            params![
                code,
                query,
                number(args, "limit", 50, MAX_LIMIT),
                number(args, "offset", 0, i64::MAX)
            ],
            |r| {
                let codes: Option<String> = r.get(7)?;
                Ok(json!({
                    "key": r.get::<_, String>(0)?,
                    "title": r.get::<_, String>(1)?,
                    "artist": r.get::<_, String>(2)?,
                    "date": r.get::<_, String>(3)?,
                    "discs": r.get::<_, i64>(4)?,
                    "matched": r.get::<_, bool>(5)?,
                    "cover": r.get::<_, bool>(6)?,
                    "flags": codes.map(|c| c.split(',').map(str::to_string).collect::<Vec<_>>()).unwrap_or_default(),
                }))
            },
        )?
        .collect::<rusqlite::Result<_>>()?;
    Ok(json!({ "total": total, "albums": rows }))
}

fn album(conn: &Connection, args: &Value) -> Result<Value> {
    let key = text(args, "key").context("key is required (from albums)")?;
    type DiscRow = (
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<i64>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let discs: Vec<DiscRow> = conn
        .prepare(
            "SELECT folder, media, discid, release_id, release_group_id, medium, album,
                    albumartist, date, cover
             FROM disc WHERE coalesce(release_id, folder) = ? ORDER BY medium, folder",
        )?
        .query_map([key], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
                r.get(8)?,
                r.get(9)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let Some(first) = discs.first() else {
        bail!("no album has the key {key} (keys come from albums)");
    };
    let mut out = Vec::new();
    for (folder, media, discid, _, _, medium, _, _, _, cover) in &discs {
        let mut album_tags = json!({});
        let tracks: Vec<Value> = conn
            .prepare(
                "SELECT position, segment, title, artist, samples, sample_rate, recording_id,
                        file, tags
                 FROM track WHERE folder = ? ORDER BY position, segment",
            )?
            .query_map([folder], |r| {
                Ok((
                    json!({
                        "n": r.get::<_, i64>(0)?,
                        "segment": r.get::<_, Option<i64>>(1)?,
                        "title": r.get::<_, Option<String>>(2)?,
                        "artist": r.get::<_, Option<String>>(3)?,
                        "seconds": seconds(r.get(4)?, r.get(5)?),
                        "recording_id": r.get::<_, Option<String>>(6)?,
                        "file": r.get::<_, String>(7)?,
                    }),
                    r.get::<_, String>(8)?,
                ))
            })?
            .enumerate()
            .map(|(i, row)| {
                let (track, raw) = row?;
                if i == 0 {
                    album_tags = tags(&raw, true);
                }
                Ok(track)
            })
            .collect::<rusqlite::Result<_>>()?;
        let source: Option<i64> = conn
            .query_row(
                "SELECT disc_id FROM import WHERE folder = ?",
                [folder],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        out.push(json!({
            "folder": folder,
            "media": media,
            "medium": medium,
            "discid": discid,
            "cover": cover,
            "album_tags": album_tags,
            "tracks": tracks,
            "source": source.map(|id| source_info(conn, id, false)).transpose()?,
        }));
    }
    let candidates: Vec<Value> = conn
        .prepare(
            "SELECT url, note FROM cover_candidate WHERE album = ? AND status = 'new' ORDER BY id",
        )?
        .query_map([key], |r| {
            Ok(json!({ "url": r.get::<_, String>(0)?, "note": r.get::<_, String>(1)? }))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let rejected: Vec<String> = conn
        .prepare(
            "SELECT url FROM cover_candidate WHERE album = ? AND status = 'rejected' ORDER BY id",
        )?
        .query_map([key], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let (_, _, _, release, group, _, title, artist, date, _) = first;
    Ok(json!({
        "key": key,
        "page": format!("/album/{key}"),
        "release_id": release,
        "release_group_id": group,
        "title": title,
        "artist": artist,
        "date": date,
        "discs": out,
        "cover_candidates": candidates,
        "covers_rejected": rejected,
        "proposals_waiting": waiting(conn, key)?,
    }))
}

/// A ripped disc: where it came from, its TOC and flags, and (with `tracks`) its tracks.
fn source_info(conn: &Connection, id: i64, tracks: bool) -> Result<Value> {
    type Row = (
        String,
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let (folder, n, label, toc, toc_source, discid, mb_album, album, artist): Row = conn
        .query_row(
            "SELECT folder, disc_in_folder, disc_label, toc, toc_source, discid, mb_album_id,
                    album, artist
             FROM source_disc WHERE id = ?",
            [id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                ))
            },
        )
        .optional()?
        .with_context(|| format!("no source disc {id}"))?;
    let lookup = toc.as_ref().map(|t| {
        format!(
            "https://musicbrainz.org/ws/2/discid/{}?toc={t}&fmt=json&inc=artist-credits",
            discid.as_deref().unwrap_or("-")
        )
    });
    let flags: Vec<Value> = conn
        .prepare(
            "SELECT id, code, blocking, detail, created_at, resolved_at, resolution FROM flag
             WHERE disc_id = ? ORDER BY resolved_at IS NOT NULL, id",
        )?
        .query_map([id], |r| {
            let code: String = r.get(1)?;
            Ok(json!({
                "id": r.get::<_, i64>(0)?,
                "about": about(&code),
                "code": code,
                "blocking": r.get::<_, bool>(2)?,
                "detail": r.get::<_, String>(3)?,
                "created_at": r.get::<_, String>(4)?,
                "closed_at": r.get::<_, Option<String>>(5)?,
                "resolution": r.get::<_, Option<String>>(6)?,
            }))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let imported: Option<(String, Option<String>)> = conn
        .query_row(
            "SELECT i.folder, coalesce(x.release_id, x.folder) FROM import i
             LEFT JOIN disc x ON x.folder = i.folder WHERE i.disc_id = ? LIMIT 1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let mut out = json!({
        "id": id,
        "source_folder": folder,
        "disc_in_folder": n,
        "disc_label": label,
        "toc": toc,
        "toc_source": toc_source,
        "discid": discid,
        "musicbrainz_toc_lookup": lookup,
        "tagged_release_id": mb_album,
        "album": album,
        "artist": artist,
        "library_folder": imported.as_ref().map(|i| &i.0),
        "album_key": imported.and_then(|i| i.1),
        "flags": flags,
    });
    if tracks {
        let rows: Vec<Value> = conn
            .prepare(
                "SELECT position, path, format, samples, tags FROM source_track
                 WHERE disc_id = ? ORDER BY position",
            )?
            .query_map([id], |r| {
                let raw: String = r.get(4)?;
                Ok(json!({
                    "n": r.get::<_, i64>(0)?,
                    "path": r.get::<_, String>(1)?,
                    "format": r.get::<_, String>(2)?,
                    "seconds": seconds(r.get(3)?, Some(44_100)),
                    "tags": tags(&raw, false),
                }))
            })?
            .collect::<rusqlite::Result<_>>()?;
        out["tracks"] = Value::Array(rows);
    }
    Ok(out)
}

fn flags(conn: &Connection, args: &Value) -> Result<Value> {
    let code = text(args, "code");
    let closed = args.get("closed").and_then(Value::as_bool).unwrap_or(false);
    let filter = "(?1 IS NULL OR f.code = ?1) AND (?2 OR f.resolved_at IS NULL)";
    let total: i64 = conn.query_row(
        &format!("SELECT count(*) FROM flag f WHERE {filter}"),
        params![code, closed],
        |r| r.get(0),
    )?;
    let rows: Vec<Value> = conn
        .prepare(&format!(
            "SELECT f.id, f.code, f.blocking, f.detail, f.resolved_at, d.id, d.folder,
                    d.album, d.artist,
                    (SELECT coalesce(x.release_id, x.folder) FROM import i
                      JOIN disc x ON x.folder = i.folder WHERE i.disc_id = d.id LIMIT 1)
             FROM flag f JOIN source_disc d ON d.id = f.disc_id
             WHERE {filter}
             ORDER BY f.resolved_at IS NOT NULL, f.blocking DESC, f.code, d.folder, d.disc_in_folder
             LIMIT ?3 OFFSET ?4"
        ))?
        .query_map(
            params![
                code,
                closed,
                number(args, "limit", 50, MAX_LIMIT),
                number(args, "offset", 0, i64::MAX)
            ],
            |r| {
                Ok(json!({
                    "flag_id": r.get::<_, i64>(0)?,
                    "code": r.get::<_, String>(1)?,
                    "blocking": r.get::<_, bool>(2)?,
                    "detail": r.get::<_, String>(3)?,
                    "closed_at": r.get::<_, Option<String>>(4)?,
                    "source_disc": r.get::<_, i64>(5)?,
                    "source_folder": r.get::<_, String>(6)?,
                    "album": r.get::<_, Option<String>>(7)?,
                    "artist": r.get::<_, Option<String>>(8)?,
                    "album_key": r.get::<_, Option<String>>(9)?,
                }))
            },
        )?
        .collect::<rusqlite::Result<_>>()?;
    Ok(json!({ "total": total, "flags": rows }))
}

fn source_disc(conn: &Connection, args: &Value) -> Result<Value> {
    let id = args
        .get("id")
        .and_then(Value::as_i64)
        .context("id is required (a source disc id, from flags or album)")?;
    source_info(conn, id, true)
}

fn propose_covers(conn: &Connection, args: &Value) -> Result<Value> {
    let key = text(args, "key").context("key is required (from albums)")?;
    let (discs, coverless): (i64, i64) = conn.query_row(
        "SELECT count(*), coalesce(sum(cover IS NULL), 0) FROM disc
         WHERE coalesce(release_id, folder) = ?",
        [key],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if discs == 0 {
        bail!("no album has the key {key} (keys come from albums)");
    }
    if coverless == 0 {
        bail!("{key} already has a cover; covers are offered only for albums without one");
    }
    let covers = args
        .get("covers")
        .and_then(Value::as_array)
        .filter(|c| !c.is_empty())
        .context("covers is a list of {url, note}")?;
    if covers.len() > 12 {
        bail!("at most 12 covers at once");
    }
    let mut added = 0;
    for c in covers {
        let url = text(c, "url").context("each cover needs a url")?;
        if !url.starts_with("https://") && !url.starts_with("http://") {
            bail!("{url} isn't a web address");
        }
        let note: String = text(c, "note").unwrap_or("").chars().take(300).collect();
        added += conn.execute(
            "INSERT OR IGNORE INTO cover_candidate (album, url, thumb, source, note)
             VALUES (?, ?, ?, 'mcp', ?)",
            params![key, url, url, note],
        )?;
    }
    if added > 0 {
        fresh(conn, key)?;
    }
    Ok(json!({ "added": added, "already_offered": covers.len() - added, "card": "/review" }))
}

/// Something new on a card put off with Later: it's asked in its turn again.
fn fresh(conn: &Connection, key: &str) -> Result<()> {
    conn.execute("DELETE FROM review_later WHERE album = ?", [key])?;
    Ok(())
}

/// Proposals waiting on an album's card, so the same thing isn't proposed twice.
fn waiting(conn: &Connection, key: &str) -> Result<Vec<Value>> {
    Ok(conn
        .prepare(
            "SELECT id, kind, release_id, reason FROM proposal
             WHERE album = ? AND status = 'new' ORDER BY id",
        )?
        .query_map([key], |r| {
            Ok(json!({
                "id": r.get::<_, i64>(0)?,
                "kind": r.get::<_, String>(1)?,
                "release_id": r.get::<_, Option<String>>(2)?,
                "reason": r.get::<_, String>(3)?,
            }))
        })?
        .collect::<rusqlite::Result<_>>()?)
}

fn author(who: &Caller) -> String {
    format!("Proposed through MCP with {}'s token", who.name)
}

/// A required free-text field of at most 2000 characters.
fn words<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    let s = text(args, key).with_context(|| format!("{key} is required"))?;
    if s.chars().count() > 2000 {
        bail!("{key} is at most 2000 characters");
    }
    Ok(s)
}

/// The ripped disc a proposal is about: the one named, or the album's only one.
fn proposal_disc(conn: &Connection, args: &Value, key: &str) -> Result<i64> {
    let discs: Vec<i64> = conn
        .prepare(
            "SELECT DISTINCT i.disc_id FROM import i JOIN disc x ON x.folder = i.folder
             WHERE coalesce(x.release_id, x.folder) = ? AND i.disc_id IS NOT NULL
             ORDER BY i.disc_id",
        )?
        .query_map([key], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    match (
        args.get("source_disc").and_then(Value::as_i64),
        discs.as_slice(),
    ) {
        (Some(d), _) if discs.contains(&d) => Ok(d),
        (Some(d), _) => bail!("source disc {d} isn't one of {key}'s discs ({discs:?})"),
        (None, [d]) => Ok(*d),
        (None, []) => bail!("{key} has no ripped disc on record (or no album has that key)"),
        (None, _) => bail!("{key} has several discs ({discs:?}); say which with source_disc"),
    }
}

fn propose_match(conn: &Connection, who: &Caller, args: &Value) -> Result<Value> {
    let key = text(args, "key").context("key is required (from albums)")?;
    let reason = words(args, "reason")?;
    let disc = proposal_disc(conn, args, key)?;
    let given =
        text(args, "release").context("release is required: a MusicBrainz release ID or URL")?;
    let release = manual::parse_release(given)
        .with_context(|| format!("{given} isn't a MusicBrainz release ID or URL"))?;
    let dup: Option<i64> = conn
        .query_row(
            "SELECT id FROM proposal WHERE disc_id = ? AND kind = 'match' AND release_id = ?
             AND status = 'new'",
            params![disc, release],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(id) = dup {
        bail!("that match is already waiting (proposal {id})");
    }
    let rel = mb::Mb::new()
        .get(conn, &format!("release/{release}?inc={RELEASE_INC}"))?
        .with_context(|| format!("MusicBrainz has no release {release}"))?;
    let media = matching::mediums(&rel);
    let n = conn.query_row(
        "SELECT count(*) FROM source_track WHERE disc_id = ?",
        [disc],
        |r| r.get::<_, i64>(0),
    )? as usize;
    let describe = || {
        media
            .iter()
            .map(|m| format!("medium {} has {} tracks", m.position, m.tracks.len()))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let m = match args.get("medium").and_then(Value::as_u64) {
        Some(w) => media
            .iter()
            .find(|m| u64::from(m.position) == w)
            .with_context(|| format!("the release has no medium {w}: {}", describe()))?,
        None => {
            let fits: Vec<&matching::Medium> =
                media.iter().filter(|m| m.tracks.len() == n).collect();
            match fits.as_slice() {
                [m] => *m,
                [] => bail!("the disc has {n} tracks and no medium fits: {}", describe()),
                _ => bail!(
                    "several mediums have {n} tracks ({}); say which with medium",
                    describe()
                ),
            }
        }
    };
    if m.tracks.len() != n {
        bail!(
            "the disc has {n} tracks; medium {} has {}",
            m.position,
            m.tracks.len()
        );
    }
    let labels: Vec<&str> = rel["label-info"]
        .as_array()
        .map(|l| {
            l.iter()
                .filter_map(|x| x["label"]["name"].as_str())
                .collect()
        })
        .unwrap_or_default();
    let data = json!({
        "title": rel["title"],
        "artist": matching::artist_credit(&rel),
        "date": rel["date"],
        "country": rel["country"],
        "barcode": rel["barcode"],
        "labels": labels.join(", "),
        "format": m.format,
        "medium": m.position,
        "media_count": media.len(),
        "cover": (rel["cover-art-archive"]["front"].as_bool() == Some(true))
            .then(|| format!("https://coverartarchive.org/release/{release}/front-250")),
        "tracks": m.tracks.iter().map(|t| json!({
            "title": t.title,
            "seconds": t.length_ms.map(|ms| ms as f64 / 1000.0),
        })).collect::<Vec<_>>(),
    });
    conn.execute(
        "INSERT INTO proposal (album, disc_id, kind, release_id, medium, data, reason, author)
         VALUES (?, ?, 'match', ?, ?, ?, ?, ?)",
        params![
            key,
            disc,
            release,
            m.position,
            data.to_string(),
            reason,
            author(who)
        ],
    )?;
    let id = conn.last_insert_rowid();
    fresh(conn, key)?;
    // What the card will say, so a reason doesn't promise what the comparison can't show.
    let (_, verdict) = super::covers::compare(&super::covers::disc_tracks(conn, disc)?, &data);
    Ok(json!({ "proposal": id, "card": "/review", "card_says": verdict }))
}

fn propose_keep_tags(conn: &Connection, who: &Caller, args: &Value) -> Result<Value> {
    let key = text(args, "key").context("key is required (from albums)")?;
    let reason = words(args, "reason")?;
    let disc = proposal_disc(conn, args, key)?;
    let dup: Option<i64> = conn
        .query_row(
            "SELECT id FROM proposal WHERE disc_id = ? AND kind = 'keep_tags' AND status = 'new'",
            [disc],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(id) = dup {
        bail!("that is already waiting (proposal {id})");
    }
    conn.execute(
        "INSERT INTO proposal (album, disc_id, kind, reason, author)
         VALUES (?, ?, 'keep_tags', ?, ?)",
        params![key, disc, reason, author(who)],
    )?;
    let id = conn.last_insert_rowid();
    fresh(conn, key)?;
    Ok(json!({ "proposal": id, "card": "/review" }))
}

fn add_note(conn: &Connection, who: &Caller, args: &Value) -> Result<Value> {
    let key = text(args, "key").context("key is required (from albums)")?;
    let note = words(args, "note")?;
    let known: bool = conn.query_row(
        "SELECT count(*) > 0 FROM disc WHERE coalesce(release_id, folder) = ?",
        [key],
        |r| r.get(0),
    )?;
    if !known {
        bail!("no album has the key {key} (keys come from albums)");
    }
    conn.execute(
        "INSERT INTO proposal (album, kind, reason, author) VALUES (?, 'note', ?, ?)",
        params![key, note, author(who)],
    )?;
    let id = conn.last_insert_rowid();
    fresh(conn, key)?;
    Ok(json!({ "proposal": id, "card": "/review" }))
}

/// A new token for `user` (an admin). Only its hash is stored, so this is the one chance
/// to see it.
pub fn new_token(conn: &Connection, user: &str, label: &str) -> Result<String> {
    let (id, admin): (i64, bool) = conn
        .query_row("SELECT id, admin FROM user WHERE name = ?", [user], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .optional()?
        .with_context(|| format!("no user {user}"))?;
    if !admin {
        bail!("{user} isn't an admin, and the MCP endpoint is for admins");
    }
    let token = format!("khz_{}", super::random_token()?);
    conn.execute(
        "INSERT INTO api_token (token_hash, user_id, label) VALUES (?, ?, ?)",
        params![super::gateway::key_hash(&token), id, label],
    )?;
    Ok(token)
}

pub struct TokenInfo {
    pub id: i64,
    pub user: String,
    pub label: String,
    pub created_at: String,
    pub last_used: Option<String>,
}

pub fn tokens(conn: &Connection) -> Result<Vec<TokenInfo>> {
    Ok(conn
        .prepare(
            "SELECT t.id, u.name, t.label, t.created_at, t.last_used
             FROM api_token t JOIN user u ON u.id = t.user_id ORDER BY t.id",
        )?
        .query_map([], |r| {
            Ok(TokenInfo {
                id: r.get(0)?,
                user: r.get(1)?,
                label: r.get(2)?,
                created_at: r.get(3)?,
                last_used: r.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

pub fn revoke_token(conn: &Connection, id: i64) -> Result<bool> {
    Ok(conn.execute("DELETE FROM api_token WHERE id = ?", [id])? > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Connection {
        let dir = std::env::temp_dir().join(format!(
            "khz-mcp-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let conn = crate::db::open(&dir.join("t.db")).unwrap();
        conn.execute_batch(
            "INSERT INTO user (id, name, password_hash, admin) VALUES (1, 'ann', 'x', 1), (2, 'bob', 'x', 0);
             INSERT INTO source_folder (path, fingerprint) VALUES ('rips/A', ''), ('rips/B', '');
             INSERT INTO source_disc (id, folder, disc_in_folder, toc, discid, album, artist)
               VALUES (10, 'rips/A', 1, '1+2+1000+150+500', 'abc-', 'Alpha', 'Ann'),
                      (11, 'rips/B', 1, NULL, NULL, 'Broken', 'Bob');
             INSERT INTO source_track (disc_id, position, path, format, samples, tags)
               VALUES (11, 1, 'rips/B/01.flac', 'flac', 441000, '{\"TITLE\":[\"One\"],\"REPLAYGAIN_TRACK_GAIN\":[\"1 dB\"]}');
             INSERT INTO disc (folder, media, album, albumartist, fingerprint)
               VALUES ('cd/diskid-a', 'cd', 'Alpha', 'Ann', '');
             INSERT INTO disc (folder, media, release_id, album, albumartist, cover, fingerprint)
               VALUES ('cd/diskid-c', 'cd', 'rel-1', 'Gamma', 'Cy', 'cover.jpg', '');
             INSERT INTO track (id, folder, position, file, samples, sample_rate, title, tags)
               VALUES ('cd/diskid-a/01', 'cd/diskid-a', 1, 'cd/diskid-a/01.flac', 882000, 44100, 'First',
                       '{\"ALBUM\":[\"Alpha\"],\"TITLE\":[\"First\"],\"REPLAYGAIN_ALBUM_GAIN\":[\"0\"]}');
             INSERT INTO import (folder, disc_id, source) VALUES ('cd/diskid-a', 10, 'rips/A');
             INSERT INTO flag (disc_id, code, blocking, detail) VALUES (10, 'not_in_musicbrainz', 0, 'none'),
                                                                     (11, 'bad_tracks', 1, 'gap');",
        )
        .unwrap();
        conn
    }

    fn ann() -> Caller {
        Caller { name: "ann".into() }
    }

    fn tool(conn: &Connection, name: &str, args: Value) -> (Value, bool) {
        let r = call(conn, &ann(), &json!({ "name": name, "arguments": args }));
        let text = r["content"][0]["text"].as_str().unwrap().to_string();
        let err = r["isError"].as_bool().unwrap_or(false);
        (
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
            err,
        )
    }

    #[test]
    fn tokens_are_for_admins_and_hashed() {
        let conn = db();
        assert!(new_token(&conn, "bob", "x").is_err());
        let t = new_token(&conn, "ann", "laptop").unwrap();
        let stored: String = conn
            .query_row("SELECT token_hash FROM api_token", [], |r| r.get(0))
            .unwrap();
        assert_ne!(stored, t);
        let mut h = HeaderMap::new();
        assert!(caller(&conn, &h).unwrap().is_none());
        h.insert(
            header::AUTHORIZATION,
            format!("Bearer {t}").parse().unwrap(),
        );
        assert_eq!(caller(&conn, &h).unwrap().unwrap().name, "ann");
        // Losing admin loses the token's use.
        conn.execute("UPDATE user SET admin = 0 WHERE name = 'ann'", [])
            .unwrap();
        assert!(caller(&conn, &h).unwrap().is_none());
        let id = tokens(&conn).unwrap()[0].id;
        assert!(revoke_token(&conn, id).unwrap());
        assert!(tokens(&conn).unwrap().is_empty());
    }

    #[test]
    fn protocol() {
        let init = initialize(&json!({ "protocolVersion": "2025-06-18" }));
        assert_eq!(init["protocolVersion"], "2025-06-18");
        assert_eq!(
            initialize(&json!({ "protocolVersion": "1999-01-01" }))["protocolVersion"],
            VERSIONS[0]
        );
        let names: Vec<String> = tools()
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            names,
            [
                "summary",
                "albums",
                "album",
                "flags",
                "source_disc",
                "propose_covers",
                "propose_match",
                "propose_keep_tags",
                "add_note"
            ]
        );
        let conn = db();
        let r = handle(
            &conn,
            &ann(),
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        );
        assert_eq!(r.status(), StatusCode::ACCEPTED);
        let r = handle(
            &conn,
            &ann(),
            json!({ "jsonrpc": "2.0", "id": 1, "method": "nope" }),
        );
        assert_eq!(r.status(), StatusCode::OK);
    }

    #[test]
    fn reading_the_library() {
        let conn = db();
        let (s, _) = tool(&conn, "summary", json!({}));
        assert_eq!(s["albums"], 2);
        assert_eq!(s["unmatched_albums"], 1);
        assert_eq!(s["albums_without_cover"], 1);
        assert_eq!(s["ripped_discs_not_imported"], 1);
        assert_eq!(s["open_flags"][0]["code"], "bad_tracks");

        let (a, _) = tool(&conn, "albums", json!({ "filter": "unmatched" }));
        assert_eq!(a["total"], 1);
        assert_eq!(a["albums"][0]["key"], "cd/diskid-a");
        assert_eq!(a["albums"][0]["flags"][0], "not_in_musicbrainz");
        let (a, _) = tool(&conn, "albums", json!({ "query": "gam" }));
        assert_eq!(a["albums"][0]["key"], "rel-1");
        let (_, err) = tool(&conn, "albums", json!({ "filter": "odd" }));
        assert!(err);

        let (al, _) = tool(&conn, "album", json!({ "key": "cd/diskid-a" }));
        let d = &al["discs"][0];
        assert_eq!(d["tracks"][0]["seconds"], 20.0);
        assert_eq!(d["album_tags"], json!({ "ALBUM": ["Alpha"] }));
        assert_eq!(d["source"]["id"], 10);
        assert!(
            d["source"]["musicbrainz_toc_lookup"]
                .as_str()
                .unwrap()
                .contains("discid/abc-?toc=1+2+1000+150+500")
        );

        let (f, _) = tool(&conn, "flags", json!({ "code": "bad_tracks" }));
        assert_eq!(f["total"], 1);
        assert_eq!(f["flags"][0]["album_key"], Value::Null);
        let (sd, _) = tool(&conn, "source_disc", json!({ "id": 11 }));
        assert_eq!(sd["tracks"][0]["seconds"], 10.0);
        assert_eq!(sd["tracks"][0]["tags"], json!({ "TITLE": ["One"] }));
    }

    #[test]
    fn covers() {
        let conn = db();
        let c = json!([{ "url": "https://x/1.jpg", "note": "label site" }, { "url": "https://x/2.jpg", "note": "bandcamp" }]);
        let (r, err) = tool(
            &conn,
            "propose_covers",
            json!({ "key": "cd/diskid-a", "covers": c }),
        );
        assert!(!err, "{r}");
        assert_eq!(r["added"], 2);
        let (r, _) = tool(
            &conn,
            "propose_covers",
            json!({ "key": "cd/diskid-a", "covers": c }),
        );
        assert_eq!(r["already_offered"], 2);
        let (_, err) = tool(
            &conn,
            "propose_covers",
            json!({ "key": "rel-1", "covers": c }),
        );
        assert!(err, "rel-1 has a cover");
        let (_, err) = tool(
            &conn,
            "propose_covers",
            json!({ "key": "cd/diskid-a", "covers": [{ "url": "file:///etc/passwd", "note": "" }] }),
        );
        assert!(err);
    }

    #[test]
    fn proposals() {
        let conn = db();
        let (r, err) = tool(
            &conn,
            "add_note",
            json!({ "key": "cd/diskid-a", "note": "Photograph the booklet" }),
        );
        assert!(!err, "{r}");
        let (_, err) = tool(&conn, "add_note", json!({ "key": "nope", "note": "x" }));
        assert!(err);
        let (r, err) = tool(
            &conn,
            "propose_keep_tags",
            json!({ "key": "cd/diskid-a", "reason": "Not in MusicBrainz" }),
        );
        assert!(!err, "{r}");
        let (r, err) = tool(
            &conn,
            "propose_keep_tags",
            json!({ "key": "cd/diskid-a", "reason": "again" }),
        );
        assert!(err && r.as_str().unwrap().contains("already waiting"));
        let (_, err) = tool(
            &conn,
            "propose_keep_tags",
            json!({ "key": "cd/diskid-a", "source_disc": 11, "reason": "x" }),
        );
        assert!(err, "disc 11 isn't this album's");
        let (_, err) = tool(
            &conn,
            "propose_keep_tags",
            json!({ "key": "rel-1", "reason": "x" }),
        );
        assert!(err, "rel-1 has no ripped disc on record");
        // Refused before asking MusicBrainz.
        let (r, err) = tool(
            &conn,
            "propose_match",
            json!({ "key": "cd/diskid-a", "release": "not an id", "reason": "x" }),
        );
        assert!(err && r.as_str().unwrap().contains("isn't a MusicBrainz release"));

        let (al, _) = tool(&conn, "album", json!({ "key": "cd/diskid-a" }));
        let kinds: Vec<&str> = al["proposals_waiting"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["kind"].as_str().unwrap())
            .collect();
        assert_eq!(kinds, ["note", "keep_tags"]);
        let (s, _) = tool(&conn, "summary", json!({}));
        assert_eq!(s["albums_with_proposals_waiting"], 1);
        let author: String = conn
            .query_row("SELECT author FROM proposal LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(author, "Proposed through MCP with ann's token");
    }
}
