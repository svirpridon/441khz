//! Review: the cards, one album at a time with something waiting for a yes or no, like a
//! collection's guide (a progress bar; Approve, Reject or Later, with keys). That's
//! covers found for albums without one (`khz covers`, the button here, or offered through
//! the MCP endpoint) and fixes proposed through MCP: match the disc to a MusicBrainz
//! release, keep the rip's own tags, or a note. What the import flagged is on the cards
//! too: questions (which release is this?) with the releases that might fit, and notes to
//! close. Every card also takes a cover by paste, drop, link or file, for albums no search
//! can find. `?kind=` keeps to one kind of card.

use super::auth::User;
use super::library::encode;
use super::review::{about, apply};
use super::{AppError, Shared};
use crate::{covers, identify, manual, mb};
use anyhow::{Context, bail};
use axum::Form;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use minijinja::value::Serde;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Mutex;

/// Track lengths further apart than this are marked on a match card.
const LENGTH_SLACK_S: f64 = 3.0;

/// The search the button started: where it is, and whether it's still going.
static SEARCH: Mutex<Option<(covers::Progress, bool)>> = Mutex::new(None);

#[derive(Deserialize)]
pub struct Flash {
    msg: Option<String>,
    err: Option<String>,
    /// Stay on this card while it has something waiting.
    album: Option<String>,
    /// Only cards of this kind: `proposed`, `covers` or a flag's code.
    kind: Option<String>,
}

#[derive(Serialize)]
struct Choice {
    id: i64,
    thumb: String,
    note: String,
}

/// One line of a match card: your disc's track beside the release's.
#[derive(Serialize, Default)]
pub(super) struct Row {
    n: usize,
    mine: String,
    mine_len: String,
    theirs: String,
    theirs_len: String,
    len_off: bool,
    title_off: bool,
}

#[derive(Serialize)]
struct Proposal {
    id: i64,
    kind: String,
    reason: String,
    author: String,
    release_id: Option<String>,
    release: Value,
    rows: Vec<Row>,
    /// Whether MusicBrainz has lengths for the release's tracks (a column otherwise empty).
    theirs_lengths: bool,
    verdict: String,
}

#[derive(Serialize)]
struct Flag {
    code: String,
    detail: String,
    about: &'static str,
}

/// What the import flagged about one ripped disc.
#[derive(Serialize)]
struct Flagged {
    disc: i64,
    folder: String,
    /// Waiting for an answer (blocking flags), and the releases that might be it.
    questions: Vec<Flag>,
    candidates: Vec<identify::Evidence>,
    /// For information (advisory flags): closed together.
    notes: Vec<Flag>,
}

#[derive(Serialize)]
struct Card {
    key: String,
    title: String,
    artist: String,
    date: String,
    matched: bool,
    /// Some disc of it has no cover (so the card offers one).
    coverless: bool,
    /// Put off with Later.
    later: bool,
    thumb: Option<String>,
    proposals: Vec<Proposal>,
    choices: Vec<Choice>,
    flagged: Vec<Flagged>,
}

fn forbidden() -> Response {
    (
        StatusCode::FORBIDDEN,
        "Only an admin can change the library.",
    )
        .into_response()
}

/// The kind of card being worked through, from the address of the page that sent the form.
pub(super) fn kind_of(headers: &HeaderMap) -> Option<String> {
    let url = headers
        .get("hx-current-url")
        .or(headers.get("referer"))?
        .to_str()
        .ok()?;
    let (path, query) = url.split_once('?')?;
    let kind = query
        .split('&')
        .find_map(|p| p.strip_prefix("kind="))
        .filter(|k| path.ends_with("/review") && valid_kind(k))?;
    Some(kind.to_string())
}

fn valid_kind(k: &str) -> bool {
    !k.is_empty() && k.chars().all(|c| c.is_ascii_lowercase() || c == '_')
}

/// Back to the cards (of the same kind), on `album`'s card if it still has something waiting.
pub(super) fn back(
    headers: &HeaderMap,
    album: Option<&str>,
    msg: Result<String, String>,
) -> Response {
    let mut q = match msg {
        Ok(m) => format!("msg={}", encode(&m)),
        Err(e) => format!("err={}", encode(&e)),
    };
    if let Some(a) = album {
        q.push_str(&format!("&album={}", encode(a)));
    }
    if let Some(k) = kind_of(headers) {
        q.push_str(&format!("&kind={k}"));
    }
    Redirect::to(&format!("/review?{q}")).into_response()
}

/// Albums (`a`): key, names, whether matched, whether a disc lacks a cover, and a
/// folder with a cover for the thumbnail.
const ALBUMS: &str = "SELECT coalesce(release_id, folder) AS k, coalesce(max(album), '') AS title,
           coalesce(max(albumartist), '') AS artist, coalesce(max(date), '') AS date,
           max(release_id IS NOT NULL) AS matched, max(cover IS NULL) AS coverless,
           min(CASE WHEN cover IS NOT NULL THEN folder END) AS with_cover
    FROM disc GROUP BY k";

/// Flags with the album they're about, by its key; a disc that isn't in the library is
/// `disc:<id>`.
const FLAGS: &str = "SELECT f.*, coalesce((SELECT coalesce(x.release_id, x.folder) FROM import i
             JOIN disc x ON x.folder = i.folder WHERE i.disc_id = f.disc_id LIMIT 1), 'disc:' || f.disc_id) AS album
    FROM flag f";

/// The start of a query over cards: `a`, albums (and flagged discs that aren't in the
/// library), and `f`, their open flags. "No cover" is over once the album has one.
fn cards_sql() -> String {
    format!(
        "WITH open AS MATERIALIZED ({FLAGS} WHERE f.resolved_at IS NULL),
         a AS MATERIALIZED ({ALBUMS}
               UNION ALL
               SELECT DISTINCT o.album, coalesce(s.album, s.folder), coalesce(s.artist, ''), '', 0, 0, NULL
               FROM open o JOIN source_disc s ON s.id = o.disc_id WHERE o.album = 'disc:' || o.disc_id),
         f AS MATERIALIZED (SELECT o.* FROM open o JOIN a ON a.k = o.album WHERE o.code != 'no_cover' OR a.coverless)"
    )
}

/// "m:ss".
fn clock(seconds: f64) -> String {
    let s = seconds.round() as i64;
    format!("{}:{:02}", s / 60, s % 60)
}

/// Titles compared loosely: case, punctuation and spacing don't count.
fn same_title(a: &str, b: &str) -> bool {
    let norm = |s: &str| -> String {
        s.chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect()
    };
    norm(a) == norm(b)
}

/// Your disc's tracks (title, seconds) beside the release's, and a one-line verdict.
pub(super) fn compare(mine: &[(String, Option<f64>)], release: &Value) -> (Vec<Row>, String) {
    let theirs: Vec<(String, Option<f64>)> = release["tracks"]
        .as_array()
        .map(|t| {
            t.iter()
                .map(|x| {
                    (
                        x["title"].as_str().unwrap_or("").to_string(),
                        x["seconds"].as_f64(),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let n = mine.len().max(theirs.len());
    let (mut off, mut worst, mut known) = (0, 0.0_f64, 0);
    let rows = (0..n)
        .map(|i| {
            let (mt, ml) = mine.get(i).cloned().unwrap_or_default();
            let (tt, tl) = theirs.get(i).cloned().unwrap_or_default();
            let len_off = match (ml, tl) {
                (Some(a), Some(b)) => {
                    known += 1;
                    worst = worst.max((a - b).abs());
                    (a - b).abs() > LENGTH_SLACK_S
                }
                _ => mine.get(i).is_none() || theirs.get(i).is_none(),
            };
            off += usize::from(len_off);
            Row {
                n: i + 1,
                title_off: !same_title(&mt, &tt),
                mine: mt,
                mine_len: ml.map(clock).unwrap_or_default(),
                theirs: tt,
                theirs_len: tl.map(clock).unwrap_or_default(),
                len_off,
            }
        })
        .collect();
    let verdict = if mine.len() != theirs.len() {
        format!(
            "Your disc has {} tracks; this release has {}.",
            mine.len(),
            theirs.len()
        )
    } else if known == 0 {
        "MusicBrainz has no track lengths for this release: compare the titles.".to_string()
    } else if off > 0 {
        format!(
            "{off} track{} differ by more than {LENGTH_SLACK_S:.0} s: probably a different edition.",
            if off == 1 { "" } else { "s" }
        )
    } else {
        format!("Every track length agrees, within {worst:.1} s.")
    };
    (rows, verdict)
}

/// The library's tracks for a ripped disc: (title, seconds).
pub(super) fn disc_tracks(
    conn: &Connection,
    disc_id: i64,
) -> rusqlite::Result<Vec<(String, Option<f64>)>> {
    conn.prepare(
        "SELECT coalesce(t.title, ''), t.samples, t.sample_rate FROM import i
         JOIN track t ON t.folder = i.folder
         WHERE i.disc_id = ? ORDER BY t.position, t.segment",
    )?
    .query_map([disc_id], |r| {
        let (s, rate): (Option<i64>, Option<i64>) = (r.get(1)?, r.get(2)?);
        Ok((
            r.get(0)?,
            s.zip(rate.filter(|r| *r > 0))
                .map(|(s, r)| s as f64 / r as f64),
        ))
    })?
    .collect()
}

fn proposals(conn: &Connection, key: &str) -> anyhow::Result<Vec<Proposal>> {
    type Raw = (
        i64,
        String,
        String,
        String,
        Option<String>,
        String,
        Option<i64>,
    );
    let raw: Vec<Raw> = conn
        .prepare(
            "SELECT id, kind, reason, author, release_id, data, disc_id FROM proposal
             WHERE album = ? AND status = 'new' ORDER BY id",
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
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    raw.into_iter()
        .map(|(id, kind, reason, author, release_id, data, disc)| {
            let release: Value = serde_json::from_str(&data).unwrap_or(Value::Null);
            let (rows, verdict) = match (kind.as_str(), disc) {
                ("match", Some(d)) => compare(&disc_tracks(conn, d)?, &release),
                _ => (Vec::new(), String::new()),
            };
            Ok(Proposal {
                theirs_lengths: rows.iter().any(|r| !r.theirs_len.is_empty()),
                id,
                kind,
                reason,
                author,
                release_id,
                release,
                rows,
                verdict,
            })
        })
        .collect()
}

const PROPOSED: &str = "a.k IN (SELECT album FROM proposal WHERE status = 'new')";
/// Covers to pick, while it has none.
const PICKABLE: &str =
    "(a.coverless AND a.k IN (SELECT album FROM cover_candidate WHERE status = 'new'))";

/// SQL for the albums with something waiting of this kind (any, for none), with the kind
/// bound as ?1.
fn waiting_sql(kind: Option<&str>) -> String {
    match kind {
        None => {
            format!("(?1 IS NULL AND ({PROPOSED} OR {PICKABLE} OR a.k IN (SELECT album FROM f)))")
        }
        Some("proposed") => format!("(?1 IS NOT NULL AND {PROPOSED})"),
        Some("covers") => format!("(?1 IS NOT NULL AND {PICKABLE})"),
        Some(_) => "a.k IN (SELECT album FROM f WHERE code = ?1)".into(),
    }
}

/// A kind of card with some waiting, for the filters.
#[derive(Serialize, Debug, PartialEq)]
pub(super) struct Kind {
    kind: String,
    label: String,
    about: &'static str,
    cards: i64,
    /// It waits for an answer, rather than being for information.
    question: bool,
}

pub(super) fn kinds(conn: &Connection) -> rusqlite::Result<Vec<Kind>> {
    let sql = format!(
        "{} SELECT 'proposed', count(*), 1, 0 AS o FROM a WHERE {PROPOSED}
         UNION ALL SELECT 'covers', count(*), 1, 1 FROM a WHERE {PICKABLE}
         UNION ALL SELECT code, count(DISTINCT album), max(blocking), 3 - max(blocking) FROM f GROUP BY code
         ORDER BY 4, 2 DESC",
        cards_sql()
    );
    conn.prepare(&sql)?
        .query_map([], |r| {
            let kind: String = r.get(0)?;
            Ok(Kind {
                label: match kind.as_str() {
                    "proposed" => "suggested fixes".into(),
                    "covers" => "covers to pick".into(),
                    k => k.replace('_', " ").replace("musicbrainz", "MusicBrainz"),
                },
                about: about(&kind),
                kind,
                cards: r.get(1)?,
                question: r.get(2)?,
            })
        })?
        .filter(|k| k.as_ref().map_or(true, |k| k.cards > 0))
        .collect()
}

/// Every card there has been: decided (something on it approved or used, or not),
/// put off, or still to do.
#[derive(Serialize, Default, Debug, PartialEq)]
pub(super) struct Counts {
    total: i64,
    approved: i64,
    rejected: i64,
    later: i64,
    left: i64,
}

/// Cards with something newly offered (a proposal, covers to pick), for the gear's dot.
/// Flags don't count: there are hundreds, and they've been there since the import.
pub fn offered(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row(
        &format!("SELECT count(*) FROM ({ALBUMS}) a WHERE {PROPOSED} OR {PICKABLE}"),
        [],
        |r| r.get(0),
    )
}

pub(super) fn counts(conn: &Connection) -> rusqlite::Result<Counts> {
    // An item still waiting on an album that's gone (its key changed) is moot; a cover
    // offered for an album that has one now is settled.
    conn.query_row(
        &format!(
            "{},
             items AS (
               SELECT p.album, CASE WHEN p.status = 'new' AND a.k IS NOT NULL THEN 'new'
                                    WHEN p.status = 'accepted' THEN 'yes' ELSE 'no' END AS s
               FROM proposal p LEFT JOIN a ON a.k = p.album
               UNION ALL
               SELECT c.album, CASE WHEN c.status = 'new' THEN CASE a.coverless
                                      WHEN 1 THEN 'new' WHEN 0 THEN 'yes' ELSE 'no' END
                                    WHEN c.status = 'used' THEN 'yes' ELSE 'no' END
               FROM cover_candidate c LEFT JOIN a ON a.k = c.album
               UNION ALL
               SELECT album, 'new' FROM f
               UNION ALL
               SELECT album, CASE resolution WHEN 'ignored' THEN 'no' ELSE 'yes' END
               FROM ({FLAGS} WHERE f.resolved_at IS NOT NULL AND f.resolution IS NOT NULL)),
             cards AS (SELECT album, max(s = 'new') AS w, max(s = 'yes') AS y
                       FROM items GROUP BY album)
             SELECT count(*), coalesce(sum(NOT w AND y), 0), coalesce(sum(NOT w AND NOT y), 0),
                    coalesce(sum(w AND album IN (SELECT album FROM review_later)), 0),
                    coalesce(sum(w), 0)
             FROM cards",
            cards_sql()
        ),
        [],
        |r| {
            let later: i64 = r.get(3)?;
            Ok(Counts {
                total: r.get(0)?,
                approved: r.get(1)?,
                rejected: r.get(2)?,
                later,
                left: r.get::<_, i64>(4)? - later,
            })
        },
    )
}

type Head = (
    String,
    String,
    String,
    String,
    bool,
    bool,
    Option<String>,
    bool,
);

/// The card to show: `album`'s if it has something waiting, else the first in line.
/// New proposals first, then covers to pick, questions and notes, then cards put off
/// (longest ago first).
fn head(
    conn: &Connection,
    kind: Option<&str>,
    album: Option<&str>,
) -> rusqlite::Result<Option<Head>> {
    let sql = |only: &str| {
        format!(
            "{} SELECT a.k, a.title, a.artist, a.date, a.matched, a.coverless, a.with_cover,
                    l.album IS NOT NULL
             FROM a LEFT JOIN review_later l ON l.album = a.k
             WHERE {} {only}
             ORDER BY l.album IS NOT NULL, l.at, {PROPOSED} DESC, {PICKABLE} DESC,
                      a.k IN (SELECT album FROM f WHERE blocking) DESC,
                      a.artist COLLATE NOCASE, a.title COLLATE NOCASE, a.k
             LIMIT 1",
            cards_sql(),
            waiting_sql(kind)
        )
    };
    let row = |r: &rusqlite::Row| -> rusqlite::Result<Head> {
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
    };
    if let Some(a) = album
        && let Some(h) = conn
            .query_row(&sql("AND a.k = ?2"), params![kind, a], row)
            .optional()?
    {
        return Ok(Some(h));
    }
    conn.query_row(&sql(""), params![kind], row).optional()
}

/// What the import flagged about an album's discs (or the one disc `disc:<id>`).
fn flagged(conn: &Connection, key: &str) -> anyhow::Result<Vec<Flagged>> {
    let rows: Vec<(i64, String, String, bool, String)> = conn
        .prepare(&format!(
            "{} SELECT f.disc_id, s.folder, f.code, f.blocking, f.detail FROM f
             JOIN source_disc s ON s.id = f.disc_id WHERE f.album = ?
             ORDER BY s.folder, s.disc_in_folder, f.id",
            cards_sql()
        ))?
        .query_map([key], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut out: Vec<Flagged> = Vec::new();
    for (disc, folder, code, blocking, detail) in rows {
        if out.last().is_none_or(|d| d.disc != disc) {
            out.push(Flagged {
                disc,
                folder,
                questions: Vec::new(),
                candidates: Vec::new(),
                notes: Vec::new(),
            });
        }
        let d = out.last_mut().expect("just pushed");
        let flag = Flag {
            about: about(&code),
            code: code.replace('_', " ").replace("musicbrainz", "MusicBrainz"),
            detail,
        };
        if blocking {
            d.questions.push(flag);
        } else {
            d.notes.push(flag);
        }
    }
    for d in out.iter_mut().filter(|d| !d.questions.is_empty()) {
        d.candidates = identify::evidence(conn, d.disc)?.1;
        d.candidates.truncate(3);
    }
    Ok(out)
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
    super::previews::warm(app.clone());
    let local = super::previews::local(&conn)?;
    let kind = flash.kind.filter(|k| valid_kind(k));
    let card = match head(&conn, kind.as_deref(), flash.album.as_deref())? {
        None => None,
        Some((key, title, artist, date, matched, coverless, with_cover, later)) => {
            let choices = if coverless {
                conn.prepare(
                    "SELECT id, thumb, note, url FROM cover_candidate
                     WHERE album = ? AND status = 'new' ORDER BY id",
                )?
                .query_map([&key], |r| {
                    let url: String = r.get(3)?;
                    Ok(Choice {
                        id: r.get(0)?,
                        // The copy kept here once fetched; the archive's (slow) until then.
                        thumb: local.get(&url).cloned().unwrap_or(r.get(1)?),
                        note: r.get(2)?,
                    })
                })?
                .collect::<rusqlite::Result<_>>()?
            } else {
                Vec::new()
            };
            let mut proposals = proposals(&conn, &key)?;
            for p in &mut proposals {
                if let Some(l) = p.release["cover"].as_str().and_then(|c| local.get(c)) {
                    p.release["cover"] = Value::String(l.clone());
                }
            }
            Some(Card {
                flagged: flagged(&conn, &key)?,
                proposals,
                thumb: with_cover.map(|f| format!("/thumb/{f}")),
                key,
                title,
                artist,
                date,
                matched,
                coverless,
                later,
                choices,
            })
        }
    };
    let counts = counts(&conn)?;
    let ctx = minijinja::context! {
        user => Serde(&user), card => card.as_ref().map(Serde), counts => Serde(&counts),
        section => "review", msg => flash.msg, err => flash.err, kind, kinds => Serde(&kinds(&conn)?),
    };
    Ok(app.render("review_cards.html", ctx)?.into_response())
}

/// The cover search, for its task on Maintenance.
#[derive(Serialize)]
pub(super) struct SearchState {
    /// Albums without a cover, and how many of those were never searched for.
    coverless: i64,
    unsearched: i64,
    running: bool,
    progress: Option<covers::Progress>,
}

pub(super) fn search_state(conn: &Connection) -> rusqlite::Result<SearchState> {
    let (coverless, unsearched) = conn.query_row(
        &format!(
            "SELECT count(*), coalesce(sum(a.k NOT IN (SELECT album FROM cover_search)), 0)
             FROM ({ALBUMS}) a WHERE a.coverless"
        ),
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let search = SEARCH.lock().unwrap_or_else(|p| p.into_inner()).clone();
    Ok(SearchState {
        coverless,
        unsearched,
        running: search.as_ref().is_some_and(|s| s.1),
        progress: search.map(|s| s.0),
    })
}

/// Close an album's notes: nothing to do about them.
pub async fn close_notes(
    State(app): State<Shared>,
    user: User,
    headers: HeaderMap,
    Form(f): Form<NoneForm>,
) -> Result<Response, AppError> {
    if !user.admin {
        return Ok(forbidden());
    }
    app.db()?.execute(
        &format!(
            "UPDATE flag SET resolved_at = datetime('now'), resolution = 'ignored'
             WHERE id IN (SELECT id FROM ({FLAGS} WHERE f.resolved_at IS NULL AND NOT f.blocking) WHERE album = ?)"
        ),
        [&f.album],
    )?;
    Ok(back(&headers, Some(&f.album), Ok("Closed.".into())))
}

#[derive(Deserialize)]
pub struct LaterForm {
    album: String,
}

/// Put a card off: it's asked again after everything else.
pub async fn later(
    State(app): State<Shared>,
    user: User,
    headers: HeaderMap,
    Form(f): Form<LaterForm>,
) -> Result<Response, AppError> {
    if !user.admin {
        return Ok(forbidden());
    }
    app.db()?.execute(
        "INSERT INTO review_later (album) VALUES (?)
         ON CONFLICT (album) DO UPDATE SET at = datetime('now')",
        [&f.album],
    )?;
    let to = match kind_of(&headers) {
        Some(k) => format!("/review?kind={k}"),
        None => "/review".into(),
    };
    Ok(Redirect::to(&to).into_response())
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
            return Ok(Redirect::to("/maintenance").into_response());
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
    Ok(Redirect::to("/maintenance").into_response())
}

/// Save a candidate as its album's cover.
pub async fn use_one(
    State(app): State<Shared>,
    user: User,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Result<Response, AppError> {
    if !user.admin {
        return Ok(forbidden());
    }
    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<(String, String)> {
        let (album, url): (String, String) = app.db()?.query_row(
            "SELECT album, url FROM cover_candidate WHERE id = ?",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        // The copy fetched ahead for the card, else the original.
        let stored = super::previews::stored(&app.db()?, &url)?;
        let bytes = match stored {
            Some(b) => b,
            None => super::edit::fetch_image(&url)?,
        };
        let msg = super::edit::save_cover(&app, &album, &bytes)?;
        let conn = app.db()?;
        conn.execute(
            "UPDATE cover_candidate SET status = CASE id WHEN ? THEN 'used' ELSE 'rejected' END
             WHERE album = ? AND status = 'new'",
            params![id, album],
        )?;
        Ok((msg, album))
    })
    .await?;
    Ok(match result {
        Ok((msg, album)) => back(&headers, Some(&album), Ok(msg)),
        Err(e) => back(&headers, None, Err(format!("{e:#}"))),
    })
}

#[derive(Deserialize)]
pub struct NoneForm {
    album: String,
}

/// None of an album's candidates is right.
pub async fn none(
    State(app): State<Shared>,
    user: User,
    headers: HeaderMap,
    Form(f): Form<NoneForm>,
) -> Result<Response, AppError> {
    if !user.admin {
        return Ok(forbidden());
    }
    app.db()?.execute(
        "UPDATE cover_candidate SET status = 'rejected' WHERE album = ? AND status = 'new'",
        [&f.album],
    )?;
    Ok(back(
        &headers,
        Some(&f.album),
        Ok("Rejected those covers. The album still needs one: it comes back when another is offered.".into()),
    ))
}

#[derive(Deserialize)]
pub struct DecideForm {
    action: String,
}

/// Approve or reject a proposal. Approving a match or "keep tags" runs what Review's own
/// buttons run, then imports the disc again.
pub async fn decide(
    State(app): State<Shared>,
    user: User,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<DecideForm>,
) -> Result<Response, AppError> {
    if !user.admin {
        return Ok(forbidden());
    }
    let result = tokio::task::spawn_blocking(move || {
        let album: Option<String> = app
            .db()?
            .query_row("SELECT album FROM proposal WHERE id = ?", [id], |r| {
                r.get(0)
            })
            .optional()?;
        anyhow::Ok(match decide_now(&app, id, f.action == "accept") {
            Ok((msg, key)) => (Some(key), Ok(msg)),
            Err(e) => (album, Err(format!("{e:#}"))),
        })
    })
    .await??;
    Ok(back(&headers, result.0.as_deref(), result.1))
}

/// Returns what happened, and the album's key now (a match changes it).
fn decide_now(app: &super::App, id: i64, accept: bool) -> anyhow::Result<(String, String)> {
    type Raw = (
        String,
        Option<i64>,
        String,
        Option<String>,
        Option<i64>,
        String,
    );
    let (album, disc, kind, release, medium, status): Raw = app
        .db()?
        .query_row(
            "SELECT album, disc_id, kind, release_id, medium, status FROM proposal WHERE id = ?",
            [id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .optional()?
        .context("No such proposal.")?;
    if status != "new" {
        bail!("That was already decided.");
    }
    let mark = |status: &str| -> anyhow::Result<()> {
        app.db()?.execute(
            "UPDATE proposal SET status = ?, decided_at = datetime('now') WHERE id = ?",
            params![status, id],
        )?;
        Ok(())
    };
    if !accept {
        mark("rejected")?;
        return Ok(("Set aside.".into(), album));
    }
    let msg = match (kind.as_str(), disc) {
        ("note", _) => "Done.".to_string(),
        ("match", Some(d)) => {
            let release = release.context("The proposal names no release.")?;
            let medium = medium.and_then(|m| u32::try_from(m).ok());
            apply(app, d, move |cfg, conn| {
                let m = manual::run(
                    cfg,
                    conn,
                    &mut mb::Mb::new(),
                    &d.to_string(),
                    None,
                    &release,
                    medium,
                )?;
                Ok(format!(
                    "Matched to {}, medium {} of {}.",
                    m.release, m.medium, m.media_count
                ))
            })?
        }
        ("keep_tags", Some(d)) => apply(app, d, move |_, conn| {
            manual::keep_tags(conn, d)?;
            Ok("Keeping the rip's own tags.".to_string())
        })?,
        _ => bail!("The proposal is incomplete."),
    };
    mark("accepted")?;
    let key = match (disc, kind != "note") {
        (Some(d), true) => settled(&app.db()?, d, &album)?,
        _ => album,
    };
    Ok((msg, key))
}

/// After a disc's match or "keep tags": other answers to the same question are moot, and
/// what's still waiting follows the album if its key changed (a match makes the release
/// the key instead of the folder). Returns the album's key now.
pub(super) fn settled(conn: &Connection, disc: i64, old_key: &str) -> rusqlite::Result<String> {
    conn.execute(
        "UPDATE proposal SET status = 'rejected', decided_at = datetime('now')
         WHERE disc_id = ? AND status = 'new' AND kind IN ('match', 'keep_tags')",
        [disc],
    )?;
    let key: Option<String> = conn
        .query_row(
            "SELECT coalesce(x.release_id, x.folder) FROM import i
             JOIN disc x ON x.folder = i.folder WHERE i.disc_id = ? LIMIT 1",
            [disc],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(key) = key.filter(|k| k != old_key) {
        conn.execute(
            "UPDATE proposal SET album = ? WHERE album = ? AND status = 'new'",
            params![key, old_key],
        )?;
        conn.execute(
            "UPDATE OR IGNORE cover_candidate SET album = ? WHERE album = ? AND status = 'new'",
            params![key, old_key],
        )?;
        conn.execute(
            "UPDATE OR IGNORE review_later SET album = ? WHERE album = ?",
            params![key, old_key],
        )?;
        return Ok(key);
    }
    Ok(old_key.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn comparing_a_match() {
        let mine = vec![
            ("Love Changes Everything".to_string(), Some(196.8)),
            ("I Can't Live Without Your Love".to_string(), Some(339.1)),
        ];
        let same = json!({ "tracks": [
            { "title": "Love changes everything", "seconds": 195.3 },
            { "title": "I Can’t Live Without Your Love", "seconds": 338.6 },
        ] });
        let (rows, verdict) = compare(&mine, &same);
        assert!(
            rows.iter().all(|r| !r.len_off && !r.title_off),
            "loose titles, 1.5 s slack"
        );
        assert_eq!(rows[0].mine_len, "3:17");
        assert!(
            verdict.starts_with("Every track length agrees"),
            "{verdict}"
        );

        let shuffled = json!({ "tracks": [
            { "title": "Love Changes Everything", "seconds": 195.3 },
            { "title": "You Can't Hide Beautiful", "seconds": 231.7 },
        ] });
        let (rows, verdict) = compare(&mine, &shuffled);
        assert!(rows[1].len_off && rows[1].title_off);
        assert!(verdict.contains("1 track differ"), "{verdict}");

        let no_lengths = json!({ "tracks": [{ "title": "a" }, { "title": "b" }] });
        assert!(compare(&mine, &no_lengths).1.contains("no track lengths"));
        let short = json!({ "tracks": [{ "title": "a", "seconds": 1.0 }] });
        let (rows, verdict) = compare(&mine, &short);
        assert!(rows[1].len_off, "a missing track is a mismatch");
        assert!(verdict.contains("has 2 tracks; this release has 1"));
    }

    #[test]
    fn counting_cards() {
        let dir = std::env::temp_dir().join(format!("khz-cards-count-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let conn = crate::db::open(&dir.join("t.db")).unwrap();
        conn.execute_batch(
            "INSERT INTO disc (folder, media, fingerprint) VALUES
               ('cd/a', 'cd', ''), ('cd/b', 'cd', ''), ('cd/c', 'cd', ''), ('cd/d', 'cd', '');
             INSERT INTO proposal (album, kind, reason, author, status) VALUES
               ('cd/a', 'note', 'r', 'x', 'accepted'), ('cd/a', 'note', 'r', 'x', 'new'),
               ('cd/b', 'note', 'r', 'x', 'rejected'),
               ('cd/c', 'note', 'r', 'x', 'new'),
               ('cd/gone', 'note', 'r', 'x', 'new');
             INSERT INTO cover_candidate (album, url, thumb, source, note) VALUES
               ('cd/d', 'u', 'u', 'mcp', '');
             INSERT INTO review_later (album) VALUES ('cd/c');",
        )
        .unwrap();
        let want = Counts {
            total: 5,
            approved: 0,
            rejected: 2,
            later: 1,
            left: 2,
        };
        assert_eq!(counts(&conn).unwrap(), want, "a and d wait; c is put off");
        let first = head(&conn, None, None).unwrap().unwrap();
        assert_eq!(first.0, "cd/a", "proposals before covers, put off last");
        assert_eq!(head(&conn, None, Some("cd/c")).unwrap().unwrap().0, "cd/c");
        assert_eq!(
            head(&conn, None, Some("cd/b")).unwrap().unwrap().0,
            "cd/a",
            "nothing waiting on b"
        );
        conn.execute(
            "UPDATE proposal SET status = 'rejected' WHERE album = 'cd/a'",
            [],
        )
        .unwrap();
        assert_eq!(head(&conn, None, None).unwrap().unwrap().0, "cd/d");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn flags_are_cards() {
        let dir = std::env::temp_dir().join(format!("khz-cards-flags-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let conn = crate::db::open(&dir.join("t.db")).unwrap();
        conn.execute_batch(
            "INSERT INTO source_folder (path, fingerprint) VALUES ('A', ''), ('B', ''), ('C', '');
             INSERT INTO source_disc (id, folder, disc_in_folder, album) VALUES (1, 'A', 1, 'a'), (2, 'B', 1, 'b'), (3, 'C', 1, 'c');
             INSERT INTO disc (folder, media, cover, fingerprint) VALUES ('cd/a', 'cd', NULL, ''), ('cd/c', 'cd', 'cover.jpg', '');
             INSERT INTO import (folder, disc_id, source) VALUES ('cd/a', 1, 'A'), ('cd/c', 3, 'C');
             INSERT INTO flag (disc_id, code, blocking, detail) VALUES
               (1, 'no_cover', 0, ''), (1, 'no_genre', 0, ''), (2, 'bad_tracks', 1, ''), (3, 'no_cover', 0, '');",
        )
        .unwrap();
        // b was never imported, so it's a card by its disc; c has a cover now.
        let c = counts(&conn).unwrap();
        assert_eq!((c.total, c.left), (2, 2));
        let all: Vec<(String, i64)> = kinds(&conn)
            .unwrap()
            .into_iter()
            .map(|k| (k.kind, k.cards))
            .collect();
        assert_eq!(all[0], ("bad_tracks".into(), 1), "questions first");
        assert_eq!(all.len(), 3);
        assert_eq!(head(&conn, None, None).unwrap().unwrap().0, "disc:2");
        let only = |k| head(&conn, Some(k), None).unwrap().map(|h| h.0);
        assert_eq!(only("no_genre").as_deref(), Some("cd/a"));
        assert_eq!(only("covers"), None);
        assert_eq!(only("weak_match"), None);
        let f = flagged(&conn, "cd/a").unwrap();
        assert_eq!((f.len(), f[0].notes.len(), f[0].questions.len()), (1, 2, 0));
        assert_eq!(offered(&conn).unwrap(), 0, "flags don't light the dot");
        conn.execute(
            "UPDATE flag SET resolved_at = 'x', resolution = 'ignored' WHERE disc_id = 1",
            [],
        )
        .unwrap();
        let c = counts(&conn).unwrap();
        assert_eq!((c.total, c.left, c.rejected), (2, 1, 1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_kind_comes_from_the_page() {
        let of = |u: &str| {
            let mut h = HeaderMap::new();
            h.insert("hx-current-url", u.parse().unwrap());
            kind_of(&h)
        };
        assert_eq!(
            of("http://x/review?msg=a&kind=no_cover").as_deref(),
            Some("no_cover")
        );
        assert_eq!(of("http://x/review?kind=%27x"), None);
        assert_eq!(of("http://x/album/a?kind=no_cover"), None);
        assert_eq!(of("http://x/review"), None);
    }

    #[test]
    fn settling_moves_whats_waiting() {
        let dir = std::env::temp_dir().join(format!("khz-cards-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let conn = crate::db::open(&dir.join("t.db")).unwrap();
        conn.execute_batch(
            "INSERT INTO source_folder (path, fingerprint) VALUES ('rips/A', '');
             INSERT INTO source_disc (id, folder, disc_in_folder) VALUES (1, 'rips/A', 1);
             INSERT INTO disc (folder, media, release_id, fingerprint) VALUES ('cd/a', 'cd', 'rel', '');
             INSERT INTO import (folder, disc_id, source) VALUES ('cd/a', 1, 'rips/A');
             INSERT INTO proposal (album, disc_id, kind, reason, author) VALUES
               ('cd/a', 1, 'keep_tags', 'r', 'x'), ('cd/a', NULL, 'note', 'n', 'x');
             INSERT INTO cover_candidate (album, url, thumb, source, note) VALUES ('cd/a', 'u', 'u', 'mcp', '');",
        )
        .unwrap();
        assert_eq!(settled(&conn, 1, "cd/a").unwrap(), "rel");
        let rows: Vec<(String, String, String)> = conn
            .prepare("SELECT kind, album, status FROM proposal ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            rows[0].2, "rejected",
            "another answer to the same disc is moot"
        );
        assert_eq!(rows[1], ("note".into(), "rel".into(), "new".into()));
        let cand: String = conn
            .query_row("SELECT album FROM cover_candidate", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cand, "rel");
    }
}
