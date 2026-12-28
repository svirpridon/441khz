//! `khz match`: the human escape hatch. Pin a source disc to a MusicBrainz release and
//! medium. It records a `human` plan; the next `khz import` writes (or rewrites) the disc.

use crate::config::Config;
use crate::identify;
use crate::import::RELEASE_INC;
use crate::matching::{self, Local};
use crate::mb::Mb;
use anyhow::{Result, bail};
use rusqlite::{Connection, OptionalExtension, params};

pub struct Matched {
    pub disc_id: i64,
    pub folder: String,
    pub release: String,
    pub medium: u32,
    pub media_count: usize,
    pub format: String,
    pub max_diff_ms: Option<u64>,
}

/// `disc` is a source disc number (`#12` or `12`, as `khz flags` shows it), a source
/// folder (relative to KHZ_SOURCE or absolute; `--disc` picks within a multi-disc
/// folder), or a library folder such as `cd/<discid>`.
pub fn resolve_disc(
    cfg: &Config,
    conn: &Connection,
    disc: &str,
    disc_in_folder: Option<u32>,
) -> Result<(i64, String)> {
    if let Ok(id) = disc.trim_start_matches('#').parse::<i64>()
        && let Some(folder) = conn
            .query_row("SELECT folder FROM source_disc WHERE id = ?", [id], |r| {
                r.get(0)
            })
            .optional()?
    {
        return Ok((id, folder));
    }
    let lib = cfg.library.to_string_lossy();
    let rel = disc.trim_end_matches('/');
    let rel = rel
        .strip_prefix(lib.as_ref())
        .map(|r| r.trim_start_matches('/'))
        .unwrap_or(rel);
    if let Some(found) = conn
        .query_row(
            "SELECT d.id, d.folder FROM import i JOIN source_disc d ON d.id = i.disc_id WHERE i.folder = ?",
            [rel],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
    {
        return Ok(found);
    }
    let src = cfg.source.to_string_lossy();
    let rel = rel
        .strip_prefix(src.as_ref())
        .map(|r| r.trim_start_matches('/'))
        .unwrap_or(rel);
    let discs: Vec<(i64, u32)> = conn
        .prepare(
            "SELECT id, disc_in_folder FROM source_disc WHERE folder = ? ORDER BY disc_in_folder",
        )?
        .query_map([rel], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    match (discs.len(), disc_in_folder) {
        (0, _) => bail!("no source disc, source folder or library folder called {disc}"),
        (1, None) => Ok((discs[0].0, rel.to_string())),
        (_, Some(n)) => match discs.iter().find(|d| d.1 == n) {
            Some(d) => Ok((d.0, rel.to_string())),
            None => bail!("{rel} has no disc {n} (it has {})", discs.len()),
        },
        (n, None) => bail!("{rel} holds {n} discs; pick one with --disc N"),
    }
}

/// A release MBID, bare or inside a musicbrainz.org URL.
pub fn parse_release(s: &str) -> Option<String> {
    let b = s.as_bytes();
    (0..b.len().saturating_sub(35))
        .map(|i| &s[i..i + 36])
        .find(|c| is_uuid(c))
        .map(str::to_lowercase)
}

fn is_uuid(s: &str) -> bool {
    s.len() == 36
        && s.char_indices().all(|(i, c)| {
            if [8, 13, 18, 23].contains(&i) {
                c == '-'
            } else {
                c.is_ascii_hexdigit()
            }
        })
}

pub fn run(
    cfg: &Config,
    conn: &mut Connection,
    mb: &mut Mb,
    disc: &str,
    disc_in_folder: Option<u32>,
    release: &str,
    medium: Option<u32>,
) -> Result<Matched> {
    let (disc_id, folder) = resolve_disc(cfg, conn, disc, disc_in_folder)?;
    let Some(release_id) = parse_release(release) else {
        bail!("{release} is not a MusicBrainz release ID or URL")
    };
    let Some(rel) = mb.get(conn, &format!("release/{release_id}?inc={RELEASE_INC}"))? else {
        bail!("MusicBrainz has no release {release_id}");
    };
    let (discid, album, artist): (Option<String>, Option<String>, Option<String>) = conn
        .query_row(
            "SELECT discid, album, artist FROM source_disc WHERE id = ?",
            [disc_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
    let formats: Vec<String> = conn
        .prepare("SELECT DISTINCT format FROM source_track WHERE disc_id = ?")?
        .query_map([disc_id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    if formats.iter().any(|f| f != "flac") {
        bail!(
            "{folder} has {} files; only FLAC can be tagged so far",
            formats.join("/")
        );
    }
    let local = identify::load_local(conn, disc_id, album, artist)?;
    let media = matching::mediums(&rel);
    let m = pick_medium(&media, &local, discid.as_deref(), medium)?;
    let max_diff_ms = matching::max_length_diff(&local, m);
    let out = Matched {
        disc_id,
        folder: folder.clone(),
        release: format!(
            "{} / {}",
            rel["title"].as_str().unwrap_or("?"),
            matching::artist_credit(&rel)
        ),
        medium: m.position,
        media_count: media.len(),
        format: m.format.unwrap_or("unknown format").to_string(),
        max_diff_ms,
    };

    let tx = conn.transaction()?;
    // A human decision replaces every other plan for this disc. Library folders already
    // written for it are rewritten (or moved) by the next import.
    tx.execute("DELETE FROM plan WHERE disc_id = ?", [disc_id])?;
    tx.execute(
        "INSERT INTO plan (disc_id, release_id, medium, discid, via, score) VALUES (?, ?, ?, ?, 'human', NULL)",
        params![disc_id, release_id, m.position, discid],
    )?;
    let plan = tx.last_insert_rowid();
    tx.execute(
        "INSERT INTO plan_track (plan_id, position, path) SELECT ?, position, path FROM source_track WHERE disc_id = ?",
        params![plan, disc_id],
    )?;
    // The human decided: every blocking question about this disc is answered.
    tx.execute(
        "UPDATE flag SET resolved_at = datetime('now'), resolution = 'matched'
         WHERE disc_id = ? AND resolved_at IS NULL AND blocking = 1",
        [disc_id],
    )?;
    tx.commit()?;
    Ok(out)
}

fn pick_medium<'a>(
    media: &'a [matching::Medium<'a>],
    local: &Local,
    discid: Option<&str>,
    want: Option<u32>,
) -> Result<&'a matching::Medium<'a>> {
    let n = local.lengths_ms.len();
    let describe = |m: &matching::Medium| {
        format!(
            "medium {} ({}, {} tracks)",
            m.position,
            m.format.unwrap_or("?"),
            m.tracks.len()
        )
    };
    if let Some(w) = want {
        let Some(m) = media.iter().find(|m| m.position == w) else {
            bail!(
                "the release has no medium {w}; it has {}",
                media.iter().map(&describe).collect::<Vec<_>>().join(", ")
            );
        };
        if m.tracks.len() != n {
            bail!("{} doesn't fit: the disc has {n} files", describe(m));
        }
        return Ok(m);
    }
    let fits: Vec<&matching::Medium> = media.iter().filter(|m| m.tracks.len() == n).collect();
    if let Some(m) = discid.and_then(|d| fits.iter().find(|m| m.discids.contains(&d))) {
        return Ok(m);
    }
    match fits.as_slice() {
        [m] => Ok(m),
        [] => bail!(
            "no medium has {n} tracks like the disc; the release has {}",
            media.iter().map(&describe).collect::<Vec<_>>().join(", ")
        ),
        _ => bail!(
            "several mediums have {n} tracks ({}); pick one with --medium N",
            fits.iter()
                .map(|m| describe(m))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// "Keep my tags": the human says the rip's own tags are right. Recorded as a `tags`
/// plan so identify never asks again; the disc's identify flags close as `kept_tags`.
/// An existing original-tags import is linked to the plan; otherwise the next import
/// writes it.
pub fn keep_tags(conn: &mut Connection, disc_id: i64) -> Result<()> {
    let tx = conn.transaction()?;
    tx.execute(
        "DELETE FROM plan WHERE disc_id = ? AND via != 'human'",
        [disc_id],
    )?;
    tx.execute(
        "INSERT INTO plan (disc_id, release_id, medium, discid, via, score)
         SELECT id, NULL, NULL, discid, 'tags', NULL FROM source_disc WHERE id = ?",
        [disc_id],
    )?;
    let plan = tx.last_insert_rowid();
    tx.execute(
        "INSERT INTO plan_track (plan_id, position, path) SELECT ?, position, path FROM source_track WHERE disc_id = ?",
        params![plan, disc_id],
    )?;
    tx.execute(
        "UPDATE import SET plan_id = ? WHERE disc_id = ? AND plan_id IS NULL AND folder NOT LIKE 'duplicate:%'",
        params![plan, disc_id],
    )?;
    tx.execute(
        "UPDATE flag SET resolved_at = datetime('now'), resolution = 'kept_tags'
         WHERE disc_id = ? AND resolved_at IS NULL AND blocking = 1",
        [disc_id],
    )?;
    tx.commit()?;
    Ok(())
}

/// Close one flag without acting on it.
pub fn ignore(conn: &Connection, flag_id: i64) -> Result<()> {
    conn.execute(
        "UPDATE flag SET resolved_at = datetime('now'), resolution = 'ignored' WHERE id = ? AND resolved_at IS NULL",
        [flag_id],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_ids_from_urls() {
        let id = "8d3f1d0c-3c1a-4c5e-9f0e-2b6a7c8d9e0f";
        assert_eq!(parse_release(id).as_deref(), Some(id));
        assert_eq!(
            parse_release(&format!("https://musicbrainz.org/release/{id}/discids")).as_deref(),
            Some(id)
        );
        assert_eq!(parse_release(&id.to_uppercase()).as_deref(), Some(id));
        assert_eq!(parse_release("not-a-release"), None);
    }
}
