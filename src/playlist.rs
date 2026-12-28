//! Playlists are M3U8 files (D11) at `$KHZ_LIBRARY/playlists/<user>/<name>.m3u8`, so any
//! player can read them. Paths are relative to the playlist file. Each entry also
//! carries `#KHZ-TRACK:<track id>` (our exact ID, which survives a re-split) and, for a
//! segment of a split file, VLC's `#EXTVLCOPT:start-time` / `stop-time`; other players
//! just play the whole file.

use anyhow::{Result, bail};
use std::path::{Path, PathBuf};

pub const DIR: &str = "playlists";

#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    /// Our track ID, if the line has one.
    pub id: Option<String>,
    /// The file, relative to the library root.
    pub file: String,
    pub title: String,
    pub seconds: Option<f64>,
    /// Segment bounds in seconds (VLC options), for split files.
    pub start: Option<f64>,
    pub stop: Option<f64>,
}

/// A playlist name is the file name, so: no slashes, no leading dot, not empty, not huge.
pub fn check_name(name: &str) -> Result<String> {
    let n = name.trim();
    if n.is_empty()
        || n.starts_with('.')
        || n.contains(['/', '\\', '\0'])
        || n.chars().count() > 100
    {
        bail!("a playlist name must be 1–100 characters, without slashes or a leading dot");
    }
    Ok(n.to_string())
}

pub fn user_dir(library: &Path, user: &str) -> Result<PathBuf> {
    let user = check_name(user)?;
    Ok(library.join(DIR).join(user))
}

pub fn path(library: &Path, user: &str, name: &str) -> Result<PathBuf> {
    Ok(user_dir(library, user)?.join(format!("{}.m3u8", check_name(name)?)))
}

/// Playlist files of one user, by name.
pub fn list(library: &Path, user: &str) -> Result<Vec<String>> {
    let dir = user_dir(library, user)?;
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries {
            let p = e?.path();
            if p.extension().is_some_and(|x| x == "m3u8")
                && let Some(stem) = p.file_stem()
            {
                out.push(stem.to_string_lossy().into_owned());
            }
        }
    }
    out.sort_by_key(|n| n.to_lowercase());
    Ok(out)
}

/// Users that have a playlist folder.
pub fn owners(library: &Path) -> Result<Vec<String>> {
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(library.join(DIR)) {
        for e in entries {
            let e = e?;
            if e.file_type()?.is_dir() {
                out.push(e.file_name().to_string_lossy().into_owned());
            }
        }
    }
    out.sort();
    Ok(out)
}

pub fn read(library: &Path, user: &str, name: &str) -> Result<Vec<Entry>> {
    let text = std::fs::read_to_string(path(library, user, name)?)?;
    Ok(parse(&text))
}

/// Parse M3U8 written by us or anyone else. Paths resolve against
/// `<library>/playlists/<user>/`; absolute or escaping paths are kept as written.
pub fn parse(text: &str) -> Vec<Entry> {
    let mut out = Vec::new();
    let (mut id, mut title, mut seconds, mut start, mut stop) =
        (None, String::new(), None, None, None);
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line == "#EXTM3U" {
            continue;
        }
        if let Some(v) = line.strip_prefix("#KHZ-TRACK:") {
            id = Some(v.trim().to_string());
        } else if let Some(v) = line.strip_prefix("#EXTINF:") {
            let (secs, t) = v.split_once(',').unwrap_or((v, ""));
            seconds = secs.trim().parse::<f64>().ok().filter(|s| *s >= 0.0);
            title = t.trim().to_string();
        } else if let Some(v) = line.strip_prefix("#EXTVLCOPT:start-time=") {
            start = v.trim().parse().ok();
        } else if let Some(v) = line.strip_prefix("#EXTVLCOPT:stop-time=") {
            stop = v.trim().parse().ok();
        } else if line.starts_with('#') {
            continue;
        } else {
            let file = line
                .strip_prefix("../../")
                .map(str::to_string)
                .unwrap_or_else(|| line.to_string());
            out.push(Entry {
                id: id.take(),
                file,
                title: std::mem::take(&mut title),
                seconds: seconds.take(),
                start: start.take(),
                stop: stop.take(),
            });
        }
    }
    out
}

pub fn render(entries: &[Entry]) -> String {
    let mut s = String::from("#EXTM3U\n");
    for e in entries {
        if let Some(id) = &e.id {
            s.push_str(&format!("#KHZ-TRACK:{id}\n"));
        }
        s.push_str(&format!(
            "#EXTINF:{},{}\n",
            e.seconds.map_or(-1, |x| x.round() as i64),
            e.title.replace('\n', " ")
        ));
        if let Some(t) = e.start {
            s.push_str(&format!("#EXTVLCOPT:start-time={t:.3}\n"));
        }
        if let Some(t) = e.stop {
            s.push_str(&format!("#EXTVLCOPT:stop-time={t:.3}\n"));
        }
        s.push_str(&format!("../../{}\n", e.file));
    }
    s
}

/// Write atomically (temp file + rename).
pub fn write(library: &Path, user: &str, name: &str, entries: &[Entry]) -> Result<()> {
    let p = path(library, user, name)?;
    std::fs::create_dir_all(p.parent().expect("has a parent"))?;
    let tmp = p.with_extension("m3u8.tmp");
    std::fs::write(&tmp, render(entries))?;
    std::fs::rename(&tmp, &p)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let es = vec![
            Entry {
                id: Some("cd/diskid-x/03".into()),
                file: "cd/diskid-x/03.flac".into(),
                title: "INXS - Kick".into(),
                seconds: Some(193.4),
                start: None,
                stop: None,
            },
            Entry {
                id: Some("cd/diskid-y/07.2".into()),
                file: "cd/diskid-y/07.flac".into(),
                title: "Hellfire".into(),
                seconds: Some(175.0),
                start: Some(150.0),
                stop: Some(325.0),
            },
        ];
        let text = render(&es);
        assert!(text.contains("../../cd/diskid-y/07.flac"));
        assert!(text.contains("#EXTVLCOPT:start-time=150.000"));
        let back = parse(&text);
        assert_eq!(back[0].id, es[0].id);
        assert_eq!(back[1].file, "cd/diskid-y/07.flac");
        assert_eq!(back[1].start, Some(150.0));
        assert_eq!(back[0].seconds, Some(193.0));
    }

    #[test]
    fn foreign_m3u_and_names() {
        let back =
            parse("#EXTM3U\n#EXTINF:200,Someone - Song\n../../cd/a/01.flac\nplain/path.mp3\n");
        assert_eq!(back.len(), 2);
        assert_eq!(back[0].id, None);
        assert_eq!(back[1].file, "plain/path.mp3");
        assert!(check_name("80s mix").is_ok());
        assert!(check_name("../etc").is_err());
        assert!(check_name(".hidden").is_err());
        assert!(check_name("  ").is_err());
    }
}
