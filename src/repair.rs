//! Repair: regroup files that aren't one clean disc (several discs in one folder, a disc
//! scattered across folders, partial discs) by matching each file to a MusicBrainz medium
//! track. A regrouping is applied only when verified:
//! - a complete medium's rebuilt Disc ID is one MusicBrainz lists for it, or all its track
//!   lengths match within tolerance;
//! - a partial medium's files each match title and length.

use crate::matching::{self, Medium};
use crate::mb::Mb;
use crate::toc::Toc;
use anyhow::Result;
use rusqlite::{Connection, params};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};

const LENGTH_TOLERANCE_MS: u64 = 1000;
const MIN_TITLE_SIM: f64 = 0.6;
const PARTIAL_MIN_TITLE_SIM: f64 = 0.8;
const SEARCH_CANDIDATES: usize = 5;
/// A partial placement (some of a medium's tracks) needs at least this many tracks…
const MIN_PARTIAL_TRACKS: usize = 3;
// …and at least half of the folder's files (checked in `partial_ok`).

#[derive(Debug, Clone)]
struct File {
    disc_id: i64,
    path: String,
    samples: u64,
    title: Option<String>,
    mb_album_id: Option<String>,
}

impl File {
    fn length_ms(&self) -> u64 {
        self.samples * 1000 / 44_100
    }
}

struct Group {
    discs: Vec<i64>,
    album: String,
    artist: Option<String>,
    files: Vec<File>,
    /// The folder itself is the problem (`bad_tracks`: mixed or partial discs). Only then
    /// may Repair place part of it; a whole CD is placed whole or not at all.
    structural: bool,
}

/// One verified medium: which files, in medium track order.
struct Assembled {
    medium: u32,
    discid: Option<String>,
    complete: bool,
    files: Vec<(u32, String)>, // (position, path)
}

#[derive(Default, Debug)]
pub struct Summary {
    pub groups: usize,
    pub repaired_groups: usize,
    pub plans: usize,
    pub files_placed: usize,
    pub files_left: usize,
}

pub fn run(conn: &mut Connection, mb: &mut Mb) -> Result<Summary> {
    let mut summary = Summary::default();
    let groups = groups(conn)?;
    summary.groups = groups.len();
    eprintln!("repairing {} groups", groups.len());
    for g in groups {
        let found = match best_assembly(conn, mb, &g) {
            Ok(f) => f,
            Err(e) => {
                // Left flagged; the next run retries it.
                eprintln!("  skipped {} for now: {e:#}", g.album);
                summary.files_left += g.files.len();
                continue;
            }
        };
        let Some((release, assembled)) = found else {
            eprintln!(
                "  no verified regrouping: {} ({} files)",
                g.album,
                g.files.len()
            );
            summary.files_left += g.files.len();
            continue;
        };
        let placed: usize = assembled.iter().map(|a| a.files.len()).sum();
        summary.repaired_groups += 1;
        summary.plans += assembled.len();
        summary.files_placed += placed;
        summary.files_left += g.files.len() - placed;
        record(conn, &g, &release, &assembled)?;
        eprintln!(
            "  repaired: {} → {} medium(s), {}/{} files ({})",
            g.album,
            assembled.len(),
            placed,
            g.files.len(),
            release["title"].as_str().unwrap_or("?")
        );
    }
    Ok(summary)
}

/// Unplanned discs with an open `bad_tracks` flag, or that identify couldn't place
/// (`weak_match`, `not_in_musicbrainz`: retried by tag search). Discs flagged as scattered
/// are merged with the other folders holding the same album; the rest stand alone.
fn groups(conn: &Connection) -> Result<Vec<Group>> {
    let mut stmt = conn.prepare(
        "SELECT d.id, coalesce(d.album, ''), d.artist, max(f.detail LIKE '%(scattered:%'), max(f.code = 'bad_tracks')
         FROM source_disc d JOIN flag f ON f.disc_id = d.id
         WHERE f.code IN ('bad_tracks', 'weak_match', 'not_in_musicbrainz') AND f.resolved_at IS NULL
           AND NOT EXISTS (SELECT 1 FROM plan_track pt JOIN source_track t ON t.path = pt.path WHERE t.disc_id = d.id)
         GROUP BY d.id ORDER BY d.folder",
    )?;
    let rows: Vec<(i64, String, Option<String>, bool, bool)> = stmt
        .query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut scattered: BTreeMap<String, Group> = BTreeMap::new();
    let mut out = Vec::new();
    for (id, album, artist, is_scattered, structural) in rows {
        if album.is_empty() {
            continue; // nothing to search with
        }
        let files = files(conn, id)?;
        if is_scattered {
            let g = scattered
                .entry(matching::norm(&album))
                .or_insert_with(|| Group {
                    discs: Vec::new(),
                    album: album.clone(),
                    artist: None, // one artist per folder: search by album only
                    files: Vec::new(),
                    structural: true,
                });
            g.discs.push(id);
            g.files.extend(files);
        } else {
            out.push(Group {
                discs: vec![id],
                album,
                artist,
                files,
                structural,
            });
        }
    }
    out.extend(scattered.into_values());
    Ok(out)
}

fn files(conn: &Connection, disc_id: i64) -> Result<Vec<File>> {
    let mut stmt = conn.prepare(
        "SELECT path, samples, tags FROM source_track WHERE disc_id = ? ORDER BY position",
    )?;
    let rows = stmt.query_map([disc_id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<i64>>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (path, samples, tags) = row?;
        let tags: BTreeMap<String, Vec<String>> = serde_json::from_str(&tags)?;
        let first = |k: &str| tags.get(k).and_then(|v| v.first()).cloned();
        out.push(File {
            disc_id,
            path,
            samples: samples.unwrap_or(0) as u64,
            title: first("TITLE"),
            mb_album_id: first("MUSICBRAINZ_ALBUMID"),
        });
    }
    Ok(out)
}

/// Try the tagged release (if any) and the top search hits; keep the one that places the
/// most files in verified media.
fn best_assembly(
    conn: &Connection,
    mb: &mut Mb,
    g: &Group,
) -> Result<Option<(Value, Vec<Assembled>)>> {
    let mut ids: Vec<String> = g
        .files
        .iter()
        .filter_map(|f| f.mb_album_id.clone())
        .collect();
    ids.dedup();
    if ids.is_empty() {
        ids = search(conn, mb, &g.album, g.artist.as_deref())?;
    }
    let mut best: Option<(Value, Vec<Assembled>)> = None;
    for id in ids.iter().take(SEARCH_CANDIDATES) {
        let Some(rel) = mb.get(
            conn,
            &format!("release/{id}?inc=recordings+artist-credits+release-groups+discids"),
        )?
        else {
            continue;
        };
        let assembled = acceptable(g.structural, g.files.len(), assemble(&rel, &g.files));
        let placed = |a: &[Assembled]| a.iter().map(|x| x.files.len()).sum::<usize>();
        if !assembled.is_empty()
            && best
                .as_ref()
                .is_none_or(|(_, b)| placed(&assembled) > placed(b))
        {
            best = Some((rel, assembled));
        }
    }
    Ok(best)
}

/// What Repair may write. A whole CD (no structural flag) only as complete media holding
/// every one of its files: cutting a real CD into a few "verified" tracks drops the rest
/// from the library. A partial placement needs `MIN_PARTIAL_TRACKS` and half the medium.
fn acceptable(structural: bool, group_files: usize, assembled: Vec<Assembled>) -> Vec<Assembled> {
    if !structural {
        let placed: usize = assembled.iter().map(|a| a.files.len()).sum();
        let whole = assembled.iter().all(|a| a.complete) && placed == group_files;
        return if whole { assembled } else { Vec::new() };
    }
    assembled
        .into_iter()
        .filter(|a| a.complete || partial_ok(a.files.len(), group_files))
        .collect()
}

pub fn partial_ok(placed: usize, folder_files: usize) -> bool {
    placed >= MIN_PARTIAL_TRACKS && placed * 2 >= folder_files
}

fn search(
    conn: &Connection,
    mb: &mut Mb,
    album: &str,
    artist: Option<&str>,
) -> Result<Vec<String>> {
    let mut q = format!("release:\"{}\"", clean(album));
    if let Some(a) = artist.filter(|a| !matching::norm(a).starts_with("various")) {
        q.push_str(&format!(" AND artist:\"{}\"", clean(a)));
    }
    let resp = mb.get(conn, &format!("release?limit=10&query={}", encode(&q)))?;
    Ok(resp
        .and_then(|r| r["releases"].as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|r| r["id"].as_str().map(str::to_string))
        .collect())
}

/// Percent-encode for a URL query value.
pub fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Text for a quoted MusicBrainz (Lucene) search term: operators become spaces.
pub fn clean(s: &str) -> String {
    s.chars()
        .map(|c| {
            if "+-&|!(){}[]^\"~*?:\\/_".contains(c) {
                ' '
            } else {
                c
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Assign files to medium tracks (best title + length first, each used once) and keep
/// only media that verify.
fn assemble(rel: &Value, files: &[File]) -> Vec<Assembled> {
    let media = matching::mediums(rel);
    let mut pairs: Vec<(f64, usize, usize, usize)> = Vec::new(); // (score, file, medium idx, track idx)
    for (fi, f) in files.iter().enumerate() {
        for (mi, m) in media.iter().enumerate() {
            for (ti, t) in m.tracks.iter().enumerate() {
                let len_ok = t
                    .length_ms
                    .is_none_or(|l| l.abs_diff(f.length_ms()) <= LENGTH_TOLERANCE_MS);
                let sim = f
                    .title
                    .as_deref()
                    .map_or(0.0, |title| matching::title_sim(title, t.title));
                if len_ok && sim >= MIN_TITLE_SIM {
                    pairs.push((sim, fi, mi, ti));
                }
            }
        }
    }
    pairs.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    let mut file_used = vec![false; files.len()];
    let mut slot_used: HashMap<(usize, usize), f64> = HashMap::new();
    let mut per_medium: BTreeMap<usize, Vec<(usize, usize, f64)>> = BTreeMap::new(); // mi -> (track idx, file, sim)
    for (sim, fi, mi, ti) in pairs {
        if file_used[fi] || slot_used.contains_key(&(mi, ti)) {
            continue;
        }
        file_used[fi] = true;
        slot_used.insert((mi, ti), sim);
        per_medium.entry(mi).or_default().push((ti, fi, sim));
    }
    let mut out = Vec::new();
    for (mi, mut assigned) in per_medium {
        let m = &media[mi];
        assigned.sort_by_key(|a| a.0);
        let complete = assigned.len() == m.tracks.len();
        let verified = if complete {
            verify_complete(m, &assigned, files)
        } else {
            verify_partial(m, &assigned, files)
        };
        let Some(discid) = verified else { continue };
        out.push(Assembled {
            medium: m.position,
            discid,
            complete,
            files: assigned
                .iter()
                .map(|&(ti, fi, _)| (ti as u32 + 1, files[fi].path.clone()))
                .collect(),
        });
    }
    out
}

/// A complete medium verifies by Disc ID, or failing that by every track length. Returns
/// the Disc ID to use for the library folder.
fn verify_complete(
    m: &Medium,
    assigned: &[(usize, usize, f64)],
    files: &[File],
) -> Option<Option<String>> {
    let samples: Vec<u64> = assigned
        .iter()
        .map(|&(_, fi, _)| files[fi].samples)
        .collect();
    let discid = Toc::from_sample_counts(&samples).ok().map(|t| t.discid());
    if let Some(id) = &discid
        && m.discids.contains(&id.as_str())
    {
        return Some(Some(id.clone()));
    }
    let all_lengths = assigned.iter().all(|&(ti, fi, _)| {
        m.tracks[ti]
            .length_ms
            .is_some_and(|l| l.abs_diff(files[fi].length_ms()) <= LENGTH_TOLERANCE_MS)
    });
    all_lengths.then_some(discid)
}

/// A partial medium verifies when every placed file has a known, matching length and a
/// strong title match. Its folder uses one of the medium's Disc IDs, if MusicBrainz has one.
fn verify_partial(
    m: &Medium,
    assigned: &[(usize, usize, f64)],
    files: &[File],
) -> Option<Option<String>> {
    let ok = assigned.iter().all(|&(ti, fi, sim)| {
        sim >= PARTIAL_MIN_TITLE_SIM
            && m.tracks[ti]
                .length_ms
                .is_some_and(|l| l.abs_diff(files[fi].length_ms()) <= LENGTH_TOLERANCE_MS)
    });
    ok.then(|| m.discids.first().map(|s| s.to_string()))
}

fn record(conn: &mut Connection, g: &Group, rel: &Value, assembled: &[Assembled]) -> Result<()> {
    let tx = conn.transaction()?;
    let release_id = rel["id"].as_str().unwrap_or("");
    let path_disc: HashMap<&str, i64> = g
        .files
        .iter()
        .map(|f| (f.path.as_str(), f.disc_id))
        .collect();
    for a in assembled {
        let first_disc = a
            .files
            .first()
            .and_then(|(_, p)| path_disc.get(p.as_str()))
            .copied();
        tx.execute(
            "INSERT INTO plan (disc_id, release_id, medium, discid, via, score) VALUES (?, ?, ?, ?, 'repair', ?)",
            params![first_disc, release_id, a.medium, a.discid, if a.complete { 1.0 } else { 0.5 }],
        )?;
        let plan = tx.last_insert_rowid();
        for (pos, path) in &a.files {
            tx.execute(
                "INSERT INTO plan_track (plan_id, position, path) VALUES (?, ?, ?)",
                params![plan, pos, path],
            )?;
        }
    }
    // Resolve bad_tracks on discs whose every file found a place; log the fix.
    let placed: std::collections::HashSet<&str> = assembled
        .iter()
        .flat_map(|a| a.files.iter().map(|(_, p)| p.as_str()))
        .collect();
    for &d in &g.discs {
        let all_placed = g
            .files
            .iter()
            .filter(|f| f.disc_id == d)
            .all(|f| placed.contains(f.path.as_str()));
        if all_placed {
            tx.execute(
                "UPDATE flag SET resolved_at = datetime('now') WHERE disc_id = ? AND resolved_at IS NULL
                 AND code IN ('bad_tracks', 'weak_match', 'not_in_musicbrainz')",
                [d],
            )?;
        }
        let summary: Vec<String> = assembled
            .iter()
            .map(|a| {
                format!(
                    "medium {}{} ({} files)",
                    a.medium,
                    if a.complete { "" } else { ", partial" },
                    a.files.len()
                )
            })
            .collect();
        tx.execute(
            "INSERT INTO autofix (disc_id, kind, detail) VALUES (?, 'regrouped', ?)",
            params![
                d,
                format!(
                    "matched to \"{}\" ({release_id}): {}",
                    rel["title"].as_str().unwrap_or("?"),
                    summary.join(", ")
                )
            ],
        )?;
    }
    tx.commit()?;
    Ok(())
}

/// Undo Repair placements that today's rules reject: a whole CD cut into a few tracks, or
/// a partial placement under the minimum. Removes their library folders (reflinked
/// copies; the rips are never touched), import rows and plans, and marks the regrouping
/// undone, so identify / repair / import can redo those discs. Returns the source folders.
pub fn undo_rejected(
    cfg: &crate::config::Config,
    conn: &mut Connection,
    dry_run: bool,
) -> Result<Vec<String>> {
    let plans: Vec<(i64, i64, String, String, f64, i64, i64, bool)> = conn
        .prepare(
            "SELECT p.id, p.disc_id, d.folder, p.release_id, p.score,
                    (SELECT count(*) FROM plan_track pt WHERE pt.plan_id = p.id),
                    (SELECT count(*) FROM source_track t WHERE t.disc_id = p.disc_id),
                    EXISTS (SELECT 1 FROM flag f WHERE f.disc_id = p.disc_id AND f.code = 'bad_tracks')
             FROM plan p JOIN source_disc d ON d.id = p.disc_id WHERE p.via = 'repair'",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut undone = Vec::new();
    for (plan, disc, source, _release, score, placed, files, structural) in plans {
        let partial = score < 1.0;
        let reject = if !structural {
            partial || placed < files
        } else if partial {
            !partial_ok(placed as usize, files as usize)
        } else {
            false
        };
        if !reject {
            continue;
        }
        if dry_run {
            println!(
                "would undo: {source} ({placed} of {files} files{})",
                if partial { ", partial" } else { "" }
            );
            undone.push(source);
            continue;
        }
        let folders: Vec<String> = conn
            .prepare(
                "SELECT folder FROM import WHERE plan_id = ? AND folder NOT LIKE 'duplicate:%'",
            )?
            .query_map([plan], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for f in &folders {
            let dir = cfg.library.join(f);
            if !f.contains('/') || !dir.starts_with(&cfg.library) || dir == cfg.library {
                anyhow::bail!("refusing to remove {}", dir.display());
            }
            if dir.exists() {
                std::fs::remove_dir_all(&dir)?;
            }
        }
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM import WHERE plan_id = ?", [plan])?;
        for f in &folders {
            tx.execute("DELETE FROM disc WHERE folder = ?", [f])?;
        }
        tx.execute("DELETE FROM plan WHERE id = ?", [plan])?;
        tx.execute(
            "UPDATE autofix SET undone_at = datetime('now') WHERE disc_id = ? AND kind = 'regrouped' AND undone_at IS NULL",
            [disc],
        )?;
        tx.commit()?;
        eprintln!(
            "  undid: {source} ({placed} of {files} files{})",
            if partial { ", partial" } else { "" }
        );
        undone.push(source);
    }
    undone.sort();
    undone.dedup();
    Ok(undone)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, title: &str, sectors: u64) -> File {
        File {
            disc_id: 1,
            path: path.into(),
            samples: sectors * 588,
            title: Some(title.into()),
            mb_album_id: None,
        }
    }

    /// A two-disc release whose media carry the Disc IDs our files rebuild to.
    fn release(d1: &[(&str, u64)], d2: &[(&str, u64)]) -> Value {
        let medium = |pos: u32, tracks: &[(&str, u64)]| {
            let sectors: Vec<u64> = tracks.iter().map(|t| t.1).collect();
            let discid =
                Toc::from_sample_counts(&sectors.iter().map(|s| s * 588).collect::<Vec<_>>())
                    .unwrap()
                    .discid();
            serde_json::json!({
                "position": pos, "format": "CD", "discs": [{"id": discid}],
                "tracks": tracks.iter().map(|(t, s)| serde_json::json!({"title": t, "length": s * 1000 / 75})).collect::<Vec<_>>()
            })
        };
        serde_json::json!({"id": "rel", "title": "Two Discs", "media": [medium(1, d1), medium(2, d2)]})
    }

    #[test]
    fn splits_two_discs_mixed_in_one_folder() {
        let d1 = [("Alpha", 15000), ("Bravo", 16000)];
        let d2 = [("Charlie", 17000), ("Delta", 18000)];
        let rel = release(&d1, &d2);
        // Both discs numbered 1-NN, interleaved in the folder.
        let files = vec![
            file("1-01 Alpha.flac", "Alpha", 15000),
            file("1-01 Charlie.flac", "Charlie", 17000),
            file("1-02 Bravo.flac", "Bravo", 16000),
            file("1-02 Delta.flac", "Delta", 18000),
        ];
        let a = assemble(&rel, &files);
        assert_eq!(a.len(), 2);
        assert!(a.iter().all(|m| m.complete && m.discid.is_some()));
        assert_eq!(
            a[1].files,
            vec![
                (1, "1-01 Charlie.flac".into()),
                (2, "1-02 Delta.flac".into())
            ]
        );
    }

    #[test]
    fn partial_disc_needs_strong_titles_and_lengths() {
        let rel = release(
            &[("Alpha", 15000), ("Bravo", 16000)],
            &[("Charlie", 17000), ("Delta", 18000)],
        );
        let a = assemble(&rel, &[file("x.flac", "Bravo", 16000)]);
        assert_eq!(a.len(), 1);
        assert!(!a[0].complete);
        assert_eq!(a[0].files, vec![(2, "x.flac".into())]);
        assert!(
            acceptable(false, 1, a).is_empty(),
            "a whole CD is never placed in part"
        );
        assert!(!partial_ok(1, 12) && !partial_ok(3, 8) && partial_ok(5, 10));
        // Right title, wrong length (> 1 s off): not placed.
        assert!(assemble(&rel, &[file("x.flac", "Bravo", 16200)]).is_empty());
        // Right length, unrelated title: not placed.
        assert!(assemble(&rel, &[file("x.flac", "Zulu Tango", 16000)]).is_empty());
    }
}
