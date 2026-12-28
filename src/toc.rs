//! CD tables of contents and MusicBrainz Disc IDs.
//!
//! Offsets are in CD sectors (1/75 s, 588 stereo samples at 44.1 kHz) and include the
//! standard 150-sector lead-in, matching what libdiscid and MusicBrainz use.

use base64::{Engine, engine::general_purpose::STANDARD};
use sha1::{Digest, Sha1};

pub const SAMPLES_PER_SECTOR: u64 = 588;
pub const LEAD_IN: u32 = 150;
/// Gap between the audio session and a data session on enhanced CDs.
const DATA_SESSION_GAP: u32 = 11_400;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toc {
    pub first: u8,
    pub last: u8,
    /// Start offset of each audio track, in sectors.
    pub offsets: Vec<u32>,
    /// End of the last audio track, in sectors.
    pub leadout: u32,
}

#[derive(Debug, PartialEq, Eq)]
pub enum TocError {
    Empty,
    TooManyTracks(usize),
    /// Track (1-based) whose sample count is not a whole number of sectors.
    Unaligned(usize),
}

impl std::fmt::Display for TocError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TocError::Empty => write!(f, "no tracks"),
            TocError::TooManyTracks(n) => write!(f, "{n} tracks (a CD holds at most 99)"),
            TocError::Unaligned(t) => write!(f, "track {t} is not a whole number of sectors"),
        }
    }
}

impl Toc {
    /// Rebuild a TOC from per-track sample counts of a rip that followed the CD's track
    /// boundaries (track 1 assumed to start at the standard lead-in).
    pub fn from_sample_counts(samples: &[u64]) -> Result<Toc, TocError> {
        if samples.is_empty() {
            return Err(TocError::Empty);
        }
        if samples.len() > 99 {
            return Err(TocError::TooManyTracks(samples.len()));
        }
        let mut offsets = Vec::with_capacity(samples.len());
        let mut pos = LEAD_IN;
        for (i, &s) in samples.iter().enumerate() {
            if s % SAMPLES_PER_SECTOR != 0 {
                return Err(TocError::Unaligned(i + 1));
            }
            offsets.push(pos);
            pos += (s / SAMPLES_PER_SECTOR) as u32;
        }
        Ok(Toc {
            first: 1,
            last: samples.len() as u8,
            offsets,
            leadout: pos,
        })
    }

    /// Parse a `CDTOC` tag as written by fre:ac / foobar2000:
    /// `<ntracks>+<offset>...+<leadout>` in hex, with data tracks prefixed by `X`.
    pub fn from_cdtoc(tag: &str) -> Option<Toc> {
        let mut parts = tag.trim().split('+');
        let n = usize::from_str_radix(parts.next()?, 16).ok()?;
        let rest: Vec<&str> = parts.collect();
        if n == 0 || n > 99 || rest.len() < n + 1 {
            return None;
        }
        let mut audio = Vec::new();
        let mut first_data = None;
        for p in &rest[..n] {
            if let Some(hex) = p.strip_prefix('X') {
                first_data.get_or_insert(u32::from_str_radix(hex, 16).ok()?);
            } else if first_data.is_none() {
                audio.push(u32::from_str_radix(p, 16).ok()?);
            } else {
                return None; // audio after a data track: not a layout we understand
            }
        }
        if audio.is_empty() {
            return None;
        }
        let leadout = match first_data {
            Some(d) => d.checked_sub(DATA_SESSION_GAP)?,
            None => u32::from_str_radix(rest[n], 16).ok()?,
        };
        if leadout <= *audio.last()? {
            return None;
        }
        Some(Toc {
            first: 1,
            last: audio.len() as u8,
            offsets: audio,
            leadout,
        })
    }

    /// MusicBrainz Disc ID (SHA-1 over the TOC, MusicBrainz's base64 variant).
    pub fn discid(&self) -> String {
        let mut s = format!("{:02X}{:02X}{:08X}", self.first, self.last, self.leadout);
        for i in 0..99 {
            s.push_str(&format!(
                "{:08X}",
                self.offsets.get(i).copied().unwrap_or(0)
            ));
        }
        STANDARD
            .encode(Sha1::digest(s.as_bytes()))
            .replace('+', ".")
            .replace('/', "_")
            .replace('=', "-")
    }

    /// The `toc` parameter for MusicBrainz's discid lookup (enables fuzzy matching).
    pub fn mb_toc_param(&self) -> String {
        let mut v = vec![self.first as u32, self.last as u32, self.leadout];
        v.extend(&self.offsets);
        v.iter().map(u32::to_string).collect::<Vec<_>>().join("+")
    }

    pub fn track_count(&self) -> usize {
        self.offsets.len()
    }

    /// Length of each track in sectors.
    #[cfg(test)]
    pub fn track_sectors(&self) -> Vec<u32> {
        let mut ends: Vec<u32> = self.offsets[1..].to_vec();
        ends.push(self.leadout);
        self.offsets.iter().zip(ends).map(|(s, e)| e - s).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn from_param(p: &str) -> Toc {
        let v: Vec<u32> = p.split('+').map(|x| x.parse().unwrap()).collect();
        Toc {
            first: v[0] as u8,
            last: v[1] as u8,
            leadout: v[2],
            offsets: v[3..].to_vec(),
        }
    }

    // Disc IDs that MusicBrainz matched exactly in the Phase 0 sample.
    #[test]
    fn discid_matches_musicbrainz() {
        let cases = [
            (
                "1+9+152365+150+17459+35501+53293+68655+80347+98858+115890+135338",
                "QPdXHZP4JYAkLvKa3aunySD9VU8-",
            ),
            (
                "1+12+179738+150+10723+27248+50915+64838+76258+92565+106828+120803+135648+150195+163975",
                "3Sk7gk0wppxHdMjRdMl5KIvCtww-",
            ),
            (
                "1+11+187067+150+17002+32235+49575+67702+87309+103430+119517+139975+154495+173589",
                "wzl1.enZDjPhZ.QiDp4q5J4_QVE-",
            ),
        ];
        for (param, id) in cases {
            let toc = from_param(param);
            assert_eq!(toc.discid(), id);
            assert_eq!(toc.mb_toc_param(), param);
        }
    }

    #[test]
    fn rebuilds_from_sample_counts() {
        let toc = from_param("1+9+152365+150+17459+35501+53293+68655+80347+98858+115890+135338");
        let samples: Vec<u64> = toc
            .track_sectors()
            .iter()
            .map(|&s| s as u64 * SAMPLES_PER_SECTOR)
            .collect();
        assert_eq!(Toc::from_sample_counts(&samples).unwrap(), toc);
    }

    #[test]
    fn rejects_unaligned_and_empty() {
        assert_eq!(
            Toc::from_sample_counts(&[588 * 10, 1000]),
            Err(TocError::Unaligned(2))
        );
        assert_eq!(Toc::from_sample_counts(&[]), Err(TocError::Empty));
    }

    #[test]
    fn parses_cdtoc_tag() {
        // Alan Jackson, "A Lot About Livin'": track 1 is 6525624 samples = 11098 sectors.
        let toc = Toc::from_cdtoc("A+96+2BF0+563E+93F8+CD53+10AC5+13DE7+171F6+1A403+1E811+22824")
            .unwrap();
        assert_eq!(toc.track_count(), 10);
        assert_eq!(toc.offsets[0], 150);
        assert_eq!(toc.track_sectors()[0], 11098);
        assert_eq!(toc.leadout, 0x22824);
    }

    #[test]
    fn cdtoc_with_data_track_uses_session_gap() {
        let toc = Toc::from_cdtoc("3+96+1000+X5000+6000").unwrap();
        assert_eq!(toc.track_count(), 2);
        assert_eq!(toc.leadout, 0x5000 - DATA_SESSION_GAP);
    }

    #[test]
    fn cdtoc_rejects_garbage() {
        assert!(Toc::from_cdtoc("").is_none());
        assert!(Toc::from_cdtoc("2+96").is_none());
        assert!(Toc::from_cdtoc("zz+1+2").is_none());
    }
}
