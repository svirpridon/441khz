//! `khz scan`: rebuild the library index (`disc`, `track`) purely from the library's files
//! and `splits.json` sidecars, then check it against what `import` says it wrote. Nothing
//! but the index tables is written. Unchanged folders are skipped unless `--full`.

use crate::config::Config;
use crate::inventory;
use crate::source;
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

/// Top-level library directories, one per media type.
pub const MEDIA: &[&str] = &["cd", "vinyl", "tape", "digital"];

pub const SPLITS_FILE: &str = "splits.json";

#[derive(Default, Debug)]
pub struct Summary {
    pub folders_seen: usize,
    pub folders_scanned: usize,
    pub folders_removed: usize,
    pub bad_splits: Vec<String>,
}

pub fn run(cfg: &Config, conn: &mut Connection, full: bool) -> Result<Summary> {
    let mut s = Summary::default();
    if full {
        conn.execute("DELETE FROM disc", [])?;
    }
    let mut seen = HashSet::new();
    for (dir, files) in library_folders(&cfg.library)? {
        let folder = inventory::rel(&cfg.library, &dir);
        seen.insert(folder.clone());
        s.folders_seen += 1;
        let fp = inventory::fingerprint(&files);
        let known: Option<String> = conn
            .query_row(
                "SELECT fingerprint FROM disc WHERE folder = ?",
                [&folder],
                |r| r.get(0),
            )
            .optional()?;
        if known.as_deref() == Some(fp.as_str()) {
            continue;
        }
        let tx = conn.transaction()?;
        scan_folder(cfg, &tx, &folder, &fp, &files, &mut s)
            .with_context(|| format!("scanning {folder}"))?;
        tx.commit()?;
        s.folders_scanned += 1;
        if s.folders_scanned % 100 == 0 {
            eprintln!("  scanned {} folders", s.folders_scanned);
        }
    }
    let known: Vec<String> = conn
        .prepare("SELECT folder FROM disc")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for f in known.into_iter().filter(|f| !seen.contains(f)) {
        conn.execute("DELETE FROM disc WHERE folder = ?", [f])?;
        s.folders_removed += 1;
    }
    Ok(s)
}

/// Re-read just these library folders (after the web UI changed them). A folder that's
/// gone is dropped from the index.
pub fn rescan(cfg: &Config, conn: &mut Connection, folders: &[String]) -> Result<Summary> {
    let mut s = Summary::default();
    for folder in folders {
        let dir = cfg.library.join(folder);
        if !dir.starts_with(&cfg.library) {
            bail!("{folder} is outside the library");
        }
        let mut files = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for f in entries {
                let f = f?;
                if f.file_type()?.is_file() {
                    files.push((f.path(), f.metadata()?));
                }
            }
        }
        if !files.iter().any(|(p, _)| source::is_audio(p)) {
            s.folders_removed += conn.execute("DELETE FROM disc WHERE folder = ?", [folder])?;
            continue;
        }
        files.sort_by(|a, b| a.0.cmp(&b.0));
        let fp = inventory::fingerprint(&files);
        let tx = conn.transaction()?;
        scan_folder(cfg, &tx, folder, &fp, &files, &mut s)
            .with_context(|| format!("scanning {folder}"))?;
        tx.commit()?;
        s.folders_seen += 1;
        s.folders_scanned += 1;
    }
    Ok(s)
}

/// `<library>/<media>/<name>/` folders holding audio, with all their files (audio,
/// cover, splits.json) so that any change shows up in the fingerprint.
fn library_folders(library: &Path) -> Result<Vec<(PathBuf, Vec<(PathBuf, std::fs::Metadata)>)>> {
    let mut out = Vec::new();
    for media in MEDIA {
        let Ok(entries) = std::fs::read_dir(library.join(media)) else {
            continue;
        };
        for e in entries {
            let e = e?;
            // No skipping dot-names: a Disc ID can start with "." (MusicBrainz's base64
            // uses it for "+"), so ~1 CD folder in 64 is hidden by Unix convention.
            if !e.file_type()?.is_dir() {
                continue;
            }
            let mut files = Vec::new();
            for f in std::fs::read_dir(e.path())? {
                let f = f?;
                if f.file_type()?.is_file() {
                    files.push((f.path(), f.metadata()?));
                }
            }
            if files.iter().any(|(p, _)| source::is_audio(p)) {
                files.sort_by(|a, b| a.0.cmp(&b.0));
                out.push((e.path(), files));
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

fn scan_folder(
    cfg: &Config,
    tx: &rusqlite::Transaction,
    folder: &str,
    fp: &str,
    files: &[(PathBuf, std::fs::Metadata)],
    s: &mut Summary,
) -> Result<()> {
    tx.execute("DELETE FROM disc WHERE folder = ?", [folder])?;
    let mut tracks = Vec::new();
    for (p, _) in files.iter().filter(|(p, _)| source::is_audio(p)) {
        let Some(pos) = file_position(p) else {
            bail!("{} is not named NN.<ext>", p.display());
        };
        tracks.push((pos, source::read_file(p)?));
    }
    tracks.sort_by_key(|t| t.0);
    let names: HashSet<String> = files
        .iter()
        .filter_map(|(p, _)| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .collect();
    let cover = ["cover.jpg", "cover.png", "cover.jpeg", "cover.webp"]
        .into_iter()
        .find(|c| names.contains(*c));
    let splits = if names.contains(SPLITS_FILE) {
        let path = cfg.library.join(folder).join(SPLITS_FILE);
        match std::fs::read_to_string(&path)
            .map_err(anyhow::Error::from)
            .and_then(|j| parse_splits(&j))
        {
            Ok(sp) => sp,
            Err(e) => {
                s.bad_splits.push(format!("{folder}/{SPLITS_FILE}: {e}"));
                BTreeMap::new()
            }
        }
    } else {
        BTreeMap::new()
    };

    let first = &tracks[0].1;
    let media = folder.split('/').next().unwrap_or("cd");
    tx.execute(
        "INSERT INTO disc (folder, media, discid, release_id, release_group_id, medium, album, albumartist, date, cover, fingerprint,
                           albumartistsort)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params![
            folder,
            media,
            first.tag("MUSICBRAINZ_DISCID"),
            first.tag("MUSICBRAINZ_ALBUMID"),
            first.tag("MUSICBRAINZ_RELEASEGROUPID"),
            first.tag("DISCNUMBER").and_then(|d| d.split('/').next()?.trim().parse::<i64>().ok()),
            first.tag("ALBUM"),
            first.tag("ALBUMARTIST").or(first.tag("ARTIST")),
            first.tag("DATE"),
            cover,
            fp,
            first.tag("ALBUMARTISTSORT").map(str::to_string).or_else(|| {
                first.tag("ALBUMARTIST").or(first.tag("ARTIST")).map(sort_name)
            }),
        ],
    )?;
    // Genres from every track: some rips tag them per track, and one value may hold "A; B".
    let mut genres = std::collections::BTreeSet::new();
    for (_, f) in &tracks {
        for v in f.tags.get("GENRE").into_iter().flatten() {
            for g in v.split(';').map(str::trim).filter(|g| !g.is_empty()) {
                genres.insert(g.to_string());
            }
        }
    }
    for g in genres {
        tx.execute(
            "INSERT OR IGNORE INTO disc_genre (folder, genre) VALUES (?, ?)",
            params![folder, g],
        )?;
    }

    let mut insert = tx.prepare(
        "INSERT INTO track (id, folder, position, segment, file, start_sample, end_sample, samples, sample_rate,
                            title, artist, recording_id, work_id, tags)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )?;
    for (pos, f) in &tracks {
        let file = format!(
            "{folder}/{}",
            f.path.file_name().unwrap_or_default().to_string_lossy()
        );
        let stem = f
            .path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let tags = serde_json::to_string(&f.tags)?;
        let total = f.stream.as_ref().map(|st| st.samples);
        let rate = f.stream.as_ref().map(|st| st.sample_rate);
        let spans = match (splits.get(&stem), total) {
            (Some(segs), Some(total)) => match spans(segs, total) {
                Ok(sp) => Some(sp),
                Err(e) => {
                    s.bad_splits
                        .push(format!("{folder}/{SPLITS_FILE} \"{stem}\": {e}"));
                    None
                }
            },
            (Some(_), None) => {
                s.bad_splits.push(format!(
                    "{folder}/{SPLITS_FILE} \"{stem}\": only FLAC files can be split"
                ));
                None
            }
            _ => None,
        };
        match spans {
            None => {
                insert.execute(params![
                    format!("{folder}/{stem}"),
                    folder,
                    pos,
                    None::<i64>,
                    file,
                    None::<i64>,
                    None::<i64>,
                    total.map(|t| t as i64),
                    rate,
                    f.tag("TITLE"),
                    f.tag("ARTIST"),
                    f.tag("MUSICBRAINZ_TRACKID"),
                    f.tag("MUSICBRAINZ_WORKID"),
                    tags,
                ])?;
            }
            Some(sp) => {
                for (i, (seg, start, end)) in sp.iter().enumerate() {
                    insert.execute(params![
                        format!("{folder}/{stem}.{}", i + 1),
                        folder,
                        pos,
                        i as i64 + 1,
                        file,
                        *start as i64,
                        *end as i64,
                        (end - start) as i64,
                        rate,
                        seg.title.as_deref(),
                        seg.artist.as_deref().or(f.tag("ARTIST")),
                        seg.recording.as_deref(),
                        seg.work.as_deref(),
                        tags,
                    ])?;
                }
            }
        }
    }
    Ok(())
}

/// A sort name when the files have none: "The Beatles" → "Beatles, The".
pub fn sort_name(name: &str) -> String {
    for article in ["The ", "A ", "An "] {
        if let Some(rest) = name.strip_prefix(article).filter(|r| !r.is_empty()) {
            return format!("{rest}, {}", article.trim_end());
        }
    }
    name.to_string()
}

/// `03.flac` → 3.
fn file_position(p: &Path) -> Option<u32> {
    let stem = p.file_stem()?.to_str()?;
    (!stem.is_empty() && stem.chars().all(|c| c.is_ascii_digit()))
        .then(|| stem.parse().ok())
        .flatten()
}

/// One segment of a split file, as the human wrote it.
#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    pub start: u64,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub recording: Option<String>,
    pub work: Option<String>,
}

/// `splits.json` maps a file's stem to its segments, each starting at a sample offset:
///
/// ```json
/// { "02": [ { "start": 0,       "title": "Black or White (intro)" },
///           { "start": 3439800, "title": "Black or White", "recording": "<mbid>" } ] }
/// ```
///
/// Segments are contiguous: each runs to the next one's start, the last to the end of
/// the file. Unknown keys are ignored, so later phases can add some.
pub fn parse_splits(json: &str) -> Result<BTreeMap<String, Vec<Segment>>> {
    let v: Value = serde_json::from_str(json)?;
    let Some(obj) = v.as_object() else {
        bail!("expected an object of file → segments")
    };
    let mut out = BTreeMap::new();
    for (stem, segs) in obj {
        let Some(arr) = segs.as_array() else {
            bail!("\"{stem}\": expected a list of segments")
        };
        let mut list = Vec::new();
        for seg in arr {
            let Some(start) = seg["start"].as_u64() else {
                bail!("\"{stem}\": every segment needs a sample \"start\"")
            };
            let s = |k: &str| seg[k].as_str().map(str::to_string);
            list.push(Segment {
                start,
                title: s("title"),
                artist: s("artist"),
                recording: s("recording"),
                work: s("work"),
            });
        }
        out.insert(stem.clone(), list);
    }
    Ok(out)
}

/// Turn segments into `(segment, start, end)` sample spans covering the whole file.
pub fn spans(segs: &[Segment], total: u64) -> Result<Vec<(&Segment, u64, u64)>> {
    if segs.len() < 2 {
        bail!("a split needs at least two segments");
    }
    if segs[0].start != 0 {
        bail!("the first segment must start at 0");
    }
    let mut out = Vec::new();
    for (i, seg) in segs.iter().enumerate() {
        let end = segs.get(i + 1).map_or(total, |n| n.start);
        if end <= seg.start {
            bail!(
                "segment {} starts at {} but ends at {end}; starts must increase and stay inside the file",
                i + 1,
                seg.start
            );
        }
        out.push((seg, seg.start, end));
    }
    Ok(out)
}

/// Problems found by comparing the index with the `import` table.
#[derive(Default, Debug)]
pub struct Check {
    pub missing: Vec<String>,      // imported, but not in the library
    pub not_imported: Vec<String>, // in the library, but khz didn't write it
    pub wrong_release: Vec<String>,
    pub wrong_count: Vec<String>,
}

pub fn check(conn: &Connection) -> Result<Check> {
    let list = |sql: &str| -> Result<Vec<String>> {
        Ok(conn
            .prepare(sql)?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    };
    Ok(Check {
        missing: list(
            "SELECT i.folder FROM import i WHERE i.folder NOT LIKE 'duplicate:%'
             AND NOT EXISTS (SELECT 1 FROM disc d WHERE d.folder = i.folder) ORDER BY 1",
        )?,
        not_imported: list(
            "SELECT d.folder FROM disc d WHERE NOT EXISTS (SELECT 1 FROM import i WHERE i.folder = d.folder) ORDER BY 1",
        )?,
        wrong_release: list(
            "SELECT d.folder || ': files say ' || coalesce(d.release_id, 'nothing') || ', plan says ' || p.release_id
             FROM import i JOIN disc d ON d.folder = i.folder JOIN plan p ON p.id = i.plan_id
             WHERE p.release_id IS NOT NULL AND p.release_id IS NOT d.release_id ORDER BY 1",
        )?,
        wrong_count: list(
            "SELECT d.folder || ': ' || (SELECT count(DISTINCT position) FROM track t WHERE t.folder = d.folder)
                    || ' files, plan has ' || (SELECT count(*) FROM plan_track pt WHERE pt.plan_id = i.plan_id)
             FROM import i JOIN disc d ON d.folder = i.folder WHERE i.plan_id IS NOT NULL
               AND (SELECT count(DISTINCT position) FROM track t WHERE t.folder = d.folder)
                != (SELECT count(*) FROM plan_track pt WHERE pt.plan_id = i.plan_id)
             ORDER BY 1",
        )?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_parse_and_span() {
        let sp = parse_splits(
            r#"{"02": [{"start": 0, "title": "Intro"}, {"start": 1000, "title": "Song", "recording": "r1", "x": 1}]}"#,
        )
        .unwrap();
        let segs = &sp["02"];
        assert_eq!(segs[1].recording.as_deref(), Some("r1"));
        let s = spans(segs, 5000).unwrap();
        assert_eq!(
            s.iter().map(|x| (x.1, x.2)).collect::<Vec<_>>(),
            vec![(0, 1000), (1000, 5000)]
        );
    }

    #[test]
    fn bad_splits_are_rejected() {
        let seg = |start| Segment {
            start,
            title: None,
            artist: None,
            recording: None,
            work: None,
        };
        assert!(spans(&[seg(0)], 100).is_err(), "one segment");
        assert!(spans(&[seg(10), seg(50)], 100).is_err(), "gap at start");
        assert!(
            spans(&[seg(0), seg(50), seg(40)], 100).is_err(),
            "out of order"
        );
        assert!(spans(&[seg(0), seg(100)], 100).is_err(), "past the end");
        assert!(parse_splits(r#"{"01": [{"title": "no start"}]}"#).is_err());
    }

    #[test]
    fn sort_names() {
        assert_eq!(sort_name("The Beatles"), "Beatles, The");
        assert_eq!(sort_name("A Flock of Seagulls"), "Flock of Seagulls, A");
        assert_eq!(sort_name("Theory of a Deadman"), "Theory of a Deadman");
        assert_eq!(sort_name("The"), "The");
    }

    #[test]
    fn positions_from_names() {
        assert_eq!(file_position(Path::new("cd/x/03.flac")), Some(3));
        assert_eq!(file_position(Path::new("cd/x/cover.flac")), None);
    }
}
