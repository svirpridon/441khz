//! `khz import`: carry out plans. Reflink source files into the library layout, write
//! Picard-compatible tags, fetch cover art, fill in missing ReplayGain. Discs that have a
//! Disc ID but no plan (flagged) are imported with their original tags.
//!
//! The source is only ever read. Every write is checked to be under KHZ_LIBRARY, and a
//! failed reflink stops the run rather than falling back to a full copy.

use crate::config::Config;
use crate::matching;
use crate::mb::Mb;
use crate::replaygain;
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const RELEASE_INC: &str = "recordings+artist-credits+release-groups+discids+labels+isrcs+genres+recording-level-rels+work-rels";

/// Tags we own: removed and rewritten on every identified import. Everything else
/// (ReplayGain, comments, lyrics, ...) is kept.
const MANAGED_TAGS: &[&str] = &[
    "ALBUM",
    "ALBUMARTIST",
    "ALBUMARTISTSORT",
    "ARTIST",
    "ARTISTSORT",
    "TITLE",
    "TRACKNUMBER",
    "TRACKTOTAL",
    "TOTALTRACKS",
    "DISCNUMBER",
    "DISCTOTAL",
    "TOTALDISCS",
    "DATE",
    "ORIGINALDATE",
    "MEDIA",
    "LABEL",
    "CATALOGNUMBER",
    "BARCODE",
    "RELEASECOUNTRY",
    "ISRC",
    "MUSICBRAINZ_ALBUMID",
    "MUSICBRAINZ_RELEASEGROUPID",
    "MUSICBRAINZ_TRACKID",
    "MUSICBRAINZ_RELEASETRACKID",
    "MUSICBRAINZ_ARTISTID",
    "MUSICBRAINZ_ALBUMARTISTID",
    "MUSICBRAINZ_DISCID",
    "MUSICBRAINZ_WORKID",
    // Other Picard tags a previous tagging pass may have left; stale under a new release.
    "ARTISTS",
    "RELEASESTATUS",
    "RELEASETYPE",
    "ORIGINALYEAR",
    "SCRIPT",
    "ASIN",
    "MUSICBRAINZ_ALBUMSTATUS",
    "MUSICBRAINZ_ALBUMTYPE",
];

pub struct Options {
    pub dry_run: bool,
    pub limit: Option<usize>,
    /// Only discs from these source folders.
    pub folders: Option<Vec<String>>,
}

#[derive(Default, Debug)]
pub struct Summary {
    pub imported: usize,
    pub kept_tags: usize,
    pub duplicates: usize,
    pub replaygain: usize,
    pub covers: usize,
    pub no_cover: usize,
    /// MusicBrainz failed for these; the next run retries them.
    pub skipped: usize,
    /// Imported, but a file doesn't decode cleanly (flagged `damaged_audio`).
    pub damaged: usize,
    /// Library folders written, for rescanning just those.
    pub written: Vec<String>,
}

/// One library disc to write.
struct Job {
    plan_id: Option<i64>,
    disc_id: Option<i64>,
    release_id: Option<String>,
    medium: Option<u32>,
    discid: Option<String>,
    files: Vec<(u32, String)>, // (position, source path relative to KHZ_SOURCE)
    label: String,
    /// Earlier imports of this disc whose plan is gone (a `khz match` replaced it, or it
    /// was imported with its own tags). This job rewrites or moves them.
    replaces: Vec<String>,
    /// Not CD audio (flagged `not_cd`): with no release to say otherwise, it's a download.
    not_cd: bool,
}

pub fn run(cfg: &Config, conn: &mut Connection, mb: &mut Mb, opts: &Options) -> Result<Summary> {
    let mut summary = Summary::default();
    let mut jobs = jobs(conn)?;
    if let Some(only) = &opts.folders {
        jobs.retain(|j| only.contains(&j.label));
    }
    eprintln!("{} discs to import", jobs.len());
    let cover_agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(60)))
        .http_status_as_error(false)
        .user_agent(crate::mb::user_agent())
        .build()
        .into();
    for job in jobs.into_iter().take(opts.limit.unwrap_or(usize::MAX)) {
        let release = match &job.release_id {
            Some(id) => match mb.get(conn, &format!("release/{id}?inc={RELEASE_INC}")) {
                Ok(r) => r,
                Err(e) => {
                    // Not imported, so the next run picks it up again.
                    eprintln!("  skipped {} for now: {e:#}", job.label);
                    summary.skipped += 1;
                    continue;
                }
            },
            None => None,
        };
        let folder = library_folder(&job, release.as_ref());
        let dest = cfg.library.join(&folder);
        if !job.replaces.is_empty() {
            if opts.dry_run {
                println!(
                    "{} → {folder} (replacing {})",
                    job.label,
                    job.replaces.join(", ")
                );
                continue;
            }
            replace_earlier(cfg, conn, &job, &dest, release.is_some())?;
        }
        let taken: Option<String> = conn
            .query_row(
                "SELECT source FROM import WHERE folder = ?",
                [&folder],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(other) = taken {
            summary.duplicates += 1;
            note_duplicate(conn, &job, &folder, &other, opts.dry_run)?;
            continue;
        }
        if opts.dry_run {
            println!(
                "{} → {folder} ({} files{})",
                job.label,
                job.files.len(),
                if release.is_some() {
                    ""
                } else {
                    ", original tags"
                }
            );
            continue;
        }
        write_disc(
            cfg,
            conn,
            &job,
            release.as_ref(),
            &dest,
            &cover_agent,
            &mut summary,
        )
        .with_context(|| format!("importing {} into {folder}", job.label))?;
        conn.execute(
            "INSERT INTO import (folder, plan_id, disc_id, source) VALUES (?, ?, ?, ?)",
            params![folder, job.plan_id, job.disc_id, job.label],
        )?;
        summary.imported += 1;
        summary.written.push(folder.clone());
        if release.is_none() {
            summary.kept_tags += 1;
        }
        if summary.imported % 25 == 0 {
            eprintln!("  imported {}", summary.imported);
        }
    }
    Ok(summary)
}

/// Plans first (best evidence first, so it wins any Disc ID collision), then discs that
/// identify flagged but that at least have a Disc ID. Already-imported plans/discs are skipped.
fn jobs(conn: &Connection) -> Result<Vec<Job>> {
    let mut out = Vec::new();
    let mut stmt = conn.prepare(
        "SELECT p.id, p.disc_id, p.release_id, p.medium, p.discid, coalesce(d.folder, '?') FROM plan p
         LEFT JOIN source_disc d ON d.id = p.disc_id
         WHERE NOT EXISTS (SELECT 1 FROM import i WHERE i.plan_id = p.id)
         ORDER BY CASE p.via WHEN 'human' THEN 0 WHEN 'existing' THEN 1 WHEN 'exact' THEN 2
                  WHEN 'repair' THEN 3 ELSE 4 END, p.score DESC, d.folder",
    )?;
    let plans: Vec<(
        i64,
        Option<i64>,
        Option<String>,
        Option<u32>,
        Option<String>,
        String,
    )> = stmt
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    for (plan_id, disc_id, release_id, medium, discid, folder) in plans {
        let files = conn
            .prepare("SELECT position, path FROM plan_track WHERE plan_id = ? ORDER BY position")?
            .query_map([plan_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let replaces = conn
            .prepare(
                "SELECT folder FROM import WHERE disc_id = ? AND plan_id IS NULL ORDER BY folder",
            )?
            .query_map([disc_id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let not_cd = not_cd(conn, disc_id)?;
        out.push(Job {
            plan_id: Some(plan_id),
            disc_id,
            release_id,
            medium,
            discid,
            files,
            label: folder,
            replaces,
            not_cd,
        });
    }
    let mut stmt = conn.prepare(
        "SELECT d.id, d.discid, d.folder FROM source_disc d
         WHERE d.discid IS NOT NULL
           -- identify looked at it and couldn't decide: import with the rip's own tags
           AND EXISTS (SELECT 1 FROM flag f WHERE f.disc_id = d.id AND f.resolved_at IS NULL
                       AND f.code IN ('not_in_musicbrainz', 'weak_match', 'ambiguous', 'id_mismatch'))
           AND NOT EXISTS (SELECT 1 FROM plan_track pt JOIN source_track t ON t.path = pt.path WHERE t.disc_id = d.id)
           AND NOT EXISTS (SELECT 1 FROM import i WHERE i.disc_id = d.id AND i.plan_id IS NULL)
         ORDER BY d.folder, d.disc_in_folder",
    )?;
    let unplanned: Vec<(i64, String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (disc_id, discid, folder) in unplanned {
        let files = conn
            .prepare("SELECT position, path FROM source_track WHERE disc_id = ? ORDER BY position")?
            .query_map([disc_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        out.push(Job {
            plan_id: None,
            disc_id: Some(disc_id),
            release_id: None,
            medium: None,
            discid: Some(discid),
            files,
            label: folder,
            replaces: Vec::new(),
            not_cd: not_cd(conn, Some(disc_id))?,
        });
    }
    Ok(out)
}

fn not_cd(conn: &Connection, disc_id: Option<i64>) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT count(*) > 0 FROM flag WHERE disc_id = ? AND code = 'not_cd'",
        [disc_id],
        |r| r.get(0),
    )?)
}

/// Disc ID folders are named `diskid-<discid>`: readable, and never hidden (a Disc ID
/// can start with "." and would otherwise make a dot-folder).
pub const DISC_PREFIX: &str = "diskid-";

/// `cd/diskid-<discid>` for CDs with a Disc ID; otherwise `<media>/<release>-d<N>`.
fn library_folder(job: &Job, release: Option<&Value>) -> String {
    let format = release
        .and_then(|r| {
            matching::mediums(r)
                .into_iter()
                .find(|m| Some(m.position) == job.medium)
        })
        .and_then(|m| m.format.map(str::to_string));
    let media = match format {
        None if job.not_cd => "digital",
        _ => media_dir(format.as_deref()),
    };
    match (&job.discid, media) {
        (Some(discid), "cd") => format!("cd/{DISC_PREFIX}{discid}"),
        _ => match (&job.release_id, job.medium) {
            (Some(r), Some(m)) => format!("{media}/{r}-d{m}"),
            // No release and no Disc ID (kept tags on a partial or non-CD disc): a stable
            // name from the source, so a re-run lands in the same place.
            _ => match &job.discid {
                Some(d) => format!("{media}/{DISC_PREFIX}{d}"),
                None => format!("{media}/local-{}", local_id(&job.label, job.disc_id)),
            },
        },
    }
}

fn local_id(source: &str, disc: Option<i64>) -> String {
    use sha1::{Digest, Sha1};
    let h = Sha1::digest(format!("{source}\t{}", disc.unwrap_or(0)).as_bytes());
    h.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

fn media_dir(format: Option<&str>) -> &'static str {
    let f = format.unwrap_or("CD").to_lowercase();
    if f.contains("vinyl") || f.contains("\"") {
        "vinyl"
    } else if f.contains("cassette") || f.contains("tape") {
        "tape"
    } else if f.contains("digital") {
        "digital"
    } else {
        "cd"
    }
}

fn write_disc(
    cfg: &Config,
    conn: &Connection,
    job: &Job,
    release: Option<&Value>,
    dest: &Path,
    cover_agent: &ureq::Agent,
    summary: &mut Summary,
) -> Result<()> {
    if !dest.starts_with(&cfg.library) {
        bail!("refusing to write outside the library: {}", dest.display());
    }
    std::fs::create_dir_all(dest)?;
    let mut written = Vec::new();
    for (pos, src_rel) in &job.files {
        let src = cfg.source.join(src_rel);
        let ext = crate::source::extension(&src).unwrap_or_else(|| "flac".into());
        let out = dest.join(format!("{pos:02}.{ext}"));
        if !out.exists() {
            reflink_copy::reflink(&src, &out).with_context(|| {
                format!(
                    "reflink {} → {} (library must be on the same btrfs filesystem)",
                    src.display(),
                    out.display()
                )
            })?;
        }
        written.push((*pos, src, out));
    }
    if let Some(rel) = release {
        let medium = matching::mediums(rel)
            .into_iter()
            .position(|m| Some(m.position) == job.medium);
        for (pos, _, out) in &written {
            let tags = release_tags(rel, medium, *pos, job.discid.as_deref());
            rewrite_tags(out, &tags)?;
        }
    }
    if needs_replaygain(&written)? {
        let paths: Vec<&PathBuf> = written.iter().map(|w| &w.1).collect();
        match replaygain::measure_album(&paths) {
            Ok(g) => {
                for ((_, _, out), t) in written.iter().zip(&g.tracks) {
                    let mut tags = BTreeMap::new();
                    tags.insert(
                        "REPLAYGAIN_TRACK_GAIN",
                        vec![replaygain::format_gain(t.track_gain)],
                    );
                    tags.insert(
                        "REPLAYGAIN_TRACK_PEAK",
                        vec![replaygain::format_peak(t.track_peak)],
                    );
                    tags.insert(
                        "REPLAYGAIN_ALBUM_GAIN",
                        vec![replaygain::format_gain(g.album_gain)],
                    );
                    tags.insert(
                        "REPLAYGAIN_ALBUM_PEAK",
                        vec![replaygain::format_peak(g.album_peak)],
                    );
                    tags.insert(
                        "REPLAYGAIN_REFERENCE_LOUDNESS",
                        vec![format!("{:.2} LUFS", replaygain::REFERENCE_LUFS)],
                    );
                    rewrite_tags(out, &tags)?;
                }
                summary.replaygain += 1;
                log_fix(
                    conn,
                    job,
                    "replaygain",
                    &format!("computed ReplayGain 2.0 (album {:.2} dB)", g.album_gain),
                )?;
            }
            Err(e) => {
                // A damaged rip: import it as it is (most of it plays), skip ReplayGain (an
                // album gain without every track would be wrong), and ask for a re-rip.
                eprintln!("  damaged audio in {}: {e:#}", job.label);
                summary.damaged += 1;
                if let Some(d) = job.disc_id {
                    conn.execute(
                        "INSERT INTO flag (disc_id, code, blocking, detail) VALUES (?, 'damaged_audio', 0, ?)",
                        params![d, format!("{e:#}; re-rip this disc. ReplayGain skipped.")],
                    )?;
                }
            }
        }
    }
    let flac = crate::source::extension(&written[0].2).as_deref() == Some("flac");
    if let (Some(d), true) = (job.disc_id, flac) {
        let tag = metaflac::Tag::read_from_path(&written[0].2)?;
        if tag
            .get_vorbis("GENRE")
            .is_none_or(|mut v| v.next().is_none())
        {
            conn.execute(
                "INSERT INTO flag (disc_id, code, blocking, detail) VALUES (?, 'no_genre', 0, 'no genre in the files or MusicBrainz')",
                [d],
            )?;
        }
    }
    let cover = dest.join("cover.jpg");
    if !cover.exists() {
        if fetch_cover(cover_agent, release, &cover)? || extract_embedded(&written[0].1, &cover)? {
            summary.covers += 1;
        } else {
            summary.no_cover += 1;
            if let Some(d) = job.disc_id {
                conn.execute(
                    "INSERT INTO flag (disc_id, code, blocking, detail) VALUES (?, 'no_cover', 0, 'no cover in the Cover Art Archive or the files')",
                    [d],
                )?;
            }
        }
    }
    Ok(())
}

/// Make way for a re-decided disc: forget its earlier import rows, move an earlier
/// library folder to the new location (same files, new name), and drop the old cover so
/// the new release's is fetched. Tags are rewritten by the import itself.
fn replace_earlier(
    cfg: &Config,
    conn: &Connection,
    job: &Job,
    dest: &Path,
    new_release: bool,
) -> Result<()> {
    for old in &job.replaces {
        if !old.starts_with("duplicate:") {
            let from = cfg.library.join(old);
            if !from.starts_with(&cfg.library) || !dest.starts_with(&cfg.library) {
                bail!(
                    "refusing to move outside the library: {} → {}",
                    from.display(),
                    dest.display()
                );
            }
            if from != dest && from.exists() && !dest.exists() {
                std::fs::create_dir_all(dest.parent().unwrap_or(&cfg.library))?;
                std::fs::rename(&from, dest)?;
            }
            if new_release && dest.exists() {
                for e in std::fs::read_dir(dest)? {
                    let p = e?.path();
                    if p.file_stem().is_some_and(|s| s == "cover") {
                        std::fs::remove_file(p)?;
                    }
                }
            }
        }
        conn.execute("DELETE FROM import WHERE folder = ?", [old])?;
    }
    conn.execute(
        "DELETE FROM flag WHERE disc_id = ? AND code IN ('no_cover', 'no_genre') AND resolved_at IS NULL",
        [job.disc_id],
    )?;
    Ok(())
}

fn needs_replaygain(written: &[(u32, PathBuf, PathBuf)]) -> Result<bool> {
    for (_, _, out) in written {
        if crate::source::extension(out).as_deref() != Some("flac") {
            return Ok(false); // only FLAC is decoded in process
        }
        let tag = metaflac::Tag::read_from_path(out)?;
        let has = |k: &str| tag.get_vorbis(k).is_some_and(|mut v| v.next().is_some());
        if !has("REPLAYGAIN_TRACK_GAIN") || !has("REPLAYGAIN_ALBUM_GAIN") {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Replace the given keys (case-insensitively, Vorbis-comment names) on a library file.
/// An empty list removes the key. FLAC is written with metaflac; other formats through
/// lofty, which maps the names to their own tag fields.
pub fn rewrite_tags(path: &Path, tags: &BTreeMap<&str, Vec<String>>) -> Result<()> {
    if crate::source::extension(path).as_deref() != Some("flac") {
        return rewrite_other(path, tags);
    }
    let mut tag = metaflac::Tag::read_from_path(path)?;
    let vc = tag.vorbis_comments_mut();
    let existing: Vec<String> = vc.comments.keys().cloned().collect();
    for k in existing {
        if tags.contains_key(k.to_uppercase().as_str()) {
            vc.comments.remove(&k);
        }
    }
    for (k, v) in tags {
        if !v.is_empty() {
            vc.comments.insert(k.to_string(), v.clone());
        }
    }
    tag.save()
        .with_context(|| format!("writing tags to {}", path.display()))?;
    Ok(())
}

fn rewrite_other(path: &Path, tags: &BTreeMap<&str, Vec<String>>) -> Result<()> {
    use lofty::config::WriteOptions;
    use lofty::prelude::*;
    use lofty::tag::{ItemKey, ItemValue, Tag, TagItem, TagType};
    let mut f = lofty::read_from_path(path)
        .with_context(|| format!("reading tags of {}", path.display()))?;
    if f.primary_tag_mut().is_none() {
        let t = f.primary_tag_type();
        f.insert_tag(Tag::new(t));
    }
    let tag = f.primary_tag_mut().expect("just inserted");
    for (k, vals) in tags {
        let Some(key) = ItemKey::from_key(TagType::VorbisComments, k) else {
            continue;
        };
        tag.remove_key(key);
        for v in vals {
            tag.push(TagItem::new(key, ItemValue::Text(v.clone())));
        }
    }
    f.save_to_path(path, WriteOptions::default())
        .with_context(|| format!("writing tags to {}", path.display()))?;
    Ok(())
}

/// Picard-compatible tags for one track. Managed keys with no value are written empty,
/// which removes them (stale values from the source rip must not survive).
fn release_tags(
    rel: &Value,
    medium_idx: Option<usize>,
    pos: u32,
    discid: Option<&str>,
) -> BTreeMap<&'static str, Vec<String>> {
    let mut t: BTreeMap<&'static str, Vec<String>> =
        MANAGED_TAGS.iter().map(|k| (*k, Vec::new())).collect();
    let s = |v: &Value| {
        v.as_str()
            .filter(|x| !x.is_empty())
            .map(|x| vec![x.to_string()])
            .unwrap_or_default()
    };
    let ids = |v: &Value| -> Vec<String> {
        v["artist-credit"].as_array().map_or(Vec::new(), |a| {
            a.iter()
                .filter_map(|c| c["artist"]["id"].as_str().map(str::to_string))
                .collect()
        })
    };
    let sort = |v: &Value| -> String {
        v["artist-credit"].as_array().map_or(String::new(), |a| {
            a.iter()
                .map(|c| {
                    format!(
                        "{}{}",
                        c["artist"]["sort-name"].as_str().unwrap_or(""),
                        c["joinphrase"].as_str().unwrap_or("")
                    )
                })
                .collect()
        })
    };
    let one = |x: String| if x.is_empty() { Vec::new() } else { vec![x] };
    let media = rel["media"].as_array().cloned().unwrap_or_default();
    t.insert("ALBUM", s(&rel["title"]));
    t.insert("ALBUMARTIST", one(matching::artist_credit(rel)));
    t.insert("ALBUMARTISTSORT", one(sort(rel)));
    t.insert("MUSICBRAINZ_ALBUMARTISTID", ids(rel));
    t.insert("MUSICBRAINZ_ALBUMID", s(&rel["id"]));
    t.insert("MUSICBRAINZ_RELEASEGROUPID", s(&rel["release-group"]["id"]));
    t.insert("DATE", s(&rel["date"]));
    t.insert(
        "ORIGINALDATE",
        s(&rel["release-group"]["first-release-date"]),
    );
    t.insert("RELEASECOUNTRY", s(&rel["country"]));
    t.insert("BARCODE", s(&rel["barcode"]));
    t.insert("ASIN", s(&rel["asin"]));
    t.insert(
        "RELEASESTATUS",
        rel["status"]
            .as_str()
            .map(|x| vec![x.to_lowercase()])
            .unwrap_or_default(),
    );
    t.insert(
        "RELEASETYPE",
        rel["release-group"]["primary-type"]
            .as_str()
            .map(|x| vec![x.to_lowercase()])
            .unwrap_or_default(),
    );
    t.insert("SCRIPT", s(&rel["text-representation"]["script"]));
    t.insert(
        "ORIGINALYEAR",
        rel["release-group"]["first-release-date"]
            .as_str()
            .filter(|d| d.len() >= 4)
            .map(|d| vec![d[..4].to_string()])
            .unwrap_or_default(),
    );
    if let Some(li) = rel["label-info"].as_array().and_then(|a| a.first()) {
        t.insert("LABEL", s(&li["label"]["name"]));
        t.insert("CATALOGNUMBER", s(&li["catalog-number"]));
    }
    t.insert("DISCTOTAL", vec![media.len().to_string()]);
    t.insert(
        "MUSICBRAINZ_DISCID",
        discid.map(|d| vec![d.to_string()]).unwrap_or_default(),
    );
    if let Some(m) = medium_idx.and_then(|i| media.get(i)) {
        t.insert("MEDIA", s(&m["format"]));
        t.insert(
            "DISCNUMBER",
            vec![
                m["position"]
                    .as_u64()
                    .unwrap_or(medium_idx.unwrap() as u64 + 1)
                    .to_string(),
            ],
        );
        let tracks = m["tracks"].as_array().cloned().unwrap_or_default();
        t.insert("TRACKTOTAL", vec![tracks.len().to_string()]);
        if let Some(tr) = tracks.get(pos as usize - 1) {
            let rec = &tr["recording"];
            t.insert("TITLE", s(&tr["title"]));
            t.insert("TRACKNUMBER", vec![pos.to_string()]);
            let credited = if tr["artist-credit"].is_array() {
                tr
            } else {
                rec
            };
            t.insert("ARTIST", one(matching::artist_credit(credited)));
            t.insert("ARTISTSORT", one(sort(credited)));
            t.insert(
                "ARTISTS",
                credited["artist-credit"]
                    .as_array()
                    .map_or(Vec::new(), |a| {
                        a.iter()
                            .filter_map(|c| c["artist"]["name"].as_str().map(str::to_string))
                            .collect()
                    }),
            );
            t.insert("MUSICBRAINZ_ARTISTID", ids(credited));
            t.insert("MUSICBRAINZ_RELEASETRACKID", s(&tr["id"]));
            t.insert("MUSICBRAINZ_TRACKID", s(&rec["id"]));
            t.insert(
                "ISRC",
                rec["isrcs"].as_array().map_or(Vec::new(), |a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(str::to_string))
                        .collect()
                }),
            );
            t.insert(
                "MUSICBRAINZ_WORKID",
                rec["relations"].as_array().map_or(Vec::new(), |rels| {
                    rels.iter()
                        .filter(|r| r["type"].as_str() == Some("performance"))
                        .filter_map(|r| r["work"]["id"].as_str().map(str::to_string))
                        .collect()
                }),
            );
        }
    }
    let genres = top_genres(&rel["genres"]).or_else(|| top_genres(&rel["release-group"]["genres"]));
    // Without MusicBrainz genres, keep the rip's own GENRE, if any.
    if let Some(g) = genres {
        t.insert("GENRE", g);
    }
    t
}

fn top_genres(v: &Value) -> Option<Vec<String>> {
    let mut g: Vec<(&str, u64)> = v
        .as_array()?
        .iter()
        .filter_map(|x| Some((x["name"].as_str()?, x["count"].as_u64().unwrap_or(0))))
        .collect();
    g.sort_by_key(|x| std::cmp::Reverse(x.1));
    let names: Vec<String> = g.iter().take(3).map(|x| x.0.to_string()).collect();
    (!names.is_empty()).then_some(names)
}

fn fetch_cover(agent: &ureq::Agent, release: Option<&Value>, out: &Path) -> Result<bool> {
    let Some(rel) = release else { return Ok(false) };
    let mut urls = Vec::new();
    if let Some(id) = rel["id"].as_str() {
        urls.push(format!(
            "https://coverartarchive.org/release/{id}/front-1200"
        ));
    }
    if let Some(rg) = rel["release-group"]["id"].as_str() {
        urls.push(format!(
            "https://coverartarchive.org/release-group/{rg}/front-1200"
        ));
    }
    for url in urls {
        let mut resp = match agent.get(&url).call() {
            Ok(r) => r,
            Err(e) => {
                eprintln!("  cover art: {e}");
                continue;
            }
        };
        if resp.status() == 200 {
            let bytes = resp
                .body_mut()
                .with_config()
                .limit(20 * 1024 * 1024)
                .read_to_vec()?;
            std::fs::write(out, bytes)?;
            return Ok(true);
        }
    }
    Ok(false)
}

fn extract_embedded(src: &Path, out: &Path) -> Result<bool> {
    if crate::source::extension(src).as_deref() != Some("flac") {
        return Ok(false);
    }
    let tag = metaflac::Tag::read_from_path(src)?;
    let pic = tag
        .pictures()
        .find(|p| p.picture_type == metaflac::block::PictureType::CoverFront)
        .or_else(|| tag.pictures().next());
    match pic {
        Some(p) if p.mime_type.contains("jpeg") || p.mime_type.contains("jpg") => {
            std::fs::write(out, &p.data)?;
            Ok(true)
        }
        Some(p) => {
            // Keep the format honest: write cover.<ext> next to where cover.jpg would be.
            let ext = p.mime_type.rsplit('/').next().unwrap_or("img");
            std::fs::write(out.with_extension(ext), &p.data)?;
            Ok(true)
        }
        None => Ok(false),
    }
}

fn note_duplicate(
    conn: &Connection,
    job: &Job,
    folder: &str,
    kept: &str,
    dry_run: bool,
) -> Result<()> {
    let msg = format!("same disc as {kept} (already imported to {folder}); this copy ignored");
    if dry_run {
        println!("{} → duplicate of {kept}", job.label);
        return Ok(());
    }
    log_fix(conn, job, "duplicate_disc", &msg)?;
    if let Some(d) = job.disc_id {
        conn.execute(
            "UPDATE flag SET resolved_at = datetime('now') WHERE code = 'duplicate_disc' AND resolved_at IS NULL
             AND disc_id IN (SELECT id FROM source_disc WHERE discid = (SELECT discid FROM source_disc WHERE id = ?))",
            [d],
        )?;
        // Remember that this source disc is handled, so re-runs don't revisit it.
        conn.execute(
            "INSERT INTO import (folder, plan_id, disc_id, source) VALUES (?, ?, ?, ?)",
            params![
                format!("duplicate:{}:{}", d, job.plan_id.unwrap_or(0)),
                job.plan_id,
                d,
                job.label
            ],
        )?;
    }
    Ok(())
}

fn log_fix(conn: &Connection, job: &Job, kind: &str, detail: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO autofix (disc_id, kind, detail) VALUES (?, ?, ?)",
        params![job.disc_id, kind, detail],
    )?;
    Ok(())
}

/// One-off move to the `diskid-` folder names: rename `<media>/<discid>` library folders
/// to `<media>/diskid-<discid>` and update the import records. Idempotent; the caller
/// rescans afterwards. Returns how many folders moved.
pub fn relayout(cfg: &Config, conn: &mut Connection) -> Result<usize> {
    let rows: Vec<(String, Option<String>)> = conn
        .prepare(
            "SELECT i.folder, p.discid FROM import i LEFT JOIN plan p ON p.id = i.plan_id
             WHERE i.folder NOT LIKE 'duplicate:%'",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut moved = 0;
    for (folder, _) in rows {
        let Some(new) = relayout_name(&folder) else {
            continue;
        };
        let (from, to) = (cfg.library.join(&folder), cfg.library.join(&new));
        if !from.starts_with(&cfg.library) || !to.starts_with(&cfg.library) {
            bail!("refusing to move outside the library: {folder} → {new}");
        }
        if to.exists() {
            bail!("{new} already exists; not moving {folder}");
        }
        let tx = conn.transaction()?;
        tx.execute(
            "UPDATE import SET folder = ? WHERE folder = ?",
            params![new, folder],
        )?;
        if from.exists() {
            std::fs::rename(&from, &to).with_context(|| format!("renaming {folder} → {new}"))?;
        }
        tx.commit()?;
        moved += 1;
    }
    Ok(moved)
}

/// `cd/<28-character Disc ID>` → `cd/diskid-<Disc ID>`; anything else stays.
fn relayout_name(folder: &str) -> Option<String> {
    let (media, name) = folder.split_once('/')?;
    let is_discid = name.len() == 28
        && name.ends_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    is_discid.then(|| format!("{media}/{DISC_PREFIX}{name}"))
}

#[cfg(test)]
mod relayout_tests {
    use super::relayout_name;

    #[test]
    fn only_disc_id_folders_move() {
        assert_eq!(
            relayout_name("cd/.5HXM2UHeOGDFxLVi_994rJ04.4-").as_deref(),
            Some("cd/diskid-.5HXM2UHeOGDFxLVi_994rJ04.4-")
        );
        assert_eq!(
            relayout_name("cd/diskid-.5HXM2UHeOGDFxLVi_994rJ04.4-"),
            None
        );
        assert_eq!(
            relayout_name("cd/15830285-fccf-4b01-874e-335bf102324a-d1"),
            None
        );
        assert_eq!(relayout_name("digital/local-49a6a196103620bd"), None);
    }
}
