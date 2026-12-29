//! The DJ: picks what plays next on a station. Pure: the web layer loads the songs,
//! ratings and recent plays; this decides.
//!
//! A station is an ordered list of collections, each with a share of the picks. A song
//! counts in the highest collection it's in. Ratings (already resolved station →
//! collection → general by the caller) tune it: 👎 mutes the song, 👍 moves it up one
//! collection, or doubles its chance when there's nothing above. Within a collection
//! every song that passes the repeat rules is equally likely.
//!
//! Repeat rules: not the same artist within 6 songs, album within 10, song within 100
//! (covers count: same work, else same title). Each is capped at half the station's
//! variety, so a small station still plays; if nothing passes, they halve until
//! something does.

use std::collections::{HashMap, HashSet};

/// Repeat rules: how many recent plays to keep clear of.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Spacing {
    pub artist: usize,
    pub album: usize,
    pub song: usize,
}

pub const SPACING: Spacing = Spacing {
    artist: 6,
    album: 10,
    song: 100,
};

/// A playable track as the DJ sees it.
#[derive(Clone, Debug)]
pub struct Candidate {
    pub track: String,
    /// Rating subject: the same recording on two albums is one song to the DJ.
    pub subject: String,
    pub artist: String,
    pub album: String,
    /// Work ID, else the title: covers and versions share it.
    pub work: Option<String>,
    pub title: String,
    /// Positions (0 = top) of the station's collections this track is in.
    pub tiers: Vec<usize>,
    /// Resolved rating at this station: -1, 0, 1.
    pub rating: i64,
}

/// Something played recently (newest last), for spacing.
#[derive(Clone, Debug, Default)]
pub struct Played {
    pub artist: String,
    pub album: String,
    pub song: String,
}

#[derive(Clone, Debug)]
struct Song {
    track: String,
    played: Played,
    weight: u32,
}

/// A station's songs sorted into collections, ready to pick from.
pub struct Station {
    shares: Vec<u32>,
    tiers: Vec<Vec<Song>>,
    spacing: Spacing,
}

/// "Halve down the list": 2 → 67/33, 3 → 57/29/14.
pub fn default_shares(n: usize) -> Vec<u32> {
    let n = n.min(16);
    let total: u32 = (0..n).map(|i| 1 << (n - 1 - i)).sum();
    (0..n)
        .map(|i| (((1u32 << (n - 1 - i)) * 100) as f64 / total as f64).round() as u32)
        .collect()
}

/// Lower case, letters and digits only, words single-spaced; "The" and anything in
/// brackets (live, remastered, feat.) dropped.
fn norm(s: &str) -> String {
    let mut out = String::new();
    let mut depth = 0usize;
    for c in s.chars() {
        match c {
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.saturating_sub(1),
            _ if depth > 0 => {}
            c if c.is_alphanumeric() => out.extend(c.to_lowercase()),
            '&' => out.push_str(" and "),
            _ => out.push(' '),
        }
    }
    let words: Vec<&str> = out.split_whitespace().collect();
    let words = match words.first() {
        Some(&"the") if words.len() > 1 => &words[1..],
        _ => &words[..],
    };
    words.join(" ")
}

/// The key that makes two tracks "the same song": the work, else the title.
pub fn song_key(work: Option<&str>, title: &str) -> String {
    match work.filter(|w| !w.is_empty()) {
        Some(w) => format!("work:{w}"),
        None => format!("title:{}", norm(title)),
    }
}

pub fn artist_key(artist: &str) -> String {
    norm(artist)
}

impl Station {
    /// `shares[i]` is collection i's share; `candidates` may repeat a song across
    /// collections and albums.
    pub fn new(shares: &[u32], candidates: Vec<Candidate>) -> Station {
        let n = shares.len();
        // One entry per subject: the copy in the highest collection wins.
        let mut best: HashMap<String, (usize, Candidate)> = HashMap::new();
        for c in candidates {
            let Some(&tier) = c.tiers.iter().filter(|&&t| t < n).min() else {
                continue;
            };
            match best.get(&c.subject) {
                Some((t, _)) if *t <= tier => {}
                _ => {
                    best.insert(c.subject.clone(), (tier, c));
                }
            }
        }
        let mut tiers: Vec<Vec<Song>> = vec![Vec::new(); n];
        let mut entries: Vec<(usize, Candidate)> = best.into_values().collect();
        entries.sort_by(|a, b| a.1.track.cmp(&b.1.track)); // deterministic for tests
        for (tier, c) in entries {
            if c.rating < 0 {
                continue;
            }
            let (tier, weight) = match (c.rating > 0, tier) {
                (true, 0) => (0, 2),
                (true, t) => (t - 1, 1),
                (false, t) => (t, 1),
            };
            tiers[tier].push(Song {
                played: Played {
                    artist: artist_key(&c.artist),
                    album: c.album,
                    song: song_key(c.work.as_deref(), &c.title),
                },
                track: c.track,
                weight,
            });
        }
        let all = || tiers.iter().flatten();
        let variety = |f: fn(&Song) -> &str| all().map(f).collect::<HashSet<_>>().len() / 2;
        let spacing = Spacing {
            artist: SPACING.artist.min(variety(|s| &s.played.artist)),
            album: SPACING.album.min(variety(|s| &s.played.album)),
            song: SPACING.song.min(variety(|s| &s.played.song)),
        };
        Station {
            shares: shares.to_vec(),
            tiers,
            spacing,
        }
    }

    /// How many songs it can play.
    pub fn songs(&self) -> usize {
        self.tiers.iter().map(Vec::len).sum()
    }

    #[cfg(test)]
    pub fn spacing(&self) -> Spacing {
        self.spacing
    }

    /// The next `n` tracks after `recent` (newest last).
    pub fn pick(&self, recent: &[Played], n: usize, rng: &mut Rng) -> Vec<String> {
        let mut history: Vec<Played> = recent.to_vec();
        let mut out = Vec::new();
        for _ in 0..n {
            let Some(song) = self.pick_one(&history, rng) else {
                break;
            };
            out.push(song.track.clone());
            history.push(song.played.clone());
        }
        out
    }

    fn pick_one(&self, history: &[Played], rng: &mut Rng) -> Option<&Song> {
        // Collections with songs, by share; the chosen one first, then the rest in order.
        let live: Vec<usize> = (0..self.tiers.len())
            .filter(|&i| !self.tiers[i].is_empty())
            .collect();
        if live.is_empty() {
            return None;
        }
        let weights: Vec<u64> = live.iter().map(|&i| self.shares[i].max(1) as u64).collect();
        let first = live[rng.weighted(&weights)];
        let order: Vec<usize> = std::iter::once(first)
            .chain(live.iter().copied().filter(|&i| i != first))
            .collect();
        let mut spacing = self.spacing;
        loop {
            let clear = Clear::new(history, spacing);
            for &tier in &order {
                let ok: Vec<&Song> = self.tiers[tier]
                    .iter()
                    .filter(|s| clear.allows(&s.played))
                    .collect();
                if !ok.is_empty() {
                    let w: Vec<u64> = ok.iter().map(|s| s.weight as u64).collect();
                    return Some(ok[rng.weighted(&w)]);
                }
            }
            if spacing
                == (Spacing {
                    artist: 0,
                    album: 0,
                    song: 0,
                })
            {
                return None;
            }
            spacing = Spacing {
                artist: spacing.artist / 2,
                album: spacing.album / 2,
                song: spacing.song / 2,
            };
        }
    }
}

/// What the last few plays rule out.
struct Clear<'a> {
    artists: HashSet<&'a str>,
    albums: HashSet<&'a str>,
    songs: HashSet<&'a str>,
}

impl<'a> Clear<'a> {
    fn new(history: &'a [Played], s: Spacing) -> Self {
        let last = |n: usize| history.iter().rev().take(n);
        Clear {
            artists: last(s.artist)
                .map(|p| p.artist.as_str())
                .filter(|a| !a.is_empty())
                .collect(),
            albums: last(s.album).map(|p| p.album.as_str()).collect(),
            songs: last(s.song).map(|p| p.song.as_str()).collect(),
        }
    }

    fn allows(&self, p: &Played) -> bool {
        !self.artists.contains(p.artist.as_str())
            && !self.albums.contains(p.album.as_str())
            && !self.songs.contains(p.song.as_str())
    }
}

/// splitmix64: plenty for shuffling songs, and seedable for tests.
pub struct Rng(u64);

impl Rng {
    #[cfg(test)]
    pub fn seeded(seed: u64) -> Self {
        Rng(seed)
    }

    pub fn new() -> Self {
        use std::io::Read;
        let mut b = [0u8; 8];
        let seed = std::fs::File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(&mut b))
            .map(|_| u64::from_le_bytes(b))
            .unwrap_or_else(|_| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_nanos() as u64)
            });
        Rng(seed)
    }

    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// An index into `weights`, each chosen in proportion to its weight.
    fn weighted(&mut self, weights: &[u64]) -> usize {
        let total: u64 = weights.iter().sum();
        if total == 0 {
            return 0;
        }
        let mut r = self.next() % total;
        for (i, &w) in weights.iter().enumerate() {
            if r < w {
                return i;
            }
            r -= w;
        }
        weights.len() - 1
    }
}

impl Default for Rng {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(track: &str, artist: &str, album: &str, title: &str, tiers: &[usize]) -> Candidate {
        Candidate {
            track: track.into(),
            subject: format!("rec:{track}"),
            artist: artist.into(),
            album: album.into(),
            work: None,
            title: title.into(),
            tiers: tiers.to_vec(),
            rating: 0,
        }
    }

    /// `artists` artists × `albums` albums each × `songs` songs each, all in `tier`.
    fn pool(
        prefix: &str,
        artists: usize,
        albums: usize,
        songs: usize,
        tier: usize,
    ) -> Vec<Candidate> {
        let mut v = Vec::new();
        for a in 0..artists {
            for b in 0..albums {
                for s in 0..songs {
                    v.push(song(
                        &format!("{prefix}{a}-{b}-{s}"),
                        &format!("{prefix} artist {a}"),
                        &format!("{prefix}{a}-{b}"),
                        &format!("{prefix} song {a} {b} {s}"),
                        &[tier],
                    ));
                }
            }
        }
        v
    }

    fn tier_of(t: &str) -> char {
        t.chars().next().unwrap()
    }

    #[test]
    fn shares_halve_down_the_list() {
        assert_eq!(default_shares(1), vec![100]);
        assert_eq!(default_shares(2), vec![67, 33]);
        assert_eq!(default_shares(3), vec![57, 29, 14]);
    }

    #[test]
    fn names_compare_loosely() {
        assert_eq!(artist_key("The Beatles"), artist_key("beatles"));
        assert_eq!(
            artist_key("Simon & Garfunkel"),
            artist_key("Simon and Garfunkel")
        );
        assert_eq!(
            song_key(None, "Bohemian Rhapsody (Remastered 2011)"),
            song_key(None, "bohemian rhapsody")
        );
        assert_eq!(song_key(Some("w1"), "A"), song_key(Some("w1"), "B"));
        assert_ne!(song_key(Some(""), "A"), song_key(None, "B"));
        assert_eq!(artist_key("The"), "the");
    }

    #[test]
    fn plays_follow_the_shares() {
        let mut c = pool("a", 20, 3, 5, 0);
        c.extend(pool("b", 20, 3, 5, 1));
        let st = Station::new(&[75, 25], c);
        let picks = st.pick(&[], 2000, &mut Rng::seeded(1));
        let top = picks.iter().filter(|t| tier_of(t) == 'a').count();
        assert!(
            (1400..1600).contains(&top),
            "top collection got {top} of 2000"
        );
    }

    #[test]
    fn a_song_counts_in_its_highest_collection_once() {
        let mut c = pool("a", 10, 1, 3, 1);
        // The same recording on another album, in the top collection too.
        let mut dup = c[0].clone();
        dup.track = "b-dup".into();
        dup.tiers = vec![0, 1];
        c.push(dup);
        let st = Station::new(&[50, 50], c);
        assert_eq!(st.songs(), 30);
        assert_eq!(st.tiers[0].len(), 1);
        assert_eq!(st.tiers[0][0].track, "b-dup");
    }

    #[test]
    fn ratings_mute_promote_and_double() {
        let mut c = pool("a", 10, 1, 2, 0);
        c.extend(pool("b", 10, 1, 2, 1));
        c[0].rating = -1; // muted
        c[1].rating = 1; // top already: twice as likely
        c[20].rating = 1; // moves up into the top collection
        let st = Station::new(&[50, 50], c);
        assert_eq!(st.songs(), 39);
        assert_eq!(st.tiers[0].len(), 20);
        assert!(st.tiers[0].iter().any(|s| s.track == "b0-0-0"));
        assert_eq!(
            st.tiers[0]
                .iter()
                .find(|s| s.track == "a0-0-1")
                .unwrap()
                .weight,
            2
        );
        let picks = st.pick(&[], 500, &mut Rng::seeded(2));
        assert!(!picks.iter().any(|t| t == "a0-0-0"));
    }

    #[test]
    fn repeats_are_spaced() {
        let st = Station::new(&[100], pool("a", 30, 4, 10, 0));
        assert_eq!(st.spacing(), SPACING);
        let picks = st.pick(&[], 300, &mut Rng::seeded(3));
        let played: Vec<&Song> = picks
            .iter()
            .map(|t| st.tiers[0].iter().find(|s| &s.track == t).unwrap())
            .collect();
        for (i, s) in played.iter().enumerate() {
            let before = &played[i.saturating_sub(SPACING.artist)..i];
            assert!(
                before.iter().all(|p| p.played.artist != s.played.artist),
                "artist at {i}"
            );
            let before = &played[i.saturating_sub(SPACING.album)..i];
            assert!(
                before.iter().all(|p| p.played.album != s.played.album),
                "album at {i}"
            );
            let before = &played[i.saturating_sub(SPACING.song)..i];
            assert!(
                before.iter().all(|p| p.played.song != s.played.song),
                "song at {i}"
            );
        }
    }

    #[test]
    fn covers_are_the_same_song() {
        let mut c = pool("a", 4, 2, 1, 0);
        for x in &mut c {
            x.title = "Hallelujah".into();
        }
        c.extend(pool("b", 20, 2, 2, 0));
        let st = Station::new(&[100], c);
        let picks = st.pick(&[], 30, &mut Rng::seeded(4));
        let halle = picks.iter().filter(|t| tier_of(t) == 'a').count();
        assert!(halle <= 1, "{picks:?}");
    }

    #[test]
    fn recent_plays_elsewhere_count() {
        let st = Station::new(&[100], pool("a", 10, 1, 3, 0));
        let recent = vec![Played {
            artist: artist_key("a artist 0"),
            album: "x".into(),
            song: "y".into(),
        }];
        for seed in 0..20 {
            let first = &st.pick(&recent, 1, &mut Rng::seeded(seed))[0];
            assert!(!first.starts_with("a0-"));
        }
    }

    #[test]
    fn one_artist_still_plays_and_the_queue_never_runs_dry() {
        let st = Station::new(&[100], pool("a", 1, 2, 3, 0));
        assert_eq!(st.spacing().artist, 0);
        let picks = st.pick(&[], 10, &mut Rng::seeded(5));
        assert_eq!(picks.len(), 10);
        for w in picks.windows(2) {
            assert_ne!(w[0], w[1]);
        }
        let tiny = Station::new(&[100], pool("a", 1, 1, 1, 0));
        assert_eq!(tiny.pick(&[], 3, &mut Rng::seeded(6)).len(), 3);
        assert!(
            Station::new(&[100], vec![])
                .pick(&[], 3, &mut Rng::seeded(7))
                .is_empty()
        );
    }

    #[test]
    fn an_empty_collection_gives_its_share_away() {
        let st = Station::new(&[90, 10], pool("b", 10, 2, 2, 1));
        assert_eq!(st.pick(&[], 10, &mut Rng::seeded(8)).len(), 10);
    }
}
