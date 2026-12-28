//! Reading the existing rips: walk folders, read FLAC metadata, split folders into discs.
//! Source files are only ever opened for reading.

use anyhow::Result;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const AUDIO_EXTENSIONS: &[&str] = &[
    "flac", "mp3", "wav", "m4a", "aac", "ogg", "opus", "wma", "ape", "wv", "aiff", "aif",
];

pub type Tags = BTreeMap<String, Vec<String>>;

#[derive(Debug, Clone)]
pub struct SourceFile {
    pub path: PathBuf,
    pub format: String,
    pub stream: Option<Stream>,
    pub tags: Tags,
}

#[derive(Debug, Clone)]
pub struct Stream {
    pub sample_rate: u32,
    pub channels: u8,
    pub bits: u8,
    pub samples: u64,
    /// MD5 of the decoded audio, from STREAMINFO (None when the encoder left it blank).
    pub md5: Option<String>,
}

impl SourceFile {
    pub fn tag(&self, key: &str) -> Option<&str> {
        self.tags
            .get(key)
            .and_then(|v| v.first())
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
    }

    fn file_name(&self) -> &str {
        self.path.file_name().and_then(|n| n.to_str()).unwrap_or("")
    }

    /// Track number from the tag (`"03"`, `"3/12"`), else from the file name.
    pub fn track_number(&self) -> Option<u32> {
        self.tag("TRACKNUMBER").and_then(leading_int).or_else(|| {
            match name_prefix(self.file_name()) {
                Some((_, t)) => Some(t),
                None => leading_int(self.file_name()),
            }
        })
    }

    fn disc_key(&self) -> (String, String) {
        let tag = self
            .tag("DISCNUMBER")
            .and_then(leading_int)
            .map(|d| d.to_string())
            .unwrap_or_default();
        let name = name_prefix(self.file_name())
            .map(|(d, _)| d.to_string())
            .unwrap_or_default();
        (tag, name)
    }
}

fn leading_int(s: &str) -> Option<u32> {
    let digits: String = s.trim().chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// `"1-03 Title"` / `"2_07 Title"` → (disc, track).
fn name_prefix(name: &str) -> Option<(u32, u32)> {
    let d: String = name.chars().take_while(char::is_ascii_digit).collect();
    let rest = &name[d.len()..];
    let rest = rest.strip_prefix('-').or_else(|| rest.strip_prefix('_'))?;
    let t: String = rest.chars().take_while(char::is_ascii_digit).collect();
    if d.is_empty() || t.is_empty() {
        return None;
    }
    Some((d.parse().ok()?, t.parse().ok()?))
}

/// Read one file's metadata. FLAC gets stream info and tags; other formats only their
/// extension (they get flagged, not identified).
pub fn read_file(path: &Path) -> Result<SourceFile> {
    let format = extension(path).unwrap_or_default();
    let (mut stream, mut tags) = (None, Tags::new());
    if format == "flac" {
        let tag = metaflac::Tag::read_from_path(path)?;
        stream = tag.get_streaminfo().map(|s| Stream {
            sample_rate: s.sample_rate,
            channels: s.num_channels,
            bits: s.bits_per_sample,
            samples: s.total_samples,
            md5: s
                .md5
                .iter()
                .any(|&b| b != 0)
                .then(|| s.md5.iter().map(|b| format!("{b:02x}")).collect::<String>()),
        });
        if let Some(vc) = tag.vorbis_comments() {
            for (k, v) in &vc.comments {
                tags.entry(k.to_uppercase())
                    .or_default()
                    .extend(v.iter().cloned());
            }
        }
    } else if !format.is_empty() {
        // Other formats (downloads: MP3, M4A, …): tags under their Vorbis-style names and
        // an approximate length. Never used for Disc IDs (inventory flags them not_cd).
        if let Ok(f) = lofty::read_from_path(path) {
            use lofty::prelude::*;
            let props = f.properties();
            stream = props.sample_rate().map(|rate| Stream {
                sample_rate: rate,
                channels: props.channels().unwrap_or(2),
                bits: props.bit_depth().unwrap_or(16),
                samples: (props.duration().as_secs_f64() * rate as f64).round() as u64,
                md5: None,
            });
            if let Some(tag) = f.primary_tag().or(f.first_tag()) {
                for item in tag.items() {
                    let key = item.key().map_key(lofty::tag::TagType::VorbisComments);
                    if let (Some(k), Some(v)) = (key, item.value().text()) {
                        tags.entry(k.to_uppercase())
                            .or_default()
                            .push(v.to_string());
                    }
                }
            }
        }
    }
    Ok(SourceFile {
        path: path.to_path_buf(),
        format,
        stream,
        tags,
    })
}

pub fn extension(path: &Path) -> Option<String> {
    path.extension()
        .and_then(|e| e.to_str())
        .map(str::to_lowercase)
}

pub fn is_audio(path: &Path) -> bool {
    extension(path).is_some_and(|e| AUDIO_EXTENSIONS.contains(&e.as_str()))
}

/// One disc's worth of files, in track order.
#[derive(Debug)]
pub struct DiscFiles {
    pub label: Option<String>,
    pub files: Vec<SourceFile>,
    /// True when track numbers are not exactly 1..N.
    pub bad_numbering: bool,
    /// Files left out as duplicates of a file on this disc.
    pub duplicates: Vec<Duplicate>,
}

#[derive(Debug)]
pub struct Duplicate {
    pub dropped: PathBuf,
    pub kept: PathBuf,
    /// True: same audio MD5. False: same track number and exact length (a re-rip).
    pub identical: bool,
}

/// Split a folder's audio files into discs: drop duplicates (same audio MD5, or same track
/// number and exact sample count), then group by disc-number tag, then `N-NN` file-name prefix, then (when track
/// numbers still repeat) by TRACKTOTAL.
pub fn split_discs(mut files: Vec<SourceFile>) -> Vec<DiscFiles> {
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let (files, mut dups) = drop_duplicates(
        files,
        |f| f.stream.as_ref().and_then(|s| s.md5.clone()),
        true,
    );
    let (files, rerips) = drop_duplicates(
        files,
        |f| {
            Some(format!(
                "{:?}/{:?}/{:?}",
                f.disc_key(),
                f.track_number()?,
                f.stream.as_ref()?.samples
            ))
        },
        false,
    );
    dups.extend(rerips);
    let mut groups: BTreeMap<(String, String), Vec<SourceFile>> = BTreeMap::new();
    for f in files {
        groups.entry(f.disc_key()).or_default().push(f);
    }
    let mut discs = Vec::new();
    for ((tag, name), group) in groups {
        let label = Some(if tag.is_empty() { name } else { tag }).filter(|l| !l.is_empty());
        let parts = if has_repeats(&group) {
            split_by_tracktotal(group)
        } else {
            vec![group]
        };
        for part in parts {
            discs.push(order(label.clone(), part));
        }
    }
    for dup in dups {
        if let Some(d) = discs
            .iter_mut()
            .find(|d| d.files.iter().any(|f| f.path == dup.kept))
        {
            d.duplicates.push(dup);
        }
    }
    discs
}

/// Keep one file per key: the one with the most tags (ties: first path).
fn drop_duplicates(
    files: Vec<SourceFile>,
    key: impl Fn(&SourceFile) -> Option<String>,
    identical: bool,
) -> (Vec<SourceFile>, Vec<Duplicate>) {
    let mut by_key: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (i, f) in files.iter().enumerate() {
        if let Some(k) = key(f) {
            by_key.entry(k).or_default().push(i);
        }
    }
    let mut drop = std::collections::HashMap::new();
    for idx in by_key.values().filter(|v| v.len() > 1) {
        let keep = *idx
            .iter()
            .max_by_key(|&&i| (files[i].tags.len(), std::cmp::Reverse(i)))
            .unwrap();
        for &i in idx.iter().filter(|&&i| i != keep) {
            drop.insert(i, files[keep].path.clone());
        }
    }
    let mut kept = Vec::new();
    let mut dups = Vec::new();
    for (i, f) in files.into_iter().enumerate() {
        match drop.remove(&i) {
            Some(k) => dups.push(Duplicate {
                dropped: f.path,
                kept: k,
                identical,
            }),
            None => kept.push(f),
        }
    }
    (kept, dups)
}

fn has_repeats(files: &[SourceFile]) -> bool {
    let mut seen = std::collections::HashSet::new();
    files
        .iter()
        .filter_map(SourceFile::track_number)
        .any(|n| !seen.insert(n))
}

fn split_by_tracktotal(files: Vec<SourceFile>) -> Vec<Vec<SourceFile>> {
    let mut by_total: BTreeMap<String, Vec<SourceFile>> = BTreeMap::new();
    for f in files {
        let total = f
            .tag("TRACKTOTAL")
            .or_else(|| f.tag("TOTALTRACKS"))
            .unwrap_or("")
            .to_string();
        by_total.entry(total).or_default().push(f);
    }
    if by_total.len() < 2 {
        return by_total.into_values().collect();
    }
    // Keep discs in the order their first file appears in the folder.
    let mut parts: Vec<Vec<SourceFile>> = by_total.into_values().collect();
    parts.sort_by(|a, b| a[0].path.cmp(&b[0].path));
    parts
}

fn order(label: Option<String>, mut files: Vec<SourceFile>) -> DiscFiles {
    files.sort_by_key(|f| (f.track_number().unwrap_or(u32::MAX), f.path.clone()));
    let numbers: Vec<Option<u32>> = files.iter().map(SourceFile::track_number).collect();
    let expected: Vec<Option<u32>> = (1..=files.len() as u32).map(Some).collect();
    // TRACKTOTAL more than one above the file count means tracks are missing. Exactly
    // one above is left alone: enhanced CDs often count their data track.
    let total = files
        .first()
        .and_then(|f| f.tag("TRACKTOTAL"))
        .and_then(leading_int);
    let partial = total.is_some_and(|t| t as usize > files.len() + 1);
    DiscFiles {
        label,
        bad_numbering: numbers != expected || partial,
        files,
        duplicates: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str, tags: &[(&str, &str)]) -> SourceFile {
        SourceFile {
            path: PathBuf::from(format!("/x/{name}")),
            format: "flac".into(),
            stream: None,
            tags: tags
                .iter()
                .map(|(k, v)| (k.to_string(), vec![v.to_string()]))
                .collect(),
        }
    }

    #[test]
    fn parses_name_prefix() {
        assert_eq!(name_prefix("1-03 Title.flac"), Some((1, 3)));
        assert_eq!(name_prefix("0-01 - Chattahoochee.flac"), Some((0, 1)));
        assert_eq!(name_prefix("2_07 x.flac"), Some((2, 7)));
        assert_eq!(name_prefix("03 Title.flac"), None);
    }

    #[test]
    fn single_disc_in_order() {
        let d = split_discs(vec![
            file("02 b.flac", &[("TRACKNUMBER", "2")]),
            file("01 a.flac", &[("TRACKNUMBER", "1/2")]),
        ]);
        assert_eq!(d.len(), 1);
        assert!(!d[0].bad_numbering);
        assert!(d[0].files[0].path.ends_with("01 a.flac"));
    }

    #[test]
    fn splits_by_disc_tag() {
        let d = split_discs(vec![
            file("a.flac", &[("TRACKNUMBER", "1"), ("DISCNUMBER", "1/2")]),
            file("b.flac", &[("TRACKNUMBER", "1"), ("DISCNUMBER", "2/2")]),
        ]);
        assert_eq!(d.len(), 2);
        assert_eq!(d[1].label.as_deref(), Some("2"));
    }

    #[test]
    fn splits_two_discs_sharing_a_name_prefix_by_tracktotal() {
        // Sunset Boulevard: both discs named "1-NN", told apart only by TRACKTOTAL.
        let d = split_discs(vec![
            file(
                "1-01 Prologue.flac",
                &[("TRACKNUMBER", "01"), ("TRACKTOTAL", "2")],
            ),
            file(
                "1-01 Sunset Boulevard.flac",
                &[("TRACKNUMBER", "01"), ("TRACKTOTAL", "1")],
            ),
            file(
                "1-02 Lunch.flac",
                &[("TRACKNUMBER", "02"), ("TRACKTOTAL", "2")],
            ),
        ]);
        assert_eq!(d.len(), 2);
        assert!(d.iter().all(|x| !x.bad_numbering));
    }

    #[test]
    fn drops_bit_identical_duplicates() {
        let with_md5 = |mut f: SourceFile, md5: &str| {
            f.stream = Some(Stream {
                sample_rate: 44100,
                channels: 2,
                bits: 16,
                samples: 588,
                md5: Some(md5.into()),
            });
            f
        };
        let d = split_discs(vec![
            with_md5(file("1-01 a.flac", &[("TRACKNUMBER", "1")]), "aa"),
            with_md5(
                file("1-02 It's.flac", &[("TRACKNUMBER", "2"), ("TITLE", "It's")]),
                "bb",
            ),
            with_md5(file("1-02 Its.flac", &[("TRACKNUMBER", "2")]), "bb"),
        ]);
        assert_eq!(d.len(), 1);
        assert!(!d[0].bad_numbering);
        assert_eq!(d[0].duplicates.len(), 1);
        assert!(d[0].duplicates[0].dropped.ends_with("1-02 Its.flac"));
        assert!(d[0].duplicates[0].identical);
    }

    #[test]
    fn drops_rerips_of_the_same_track() {
        let with = |mut f: SourceFile, md5: &str, samples: u64| {
            f.stream = Some(Stream {
                sample_rate: 44100,
                channels: 2,
                bits: 16,
                samples,
                md5: Some(md5.into()),
            });
            f
        };
        let d = split_discs(vec![
            with(file("1-01 a.flac", &[("TRACKNUMBER", "1")]), "aa", 5880),
            with(file("1-02 b.flac", &[("TRACKNUMBER", "2")]), "bb", 588),
            with(file("1-02 b2.flac", &[("TRACKNUMBER", "2")]), "cc", 588),
        ]);
        assert_eq!(d.len(), 1);
        assert!(!d[0].bad_numbering);
        assert!(!d[0].duplicates[0].identical);
    }

    #[test]
    fn single_track_of_a_bigger_disc_is_partial() {
        let d = split_discs(vec![file(
            "01 x.flac",
            &[("TRACKNUMBER", "1"), ("TRACKTOTAL", "13")],
        )]);
        assert!(d[0].bad_numbering);
        let d = split_discs(vec![file(
            "01 x.flac",
            &[("TRACKNUMBER", "1"), ("TRACKTOTAL", "2")],
        )]);
        assert!(
            !d[0].bad_numbering,
            "one over is the enhanced-CD data track case"
        );
    }

    #[test]
    fn flags_gaps() {
        let d = split_discs(vec![file("06 x.flac", &[("TRACKNUMBER", "6")])]);
        assert!(d[0].bad_numbering);
    }
}
