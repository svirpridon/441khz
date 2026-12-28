//! `khz inventory`: walk the source, split folders into discs, build TOCs and Disc IDs,
//! and raise structural flags. No network. Unchanged folders are skipped.

use crate::config::Config;
use crate::source::{self, DiscFiles, SourceFile};
use crate::toc::{Toc, TocError};
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use sha1::{Digest, Sha1};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[derive(Default, Debug)]
pub struct Summary {
    pub folders_seen: usize,
    pub folders_scanned: usize,
    pub folders_removed: usize,
    pub discs_added: usize,
    pub read_errors: usize,
}

pub fn run(cfg: &Config, conn: &mut Connection) -> Result<Summary> {
    let mut summary = Summary::default();
    let folders = audio_folders(&cfg.source, &cfg.library)?;
    let mut seen = HashSet::new();
    for (i, (dir, files)) in folders.iter().enumerate() {
        let rel = rel(&cfg.source, dir);
        seen.insert(rel.clone());
        summary.folders_seen += 1;
        let fp = fingerprint(files);
        let known: Option<String> = conn
            .query_row(
                "SELECT fingerprint FROM source_folder WHERE path = ?",
                [&rel],
                |r| r.get(0),
            )
            .optional()?;
        if known.as_deref() == Some(fp.as_str()) {
            continue;
        }
        let tx = conn.transaction()?;
        summary.discs_added += scan_folder(cfg, &tx, &rel, &fp, files, &mut summary.read_errors)?;
        tx.commit()?;
        summary.folders_scanned += 1;
        if summary.folders_scanned % 100 == 0 {
            eprintln!(
                "  scanned {} folders ({} of {} seen)",
                summary.folders_scanned,
                i + 1,
                folders.len()
            );
        }
    }
    summary.folders_removed = remove_missing(conn, &seen)?;
    refresh_duplicate_flags(conn)?;
    annotate_scattered(conn)?;
    Ok(summary)
}

/// Folders under `root` that directly contain audio files, skipping the library itself,
/// `lost+found` and dot-directories.
fn audio_folders(
    root: &Path,
    library: &Path,
) -> Result<Vec<(PathBuf, Vec<(PathBuf, std::fs::Metadata)>)>> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let mut audio = Vec::new();
        let entries =
            std::fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))?;
        for e in entries {
            let e = e?;
            let path = e.path();
            let name = e.file_name();
            let name = name.to_string_lossy();
            let ft = e.file_type()?;
            if ft.is_dir() {
                if name.starts_with('.') || name == "lost+found" || path == library {
                    continue;
                }
                stack.push(path);
            } else if ft.is_file() && source::is_audio(&path) {
                audio.push((path, e.metadata()?));
            }
        }
        if !audio.is_empty() {
            audio.sort_by(|a, b| a.0.cmp(&b.0));
            out.push((dir, audio));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

pub fn rel(root: &Path, p: &Path) -> String {
    p.strip_prefix(root)
        .unwrap_or(p)
        .to_string_lossy()
        .into_owned()
}

pub fn fingerprint(files: &[(PathBuf, std::fs::Metadata)]) -> String {
    let mut h = Sha1::new();
    for (p, m) in files {
        let mtime = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
        let line = format!(
            "{}\t{}\t{:?}\n",
            p.file_name().unwrap_or_default().to_string_lossy(),
            m.len(),
            mtime
        );
        h.update(line.as_bytes());
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn scan_folder(
    cfg: &Config,
    tx: &Transaction,
    rel_dir: &str,
    fp: &str,
    files: &[(PathBuf, std::fs::Metadata)],
    read_errors: &mut usize,
) -> Result<usize> {
    tx.execute("DELETE FROM source_folder WHERE path = ?", [rel_dir])?;
    tx.execute(
        "INSERT INTO source_folder (path, fingerprint) VALUES (?, ?)",
        params![rel_dir, fp],
    )?;
    let mut read = Vec::new();
    for (p, _) in files {
        match source::read_file(p) {
            Ok(f) => read.push(f),
            Err(e) => {
                *read_errors += 1;
                eprintln!("  warning: cannot read {}: {e:#}", p.display());
            }
        }
    }
    let discs = source::split_discs(read);
    for (i, disc) in discs.iter().enumerate() {
        insert_disc(cfg, tx, rel_dir, i + 1, disc)?;
    }
    Ok(discs.len())
}

struct Flag {
    code: &'static str,
    blocking: bool,
    detail: String,
}

fn insert_disc(
    cfg: &Config,
    tx: &Transaction,
    rel_dir: &str,
    n: usize,
    disc: &DiscFiles,
) -> Result<()> {
    let first = &disc.files[0];
    let mut flags = Vec::new();
    let (toc, toc_source) = disc_toc(disc, &mut flags);
    let album = first.tag("ALBUM");
    let artist = first.tag("ALBUMARTIST").or_else(|| first.tag("ARTIST"));
    tx.execute(
        "INSERT INTO source_disc (folder, disc_in_folder, disc_label, toc, toc_source, discid, mb_album_id, album, artist)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params![
            rel_dir,
            n as i64,
            disc.label,
            toc.as_ref().map(Toc::mb_toc_param),
            toc_source,
            toc.as_ref().map(Toc::discid),
            first.tag("MUSICBRAINZ_ALBUMID"),
            album,
            artist,
        ],
    )?;
    let disc_id = tx.last_insert_rowid();
    for (pos, f) in disc.files.iter().enumerate() {
        tx.execute(
            "INSERT INTO source_track (disc_id, position, path, format, samples, tags, audio_md5) VALUES (?, ?, ?, ?, ?, ?, ?)",
            params![
                disc_id,
                (pos + 1) as i64,
                rel(&cfg.source, &f.path),
                f.format,
                f.stream.as_ref().map(|s| s.samples as i64),
                serde_json::to_string(&f.tags)?,
                f.stream.as_ref().and_then(|s| s.md5.clone()),
            ],
        )?;
    }
    if !disc.duplicates.is_empty() {
        let names: Vec<String> = disc
            .duplicates
            .iter()
            .map(|d| {
                let how = if d.identical {
                    "identical to"
                } else {
                    "same length as (re-rip?)"
                };
                format!("{} {how} {}", file_name(&d.dropped), file_name(&d.kept))
            })
            .collect();
        flags.push(Flag {
            code: "duplicate_file",
            blocking: false,
            detail: format!(
                "ignored {} duplicate file(s): {}",
                names.len(),
                names.join("; ")
            ),
        });
    }
    // Missing genre and ReplayGain are not flagged here: import fills them in, and flags
    // `no_genre` only if MusicBrainz has none either.
    for f in flags {
        tx.execute(
            "INSERT INTO flag (disc_id, code, blocking, detail) VALUES (?, ?, ?, ?)",
            params![disc_id, f.code, f.blocking, f.detail],
        )?;
    }
    Ok(())
}

/// The disc's TOC: from a CDTOC tag when it agrees with the file count, otherwise rebuilt
/// from sample counts. Raises blocking flags when neither is possible.
fn disc_toc(disc: &DiscFiles, flags: &mut Vec<Flag>) -> (Option<Toc>, Option<&'static str>) {
    let non_cd: Vec<&SourceFile> = disc.files.iter().filter(|f| !is_cd_audio(f)).collect();
    if !non_cd.is_empty() {
        let formats: HashSet<String> = non_cd.iter().map(|f| describe(f)).collect();
        let mut formats: Vec<String> = formats.into_iter().collect();
        formats.sort();
        flags.push(Flag {
            code: "not_cd",
            blocking: true,
            detail: format!(
                "{} of {} files are not CD audio ({})",
                non_cd.len(),
                disc.files.len(),
                formats.join(", ")
            ),
        });
        return (None, None);
    }
    if disc.bad_numbering {
        let nums: Vec<String> = disc
            .files
            .iter()
            .map(|f| f.track_number().map_or("?".into(), |n| n.to_string()))
            .collect();
        flags.push(Flag {
            code: "bad_tracks",
            blocking: true,
            detail: format!(
                "track numbers are not 1..{}: {}{}",
                disc.files.len(),
                nums.join(","),
                numbering_hint(disc)
            ),
        });
        return (None, None);
    }
    if let Some(toc) = disc.files[0].tag("CDTOC").and_then(Toc::from_cdtoc)
        && toc.track_count() == disc.files.len()
    {
        return (Some(toc), Some("cdtoc"));
    }
    let samples: Vec<u64> = disc
        .files
        .iter()
        .filter_map(|f| f.stream.as_ref().map(|s| s.samples))
        .collect();
    match Toc::from_sample_counts(&samples) {
        Ok(toc) => (Some(toc), Some("samples")),
        Err(e) => {
            let code = if matches!(e, TocError::Unaligned(_)) {
                "unaligned"
            } else {
                "bad_tracks"
            };
            flags.push(Flag {
                code,
                blocking: true,
                detail: e.to_string(),
            });
            (None, None)
        }
    }
}

/// A guess at what's wrong with a disc's numbering, for the human.
fn numbering_hint(disc: &DiscFiles) -> String {
    let mut counts = std::collections::BTreeMap::new();
    for n in disc.files.iter().filter_map(SourceFile::track_number) {
        *counts.entry(n).or_insert(0) += 1;
    }
    let k = counts.values().copied().max().unwrap_or(0);
    let max = counts.keys().copied().max().unwrap_or(0) as usize;
    if k > 1 && counts.values().all(|&c| c == k) && counts.len() == max {
        return format!(" (looks like {k} discs in one folder)");
    }
    let total = disc.files[0]
        .tag("TRACKTOTAL")
        .and_then(|t| t.parse::<usize>().ok());
    if k <= 1 && total.is_some_and(|t| t > disc.files.len()) {
        return format!(
            " (partial: {} of {} tracks)",
            disc.files.len(),
            total.unwrap()
        );
    }
    String::new()
}

fn file_name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn is_cd_audio(f: &SourceFile) -> bool {
    f.format == "flac"
        && f.stream
            .as_ref()
            .is_some_and(|s| s.sample_rate == 44_100 && s.channels == 2 && s.bits == 16)
}

fn describe(f: &SourceFile) -> String {
    match &f.stream {
        Some(s) if f.format == "flac" => {
            format!("flac {}Hz/{}bit/{}ch", s.sample_rate, s.bits, s.channels)
        }
        _ => f.format.clone(),
    }
}

fn remove_missing(conn: &mut Connection, seen: &HashSet<String>) -> Result<usize> {
    let known: Vec<String> = conn
        .prepare("SELECT path FROM source_folder")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut removed = 0;
    for p in known.iter().filter(|p| !seen.contains(*p)) {
        conn.execute("DELETE FROM source_folder WHERE path = ?", [p])?;
        removed += 1;
    }
    Ok(removed)
}

/// Flag every disc whose Disc ID also appears in another source folder.
fn refresh_duplicate_flags(conn: &mut Connection) -> Result<()> {
    let tx = conn.transaction()?;
    tx.execute(
        "DELETE FROM flag WHERE code = 'duplicate_disc' AND resolved_at IS NULL",
        [],
    )?;
    tx.execute(
        "INSERT INTO flag (disc_id, code, blocking, detail)
         SELECT d.id, 'duplicate_disc', 1,
                'same Disc ID as: ' || (SELECT group_concat(o.folder, ' | ') FROM source_disc o
                                        WHERE o.discid = d.discid AND o.id != d.id)
         FROM source_disc d
         WHERE d.discid IN (SELECT discid FROM source_disc WHERE discid IS NOT NULL
                            GROUP BY discid HAVING count(*) > 1)",
        [],
    )?;
    tx.commit()?;
    Ok(())
}

/// Partial discs whose album appears in several folders (e.g. a sampler filed one track
/// per artist): if together they form tracks 1..N exactly, say so on each flag.
fn annotate_scattered(conn: &mut Connection) -> Result<()> {
    let rows: Vec<(i64, i64, String, String, String)> = conn
        .prepare(
            "SELECT f.id, d.id, d.folder, coalesce(d.album, ''), group_concat(t.tags, char(30))
             FROM flag f JOIN source_disc d ON d.id = f.disc_id JOIN source_track t ON t.disc_id = d.id
             WHERE f.code = 'bad_tracks' AND f.resolved_at IS NULL AND d.album IS NOT NULL
             GROUP BY f.id",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut by_album: std::collections::HashMap<String, Vec<(i64, String, Vec<u32>)>> =
        Default::default();
    for (flag_id, _disc, folder, album, tags) in rows {
        let nums: Vec<u32> = tags
            .split('\u{1e}')
            .filter_map(|t| serde_json::from_str::<source::Tags>(t).ok())
            .filter_map(|t| {
                t.get("TRACKNUMBER").and_then(|v| v.first()).and_then(|n| {
                    n.trim()
                        .chars()
                        .take_while(char::is_ascii_digit)
                        .collect::<String>()
                        .parse()
                        .ok()
                })
            })
            .collect();
        by_album
            .entry(album.to_lowercase())
            .or_default()
            .push((flag_id, folder, nums));
    }
    let tx = conn.transaction()?;
    for parts in by_album.values().filter(|p| p.len() > 1) {
        let mut all: Vec<u32> = parts.iter().flat_map(|p| p.2.iter().copied()).collect();
        all.sort_unstable();
        if all != (1..=all.len() as u32).collect::<Vec<_>>() {
            continue;
        }
        let folders: Vec<&str> = parts.iter().map(|p| p.1.as_str()).collect();
        for (flag_id, _, _) in parts {
            tx.execute(
                "UPDATE flag SET detail = detail || ? WHERE id = ?",
                params![
                    format!(
                        " (scattered: {} folders together make tracks 1..{}: {})",
                        folders.len(),
                        all.len(),
                        folders.join(" | ")
                    ),
                    flag_id
                ],
            )?;
        }
    }
    tx.commit()?;
    Ok(())
}
