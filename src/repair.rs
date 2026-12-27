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
            eprintln!("  no verified regrouping: {} ({} files)", g.album, g.files.len());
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
        "SELECT d.id, coalesce(d.album, ''), d.artist, f.detail LIKE '%(scattered:%'
         FROM source_disc d JOIN flag f ON f.disc_id = d.id
         WHERE f.code IN ('bad_tracks', 'weak_match', 'not_in_musicbrainz') AND f.resolved_at IS NULL
           AND NOT EXISTS (SELECT 1 FROM plan_track pt JOIN source_track t ON t.path = pt.path WHERE t.disc_id = d.id)
         ORDER BY d.folder",
    )?;
    let rows: Vec<(i64, String, Option<String>, bool)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut scattered: BTreeMap<String, Group> = BTreeMap::new();
    let mut out = Vec::new();
    for (id, album, artist, is_scattered) in rows {
        if album.is_empty() {
            continue; // nothing to search with
        }
        let files = files(conn, id)?;
        if is_scattered {
            let g = scattered.entry(matching::norm(&album)).or_insert_with(|| Group {
                discs: Vec::new(),
                album: album.clone(),
                artist: None, // one artist per folder: search by album only
                files: Vec::new(),
            });
            g.discs.push(id);
            g.files.extend(files);
        } else {
            out.push(Group { discs: vec![id], album, artist, files });
        }
    }
    out.extend(scattered.into_values());
    Ok(out)
}

fn files(conn: &Connection, disc_id: i64) -> Result<Vec<File>> {
    let mut stmt = conn.prepare("SELECT path, samples, tags FROM source_track WHERE disc_id = ? ORDER BY position")?;
    let rows = stmt.query_map([disc_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?, r.get::<_, String>(2)?)))?;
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
fn best_assembly(conn: &Connection, mb: &mut Mb, g: &Group) -> Result<Option<(Value, Vec<Assembled>)>> {
    let mut ids: Vec<String> = g.files.iter().filter_map(|f| f.mb_album_id.clone()).collect();
    ids.dedup();
    if ids.is_empty() {
        ids = search(conn, mb, &g.album, g.artist.as_deref())?;
    }
    let mut best: Option<(Value, Vec<Assembled>)> = None;
    for id in ids.iter().take(SEARCH_CANDIDATES) {
        let Some(rel) = mb.get(conn, &format!("release/{id}?inc=recordings+artist-credits+release-groups+discids"))? else {
            continue;
        };
        let assembled = assemble(&rel, &g.files);
        let placed = |a: &[Assembled]| a.iter().map(|x| x.files.len()).sum::<usize>();
        if !assembled.is_empty() && best.as_ref().is_none_or(|(_, b)| placed(&assembled) > placed(b)) {
            best = Some((rel, assembled));
        }
    }
    Ok(best)
}

fn search(conn: &Connection, mb: &mut Mb, album: &str, artist: Option<&str>) -> Result<Vec<String>> {
    let clean = |s: &str| -> String {
        s.chars().map(|c| if "+-&|!(){}[]^\"~*?:\\/_".contains(c) { ' ' } else { c }).collect::<String>()
            .split_whitespace().collect::<Vec<_>>().join(" ")
    };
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

fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Assign files to medium tracks (best title + length first, each used once) and keep
/// only media that verify.
fn assemble(rel: &Value, files: &[File]) -> Vec<Assembled> {
    let media = matching::mediums(rel);
    let mut pairs: Vec<(f64, usize, usize, usize)> = Vec::new(); // (score, file, medium idx, track idx)
    for (fi, f) in files.iter().enumerate() {
        for (mi, m) in media.iter().enumerate() {
            for (ti, t) in m.tracks.iter().enumerate() {
                let len_ok = t.length_ms.is_none_or(|l| l.abs_diff(f.length_ms()) <= LENGTH_TOLERANCE_MS);
                let sim = f.title.as_deref().map_or(0.0, |title| matching::title_sim(title, t.title));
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
        let verified = if complete { verify_complete(m, &assigned, files) } else { verify_partial(m, &assigned, files) };
        let Some(discid) = verified else { continue };
        out.push(Assembled {
            medium: m.position,
            discid,
            complete,
            files: assigned.iter().map(|&(ti, fi, _)| (ti as u32 + 1, files[fi].path.clone())).collect(),
        });
    }
    out
}

/// A complete medium verifies by Disc ID, or failing that by every track length. Returns
/// the Disc ID to use for the library folder.
fn verify_complete(m: &Medium, assigned: &[(usize, usize, f64)], files: &[File]) -> Option<Option<String>> {
    let samples: Vec<u64> = assigned.iter().map(|&(_, fi, _)| files[fi].samples).collect();
    let discid = Toc::from_sample_counts(&samples).ok().map(|t| t.discid());
    if let Some(id) = &discid {
        if m.discids.contains(&id.as_str()) {
            return Some(Some(id.clone()));
        }
    }
    let all_lengths = assigned.iter().all(|&(ti, fi, _)| {
        m.tracks[ti].length_ms.is_some_and(|l| l.abs_diff(files[fi].length_ms()) <= LENGTH_TOLERANCE_MS)
    });
    all_lengths.then_some(discid)
}

/// A partial medium verifies when every placed file has a known, matching length and a
/// strong title match. Its folder uses one of the medium's Disc IDs, if MusicBrainz has one.
fn verify_partial(m: &Medium, assigned: &[(usize, usize, f64)], files: &[File]) -> Option<Option<String>> {
    let ok = assigned.iter().all(|&(ti, fi, sim)| {
        sim >= PARTIAL_MIN_TITLE_SIM
            && m.tracks[ti].length_ms.is_some_and(|l| l.abs_diff(files[fi].length_ms()) <= LENGTH_TOLERANCE_MS)
    });
    ok.then(|| m.discids.first().map(|s| s.to_string()))
}

fn record(conn: &mut Connection, g: &Group, rel: &Value, assembled: &[Assembled]) -> Result<()> {
    let tx = conn.transaction()?;
    let release_id = rel["id"].as_str().unwrap_or("");
    let path_disc: HashMap<&str, i64> = g.files.iter().map(|f| (f.path.as_str(), f.disc_id)).collect();
    for a in assembled {
        let first_disc = a.files.first().and_then(|(_, p)| path_disc.get(p.as_str())).copied();
        tx.execute(
            "INSERT INTO plan (disc_id, release_id, medium, discid, via, score) VALUES (?, ?, ?, ?, 'repair', ?)",
            params![first_disc, release_id, a.medium, a.discid, if a.complete { 1.0 } else { 0.5 }],
        )?;
        let plan = tx.last_insert_rowid();
        for (pos, path) in &a.files {
            tx.execute("INSERT INTO plan_track (plan_id, position, path) VALUES (?, ?, ?)", params![plan, pos, path])?;
        }
    }
    // Resolve bad_tracks on discs whose every file found a place; log the fix.
    let placed: std::collections::HashSet<&str> =
        assembled.iter().flat_map(|a| a.files.iter().map(|(_, p)| p.as_str())).collect();
    for &d in &g.discs {
        let all_placed = g.files.iter().filter(|f| f.disc_id == d).all(|f| placed.contains(f.path.as_str()));
        if all_placed {
            tx.execute(
                "UPDATE flag SET resolved_at = datetime('now') WHERE disc_id = ? AND resolved_at IS NULL
                 AND code IN ('bad_tracks', 'weak_match', 'not_in_musicbrainz')",
                [d],
            )?;
        }
        let summary: Vec<String> = assembled
            .iter()
            .map(|a| format!("medium {}{} ({} files)", a.medium, if a.complete { "" } else { ", partial" }, a.files.len()))
            .collect();
        tx.execute(
            "INSERT INTO autofix (disc_id, kind, detail) VALUES (?, 'regrouped', ?)",
            params![d, format!("matched to \"{}\" ({release_id}): {}", rel["title"].as_str().unwrap_or("?"), summary.join(", "))],
        )?;
    }
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, title: &str, sectors: u64) -> File {
        File { disc_id: 1, path: path.into(), samples: sectors * 588, title: Some(title.into()), mb_album_id: None }
    }

    /// A two-disc release whose media carry the Disc IDs our files rebuild to.
    fn release(d1: &[(&str, u64)], d2: &[(&str, u64)]) -> Value {
        let medium = |pos: u32, tracks: &[(&str, u64)]| {
            let sectors: Vec<u64> = tracks.iter().map(|t| t.1).collect();
            let discid = Toc::from_sample_counts(&sectors.iter().map(|s| s * 588).collect::<Vec<_>>()).unwrap().discid();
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
        assert_eq!(a[1].files, vec![(1, "1-01 Charlie.flac".into()), (2, "1-02 Delta.flac".into())]);
    }

    #[test]
    fn partial_disc_needs_strong_titles_and_lengths() {
        let rel = release(&[("Alpha", 15000), ("Bravo", 16000)], &[("Charlie", 17000), ("Delta", 18000)]);
        let a = assemble(&rel, &[file("x.flac", "Bravo", 16000)]);
        assert_eq!(a.len(), 1);
        assert!(!a[0].complete);
        assert_eq!(a[0].files, vec![(2, "x.flac".into())]);
        // Right title, wrong length (> 1 s off): not placed.
        assert!(assemble(&rel, &[file("x.flac", "Bravo", 16200)]).is_empty());
        // Right length, unrelated title: not placed.
        assert!(assemble(&rel, &[file("x.flac", "Zulu Tango", 16000)]).is_empty());
    }
}
