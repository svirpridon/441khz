//! `khz identify`: decide which MusicBrainz release/medium each inventory disc is, or flag
//! it. Writes a `plan` per accepted disc. Discs with a human plan are never re-decided.

use crate::matching::{self, Local, Medium};
use crate::mb::Mb;
use anyhow::Result;
use rusqlite::{Connection, params};
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeMap;

/// Flag codes this stage owns (cleared and recomputed on every decision).
pub const CODES: &[&str] = &[
    "not_in_musicbrainz",
    "weak_match",
    "ambiguous",
    "id_mismatch",
    "other_pressing",
];
const EXACT_MIN_SCORE: f64 = 0.8;
const EXACT_MARGIN: f64 = 0.1;
/// Fuzzy (TOC-similar) hits are accepted when lengths and tags agree enough together:
/// (max per-track length difference in ms, minimum tag score). Wrong albums suggested
/// by fuzzy matching score around 0.2.
const FUZZY_RULES: &[(u64, f64)] = &[(1000, 0.7), (2000, 0.85), (5000, 0.95)];
const EXISTING_TOLERANCE_MS: u64 = 2000;
/// "Same album, another pressing": every title, the album and the artist agree, but the
/// timing belongs to a pressing MusicBrainz doesn't list. Accepted with an advisory flag.
const PRESSING_MIN_SCORE: f64 = 0.99;
const PRESSING_MAX_DIFF_MS: u64 = 20_000;

#[derive(Default, Debug)]
pub struct Summary {
    pub outcomes: BTreeMap<String, usize>,
}

pub struct Options {
    pub limit: Option<usize>,
    pub folders: Option<Vec<String>>,
    pub redo: bool,
}

struct Disc {
    id: i64,
    folder: String,
    discid: String,
    toc: String,
    mb_album_id: Option<String>,
    local: Local,
}

#[derive(Debug)]
struct Candidate {
    release_id: String,
    group: String,
    medium: u32,
    exact: bool,
    score: Option<f64>,
    max_diff_ms: Option<u64>,
    /// Tracks more than 2 s off: (track number, MusicBrainz minus ours, in ms).
    off: Vec<(usize, i64)>,
    title: String,
    label: String,
}

impl Candidate {
    fn fuzzy_ok(&self) -> bool {
        let (Some(diff), Some(score)) = (self.max_diff_ms, self.score) else {
            return false;
        };
        FUZZY_RULES
            .iter()
            .any(|&(tol, min)| diff <= tol && score >= min)
    }

    fn pressing_ok(&self) -> bool {
        self.score.is_some_and(|s| s >= PRESSING_MIN_SCORE)
            && self.max_diff_ms.is_some_and(|d| d <= PRESSING_MAX_DIFF_MS)
    }
}

enum Outcome {
    Accept {
        release_id: String,
        medium: u32,
        via: &'static str,
        score: Option<f64>,
        note: Option<(&'static str, String)>,
    },
    Flag {
        code: &'static str,
        detail: String,
    },
}

pub fn run(conn: &mut Connection, mb: &mut Mb, opts: &Options) -> Result<Summary> {
    let mut summary = Summary::default();
    let discs = pending(conn, opts)?;
    eprintln!("identifying {} discs", discs.len());
    for (i, disc) in discs.iter().enumerate() {
        // A MusicBrainz failure (e.g. still throttled after every retry) skips the disc;
        // it stays pending and the next run retries it.
        let key = match decide(conn, mb, disc) {
            Ok(outcome) => record(conn, disc, outcome)?,
            Err(e) => {
                eprintln!("  skipped {} for now: {e:#}", disc.folder);
                "skipped:musicbrainz_error".to_string()
            }
        };
        *summary.outcomes.entry(key).or_default() += 1;
        if (i + 1) % 25 == 0 {
            eprintln!(
                "  {}/{} ({} requests, {} cached)",
                i + 1,
                discs.len(),
                mb.requests,
                mb.cache_hits
            );
        }
    }
    Ok(summary)
}

/// Discs with a Disc ID and no structural blocking flag, not yet planned (or all
/// non-human ones with `redo`).
fn pending(conn: &Connection, opts: &Options) -> Result<Vec<Disc>> {
    if opts.redo {
        // Undo automatic decisions, including Repair's: reopen the flags it resolved.
        conn.execute_batch(
            "DELETE FROM plan WHERE via NOT IN ('human', 'tags');
             UPDATE flag SET resolved_at = NULL
              WHERE resolved_at IS NOT NULL AND code IN ('bad_tracks', 'weak_match', 'not_in_musicbrainz')
                AND disc_id IN (SELECT disc_id FROM autofix WHERE kind = 'regrouped' AND undone_at IS NULL);
             DELETE FROM autofix WHERE kind = 'regrouped' AND undone_at IS NULL;",
        )?;
    }
    let mut stmt = conn.prepare(
        "SELECT d.id, d.folder, d.discid, d.toc, d.mb_album_id, d.album, d.artist FROM source_disc d
         WHERE d.discid IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM plan p WHERE p.disc_id = d.id)
           AND NOT EXISTS (SELECT 1 FROM flag f WHERE f.disc_id = d.id AND f.resolved_at IS NULL
                           AND f.code IN ('not_cd', 'bad_tracks', 'unaligned'))
         ORDER BY d.folder, d.disc_in_folder",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, Option<String>>(4)?,
            r.get::<_, Option<String>>(5)?,
            r.get::<_, Option<String>>(6)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, folder, discid, toc, mb_album_id, album, artist) = row?;
        if let Some(only) = &opts.folders
            && !only.contains(&folder)
        {
            continue;
        }
        let local = load_local(conn, id, album, artist)?;
        out.push(Disc {
            id,
            folder,
            discid,
            toc,
            mb_album_id,
            local,
        });
        if opts.limit.is_some_and(|l| out.len() >= l) {
            break;
        }
    }
    Ok(out)
}

pub fn load_local(
    conn: &Connection,
    disc_id: i64,
    album: Option<String>,
    artist: Option<String>,
) -> Result<Local> {
    let mut stmt =
        conn.prepare("SELECT samples, tags FROM source_track WHERE disc_id = ? ORDER BY position")?;
    let mut titles = Vec::new();
    let mut lengths_ms = Vec::new();
    for row in stmt.query_map([disc_id], |r| {
        Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, String>(1)?))
    })? {
        let (samples, tags) = row?;
        let tags: BTreeMap<String, Vec<String>> = serde_json::from_str(&tags)?;
        titles.push(tags.get("TITLE").and_then(|v| v.first()).cloned());
        lengths_ms.push(samples.unwrap_or(0) as u64 * 1000 / 44_100);
    }
    Ok(Local {
        album,
        artist,
        titles,
        lengths_ms,
    })
}

fn decide(conn: &Connection, mb: &mut Mb, d: &Disc) -> Result<Outcome> {
    let path = format!(
        "discid/{}?toc={}&cdstubs=no&inc=recordings+artist-credits+release-groups",
        d.discid, d.toc
    );
    let resp = mb.get(conn, &path)?.unwrap_or(Value::Null);
    let exact = resp.get("id").is_some();
    let releases: Vec<Value> = resp["releases"].as_array().cloned().unwrap_or_default();
    let cands = candidates(d, &releases, exact);

    // An existing MusicBrainz ID that the TOC lookup confirms wins outright.
    if let Some(existing) = &d.mb_album_id
        && let Some(c) = best(cands.iter().filter(|c| &c.release_id == existing))
    {
        return Ok(accept(c, "existing"));
    }
    if exact {
        let groups = by_group(&cands);
        let top = best(cands.iter()).expect("exact hit has candidates");
        if let Some(existing) = &d.mb_album_id {
            // Tagged release isn't among the exact hits: fine if it's the same release
            // group (another pressing), suspicious otherwise.
            let tagged_group = release_group_of(conn, mb, existing)?;
            if tagged_group
                .as_deref()
                .is_some_and(|g| !groups.contains_key(g))
            {
                return Ok(Outcome::Flag {
                    code: "id_mismatch",
                    detail: format!(
                        "tagged release {existing} is not what the Disc ID says: {}",
                        list(&cands)
                    ),
                });
            }
        }
        if groups.len() == 1 {
            return Ok(accept(top, "exact"));
        }
        let top_score = top.score.unwrap_or(0.0);
        let runner_up = cands
            .iter()
            .filter(|c| c.group != top.group)
            .filter_map(|c| c.score)
            .fold(0.0, f64::max);
        if top_score >= EXACT_MIN_SCORE && top_score - runner_up >= EXACT_MARGIN {
            return Ok(accept(top, "exact"));
        }
        return Ok(Outcome::Flag {
            code: "ambiguous",
            detail: format!("Disc ID matches several albums: {}", list(&cands)),
        });
    }
    // Fuzzy (TOC-similar) hits: only a suggestion unless the tags agree strongly.
    if let Some(top) = best(cands.iter().filter(|c| c.fuzzy_ok())) {
        return Ok(accept(top, "fuzzy"));
    }
    // Same album, another pressing: right release, its timing just isn't listed.
    if let Some(top) = best(cands.iter().filter(|c| c.pressing_ok())) {
        let tracks: Vec<String> = top
            .off
            .iter()
            .map(|(n, d)| format!("{n} ({:+.1} s)", -(*d as f64) / 1000.0))
            .collect();
        let detail = format!(
            "same album as \"{}\", another pressing: track{} {} differ from every pressing MusicBrainz lists. \
             Adding this Disc ID to MusicBrainz helps the next person.",
            top.title,
            if tracks.len() == 1 { "" } else { "s" },
            tracks.join(", ")
        );
        let mut out = accept(top, "pressing");
        if let Outcome::Accept { note, .. } = &mut out {
            *note = Some(("other_pressing", detail));
        }
        return Ok(out);
    }
    // No usable TOC hit: try the tagged release directly.
    if let Some(existing) = &d.mb_album_id
        && let Some(rel) = mb.get(
            conn,
            &format!("release/{existing}?inc=recordings+artist-credits+release-groups+discids"),
        )?
    {
        let cs = candidates(d, std::slice::from_ref(&rel), false);
        if let Some(c) = best(
            cs.iter()
                .filter(|c| c.max_diff_ms.is_some_and(|d| d <= EXISTING_TOLERANCE_MS)),
        ) {
            return Ok(accept(c, "existing"));
        }
        return Ok(Outcome::Flag {
            code: "id_mismatch",
            detail: format!(
                "tagged release {existing} has no medium matching these {} tracks",
                d.local.lengths_ms.len()
            ),
        });
    }
    if cands.is_empty() {
        Ok(Outcome::Flag {
            code: "not_in_musicbrainz",
            detail: format!("no release has Disc ID {}", d.discid),
        })
    } else {
        Ok(Outcome::Flag {
            code: "weak_match",
            detail: format!("only similar-timing releases: {}", list(&cands)),
        })
    }
}

fn candidates(d: &Disc, releases: &[Value], exact: bool) -> Vec<Candidate> {
    let mut out = Vec::new();
    for rel in releases {
        for m in matching::mediums(rel) {
            let on_this_medium = m.discids.contains(&d.discid.as_str());
            if exact && !on_this_medium {
                continue;
            }
            if !exact && m.tracks.len() != d.local.lengths_ms.len() {
                continue;
            }
            out.push(candidate(&d.local, &m, exact));
        }
    }
    out
}

fn candidate(local: &Local, m: &Medium, exact: bool) -> Candidate {
    let rel = m.release;
    let label = format!(
        "\"{}\" by {} ({}{}{}, medium {}){}",
        rel["title"].as_str().unwrap_or("?"),
        matching::artist_credit(rel),
        rel["date"].as_str().unwrap_or("no date"),
        rel["country"]
            .as_str()
            .map(|c| format!(", {c}"))
            .unwrap_or_default(),
        m.format.map(|f| format!(", {f}")).unwrap_or_default(),
        m.position,
        matching::tag_score(local, m)
            .map(|s| format!(" score {s:.2}"))
            .unwrap_or_default(),
    );
    Candidate {
        release_id: rel["id"].as_str().unwrap_or("").to_string(),
        group: matching::release_group_id(rel).to_string(),
        medium: m.position,
        exact,
        score: matching::tag_score(local, m),
        max_diff_ms: matching::max_length_diff(local, m),
        off: local
            .lengths_ms
            .iter()
            .zip(&m.tracks)
            .enumerate()
            .filter_map(|(i, (&ours, t))| {
                let theirs = t.length_ms? as i64;
                let d = theirs - ours as i64;
                (d.abs() > 2000).then_some((i + 1, d))
            })
            .collect(),
        title: rel["title"].as_str().unwrap_or("?").to_string(),
        label,
    }
}

/// Highest tag score; ties keep the first-seen candidate (MusicBrainz's own order).
fn best<'a>(cands: impl Iterator<Item = &'a Candidate>) -> Option<&'a Candidate> {
    cands.fold(None, |acc: Option<&Candidate>, c| match acc {
        Some(a) if a.score.unwrap_or(0.0) >= c.score.unwrap_or(0.0) => Some(a),
        _ => Some(c),
    })
}

fn by_group(cands: &[Candidate]) -> BTreeMap<&str, Vec<&Candidate>> {
    let mut m: BTreeMap<&str, Vec<&Candidate>> = BTreeMap::new();
    for c in cands {
        m.entry(c.group.as_str()).or_default().push(c);
    }
    m
}

fn release_group_of(conn: &Connection, mb: &mut Mb, release: &str) -> Result<Option<String>> {
    Ok(mb
        .get(conn, &format!("release/{release}?inc=release-groups"))?
        .map(|r| matching::release_group_id(&r).to_string()))
}

fn accept(c: &Candidate, via: &'static str) -> Outcome {
    let via = if via == "exact" && !c.exact {
        "fuzzy"
    } else {
        via
    };
    Outcome::Accept {
        release_id: c.release_id.clone(),
        medium: c.medium,
        via,
        score: c.score,
        note: None,
    }
}

fn list(cands: &[Candidate]) -> String {
    let mut seen = std::collections::HashSet::new();
    let mut v: Vec<&Candidate> = cands
        .iter()
        .filter(|c| seen.insert((&c.group, c.medium)))
        .collect();
    v.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    v.iter()
        .take(4)
        .map(|c| c.label.as_str())
        .collect::<Vec<_>>()
        .join("; ")
}

fn record(conn: &mut Connection, d: &Disc, outcome: Outcome) -> Result<String> {
    let tx = conn.transaction()?;
    let placeholders = CODES
        .iter()
        .map(|c| format!("'{c}'"))
        .collect::<Vec<_>>()
        .join(",");
    tx.execute(
        &format!("DELETE FROM flag WHERE disc_id = ? AND resolved_at IS NULL AND code IN ({placeholders})"),
        [d.id],
    )?;
    let key = match outcome {
        Outcome::Accept {
            release_id,
            medium,
            via,
            score,
            note,
        } => {
            if let Some((code, detail)) = note {
                tx.execute(
                    "INSERT INTO flag (disc_id, code, blocking, detail) VALUES (?, ?, 0, ?)",
                    params![d.id, code, detail],
                )?;
            }
            tx.execute(
                "INSERT INTO plan (disc_id, release_id, medium, discid, via, score) VALUES (?, ?, ?, ?, ?, ?)",
                params![d.id, release_id, medium, d.discid, via, score],
            )?;
            let plan = tx.last_insert_rowid();
            tx.execute(
                "INSERT INTO plan_track (plan_id, position, path) SELECT ?, position, path FROM source_track WHERE disc_id = ?",
                params![plan, d.id],
            )?;
            format!("accepted:{via}")
        }
        Outcome::Flag { code, detail } => {
            tx.execute(
                "INSERT INTO flag (disc_id, code, blocking, detail) VALUES (?, ?, 1, ?)",
                params![d.id, code, detail],
            )?;
            eprintln!("  {code}: {}", d.folder);
            format!("flagged:{code}")
        }
    };
    tx.commit()?;
    Ok(key)
}

/// One candidate medium, laid out for a human to compare with the disc.
#[derive(Serialize, Debug)]
pub struct Evidence {
    pub release_id: String,
    pub medium: u32,
    pub title: String,
    pub artist: String,
    pub date: String,
    pub country: String,
    pub format: String,
    /// The Disc ID is on this medium.
    pub exact: bool,
    /// The files' existing MUSICBRAINZ_ALBUMID.
    pub tagged: bool,
    pub score: Option<f64>,
    pub max_diff_ms: Option<u64>,
    pub tracks: Vec<(String, Option<u64>)>,
}

/// What identify saw for a disc, from the response cache only (no network): the Disc ID
/// lookup's releases and the tagged release, as candidate mediums with the same track
/// count. Best first.
pub fn evidence(conn: &Connection, disc_id: i64) -> Result<(Local, Vec<Evidence>)> {
    let (discid, toc, mb_album_id, album, artist): (
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    ) = conn.query_row(
        "SELECT discid, toc, mb_album_id, album, artist FROM source_disc WHERE id = ?",
        [disc_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    )?;
    let local = load_local(conn, disc_id, album, artist)?;
    let mut mb = Mb::offline();
    let mut releases: Vec<Value> = Vec::new();
    if let (Some(discid), Some(toc)) = (&discid, &toc) {
        let path = format!(
            "discid/{discid}?toc={toc}&cdstubs=no&inc=recordings+artist-credits+release-groups"
        );
        if let Some(resp) = mb.get(conn, &path)? {
            releases.extend(resp["releases"].as_array().cloned().unwrap_or_default());
        }
    }
    if let Some(id) = &mb_album_id {
        for inc in [
            "recordings+artist-credits+release-groups+discids",
            crate::import::RELEASE_INC,
        ] {
            if let Some(rel) = mb.get(conn, &format!("release/{id}?inc={inc}"))? {
                releases.push(rel);
                break;
            }
        }
    }
    let mut out: Vec<Evidence> = Vec::new();
    for rel in &releases {
        for m in matching::mediums(rel) {
            let exact = discid.as_deref().is_some_and(|d| m.discids.contains(&d));
            if !exact && m.tracks.len() != local.lengths_ms.len() {
                continue;
            }
            let release_id = rel["id"].as_str().unwrap_or("").to_string();
            if out
                .iter()
                .any(|e| e.release_id == release_id && e.medium == m.position)
            {
                continue;
            }
            out.push(Evidence {
                tagged: mb_album_id.as_deref() == Some(release_id.as_str()),
                release_id,
                medium: m.position,
                title: rel["title"].as_str().unwrap_or("?").to_string(),
                artist: matching::artist_credit(rel),
                date: rel["date"].as_str().unwrap_or("").to_string(),
                country: rel["country"].as_str().unwrap_or("").to_string(),
                format: m.format.unwrap_or("").to_string(),
                exact,
                score: matching::tag_score(&local, &m),
                max_diff_ms: matching::max_length_diff(&local, &m),
                tracks: m
                    .tracks
                    .iter()
                    .map(|t| (t.title.to_string(), t.length_ms))
                    .collect(),
            });
        }
    }
    out.sort_by(|a, b| {
        (b.exact, b.tagged).cmp(&(a.exact, a.tagged)).then(
            b.score
                .unwrap_or(0.0)
                .partial_cmp(&a.score.unwrap_or(0.0))
                .unwrap_or(std::cmp::Ordering::Equal),
        )
    });
    out.truncate(12);
    Ok((local, out))
}
