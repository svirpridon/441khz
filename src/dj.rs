//! The DJ: picks what plays next on a station. Pure: the web layer loads the songs,
//! ratings and recent plays; this decides.
//!
//! A station is a set of collections, all their songs in one pool, each song once.
//! Ratings (already resolved station → collection → general by the caller) decide how
//! often a song comes up: 👎 never, 👍 `LIKED` times as often as an unrated one. Which
//! collection a song is from, and in what order they were added, doesn't matter.
//!
//! Repeat rules: not the same artist within 6 songs, album within 10, song within 100
//! (covers count: same work, else same title). Each is capped at half the station's
//! variety, so a small station still plays; if nothing passes, they halve until
//! something does.

use std::collections::HashSet;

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

/// How much likelier a 👍 song is than an unrated one.
const LIKED: u64 = 3;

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
    weight: u64,
}

/// A station's songs, ready to pick from.
pub struct Station {
    songs: Vec<Song>,
    spacing: Spacing,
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
    /// `candidates` may repeat a song (the same recording on several albums).
    pub fn new(mut candidates: Vec<Candidate>) -> Station {
        candidates.sort_by(|a, b| a.track.cmp(&b.track)); // deterministic for tests
        let mut seen: HashSet<String> = HashSet::new();
        let songs: Vec<Song> = candidates
            .into_iter()
            .filter(|c| c.rating >= 0 && seen.insert(c.subject.clone()))
            .map(|c| Song {
                weight: if c.rating > 0 { LIKED } else { 1 },
                played: Played {
                    artist: artist_key(&c.artist),
                    album: c.album,
                    song: song_key(c.work.as_deref(), &c.title),
                },
                track: c.track,
            })
            .collect();
        let variety = |f: fn(&Song) -> &str| songs.iter().map(f).collect::<HashSet<_>>().len() / 2;
        let spacing = Spacing {
            artist: SPACING.artist.min(variety(|s| &s.played.artist)),
            album: SPACING.album.min(variety(|s| &s.played.album)),
            song: SPACING.song.min(variety(|s| &s.played.song)),
        };
        Station { songs, spacing }
    }

    /// How many songs it can play.
    pub fn songs(&self) -> usize {
        self.songs.len()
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
        let mut spacing = self.spacing;
        loop {
            let clear = Clear::new(history, spacing);
            let ok: Vec<&Song> = self
                .songs
                .iter()
                .filter(|s| clear.allows(&s.played))
                .collect();
            if !ok.is_empty() {
                let w: Vec<u64> = ok.iter().map(|s| s.weight).collect();
                return Some(ok[rng.weighted(&w)]);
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

// ---------- a representative sample of albums (the cover strips on cards) ----------

/// An album a card's cover strip could show.
#[derive(Clone, Debug)]
pub struct SampleAlbum {
    pub key: String,
    /// What the strip shows: the cover's URL.
    pub cover: String,
    pub artist: String,
    pub year: Option<i32>,
    /// 1 as is, 2 when the listener likes songs on it, 0 to leave it out.
    pub weight: u64,
}

/// Up to `n` covers that show what a station plays, picked the way the DJ picks songs: an
/// album by weight; no artist twice until every artist has had a turn, never an album
/// twice, and a different decade from the last pick when there's one to choose.
pub fn sample_albums(albums: Vec<SampleAlbum>, n: usize, rng: &mut Rng) -> Vec<String> {
    let mut pool: Vec<SampleAlbum> = albums.into_iter().filter(|a| a.weight > 0).collect();
    pool.sort_by(|a, b| a.key.cmp(&b.key));
    pool.dedup_by(|a, b| a.key == b.key); // in several of the collections
    let decade = |a: &SampleAlbum| a.year.map(|y| y / 10);
    let mut used: HashSet<String> = HashSet::new();
    let mut last: Option<i32> = None;
    let mut out = Vec::new();
    while out.len() < n && !pool.is_empty() {
        let fresh =
            |a: &SampleAlbum, used: &HashSet<String>| !used.contains(&artist_key(&a.artist));
        // Every artist left has had a turn: start a new round.
        if !pool.iter().any(|a| fresh(a, &used)) {
            used.clear();
        }
        let ok: Vec<usize> = (0..pool.len())
            .filter(|&i| fresh(&pool[i], &used))
            .collect();
        let other_era: Vec<usize> = ok
            .iter()
            .copied()
            .filter(|&i| last.is_none() || decade(&pool[i]) != last)
            .collect();
        let from = if other_era.is_empty() { ok } else { other_era };
        let w: Vec<u64> = from.iter().map(|&i| pool[i].weight).collect();
        let a = pool.swap_remove(from[rng.weighted(&w)]);
        used.insert(artist_key(&a.artist));
        last = decade(&a);
        out.push(a.cover);
    }
    out
}

/// Covers in the order given (a playlist's albums by first appearance), skipping an
/// artist already shown until every artist has had a turn; each album once.
pub fn spaced_in_order(albums: &[(String, String, String)], n: usize) -> Vec<String> {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut left: Vec<&(String, String, String)> = albums
        .iter()
        .filter(|(key, _, _)| seen.insert(key.as_str()))
        .collect();
    let mut out = Vec::new();
    while out.len() < n && !left.is_empty() {
        let mut used: HashSet<String> = HashSet::new();
        let mut later = Vec::new();
        for a in left {
            if out.len() < n && used.insert(artist_key(&a.1)) {
                out.push(a.2.clone());
            } else {
                later.push(a);
            }
        }
        left = later;
    }
    out
}

/// Up to `n` covers spread evenly over albums in alphabetical order (the caller's sort
/// key: artist, then album), always both ends, so a strip spans the collection from A to
/// Z. With at least `n` artists, one album per artist (its first); otherwise every album
/// counts, each once. `albums`: (sort key, artist, album key, cover).
pub fn spread_albums(albums: &[(String, String, String, String)], n: usize) -> Vec<String> {
    let mut v: Vec<&(String, String, String, String)> = albums.iter().collect();
    v.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.cmp(&b.2)));
    v.dedup_by(|a, b| a.2 == b.2);
    let artists: HashSet<String> = v.iter().map(|a| artist_key(&a.1)).collect();
    if artists.len() >= n {
        let mut seen = HashSet::new();
        v.retain(|a| seen.insert(artist_key(&a.1)));
    }
    if v.len() <= n {
        return v.into_iter().map(|a| a.3.clone()).collect();
    }
    if n == 1 {
        return vec![v[0].3.clone()];
    }
    (0..n)
        .map(|i| v[(i * (v.len() - 1) + (n - 1) / 2) / (n - 1)].3.clone())
        .collect()
}

/// A seed that stays the same all day for one card, and changes the next day.
pub fn daily_seed(what: &str) -> u64 {
    let day = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() / 86_400);
    // FNV-1a: stable across runs and builds, unlike the std hasher.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in what.bytes().chain(day.to_le_bytes()) {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// splitmix64: plenty for shuffling songs, and seedable for tests and daily samples.
pub struct Rng(u64);

impl Rng {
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

    fn song(track: &str, artist: &str, album: &str, title: &str) -> Candidate {
        Candidate {
            track: track.into(),
            subject: format!("rec:{track}"),
            artist: artist.into(),
            album: album.into(),
            work: None,
            title: title.into(),
            rating: 0,
        }
    }

    /// `artists` artists × `albums` albums each × `songs` songs each.
    fn pool(prefix: &str, artists: usize, albums: usize, songs: usize) -> Vec<Candidate> {
        let mut v = Vec::new();
        for a in 0..artists {
            for b in 0..albums {
                for s in 0..songs {
                    v.push(song(
                        &format!("{prefix}{a}-{b}-{s}"),
                        &format!("{prefix} artist {a}"),
                        &format!("{prefix}{a}-{b}"),
                        &format!("{prefix} song {a} {b} {s}"),
                    ));
                }
            }
        }
        v
    }

    fn album(key: &str, artist: &str, year: i32, weight: u64) -> SampleAlbum {
        SampleAlbum {
            key: key.into(),
            cover: format!("c/{key}"),
            artist: artist.into(),
            year: Some(year),
            weight,
        }
    }

    #[test]
    fn samples_space_artists_and_skip_muted() {
        let mut v = Vec::new();
        for a in 0..4 {
            for b in 0..3 {
                v.push(album(
                    &format!("{a}-{b}"),
                    &format!("Artist {a}"),
                    1970 + b * 10,
                    1,
                ));
            }
        }
        v.push(album("muted", "Artist 9", 1990, 0));
        let picks = sample_albums(v, 12, &mut Rng::seeded(3));
        assert_eq!(picks.len(), 12, "every album but the muted one");
        assert!(!picks.contains(&"c/muted".to_string()));
        // The first four are four different artists.
        let first: HashSet<char> = picks[..4]
            .iter()
            .map(|c| c.chars().nth(2).unwrap())
            .collect();
        assert_eq!(first.len(), 4, "{picks:?}");
        let unique: HashSet<&String> = picks.iter().collect();
        assert_eq!(unique.len(), picks.len(), "no album twice");
    }

    #[test]
    fn samples_alternate_decades_and_are_stable() {
        let v: Vec<SampleAlbum> = (0..10)
            .map(|i| {
                album(
                    &format!("{i}"),
                    &format!("Ar{i}"),
                    if i % 2 == 0 { 1975 } else { 1995 },
                    1,
                )
            })
            .collect();
        let a = sample_albums(v.clone(), 6, &mut Rng::seeded(5));
        let b = sample_albums(v.clone(), 6, &mut Rng::seeded(5));
        assert_eq!(a, b);
        let decade = |c: &String| c[2..].parse::<usize>().unwrap() % 2;
        for w in a.windows(2) {
            assert_ne!(decade(&w[0]), decade(&w[1]), "{a:?}");
        }
    }

    #[test]
    fn collection_strips_span_a_to_z() {
        let a = |sort: &str, artist: &str, key: &str| {
            (
                sort.to_string(),
                artist.to_string(),
                key.to_string(),
                format!("c/{key}"),
            )
        };
        // 26 artists, two albums each; 5 covers: one per artist, A and Z included.
        let mut v = Vec::new();
        for (i, l) in ('a'..='z').enumerate() {
            v.push(a(&format!("{l} 1"), &format!("{l}"), &format!("{i}-1")));
            v.push(a(&format!("{l} 2"), &format!("{l}"), &format!("{i}-2")));
        }
        let picks = spread_albums(&v, 5);
        assert_eq!(picks.first().unwrap(), "c/0-1");
        assert_eq!(picks.last().unwrap(), "c/25-1");
        assert!(
            picks.iter().all(|c| c.ends_with("-1")),
            "one per artist: {picks:?}"
        );
        // Few artists: albums count; still both ends, each album once.
        let few = vec![
            a("b x", "B", "1"),
            a("b y", "B", "2"),
            a("b z", "B", "3"),
            a("y a", "Y", "4"),
            a("y b", "Y", "5"),
        ];
        assert_eq!(spread_albums(&few, 3), ["c/1", "c/3", "c/5"]);
        assert_eq!(spread_albums(&few, 10).len(), 5);
    }

    #[test]
    fn playlist_strips_keep_order_and_space_artists() {
        let s = |k: &str, a: &str| (k.to_string(), a.to_string(), format!("c/{k}"));
        let v = vec![
            s("1", "X"),
            s("2", "X"),
            s("1", "X"),
            s("3", "Y"),
            s("4", "Z"),
        ];
        assert_eq!(spaced_in_order(&v, 10), vec!["c/1", "c/3", "c/4", "c/2"]);
        assert_eq!(spaced_in_order(&v, 2), vec!["c/1", "c/3"]);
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
    fn a_song_counts_once_however_many_albums_hold_it() {
        let mut c = pool("a", 10, 1, 3);
        let mut dup = c[0].clone();
        dup.track = "b-dup".into();
        c.push(dup);
        assert_eq!(Station::new(c).songs(), 30);
    }

    #[test]
    fn ratings_decide_how_often() {
        // One song per artist and album, so the repeat rules treat them all alike.
        let mut c = pool("a", 100, 1, 1);
        c[0].rating = -1;
        for x in &mut c[1..34] {
            x.rating = 1;
        }
        let liked: HashSet<String> = c[1..34].iter().map(|x| x.track.clone()).collect();
        let st = Station::new(c);
        assert_eq!(st.songs(), 99);
        // 33 liked at 3 against 66 at 1: 60% of first picks.
        let (mut up, mut rng) = (0, Rng::seeded(2));
        for _ in 0..3000 {
            let t = &st.pick(&[], 1, &mut rng)[0];
            assert_ne!(t, "a0-0-0");
            up += liked.contains(t) as usize;
        }
        assert!((1650..1950).contains(&up), "liked songs got {up} of 3000");
    }

    #[test]
    fn repeats_are_spaced() {
        let st = Station::new(pool("a", 30, 4, 10));
        assert_eq!(st.spacing(), SPACING);
        let picks = st.pick(&[], 300, &mut Rng::seeded(3));
        let played: Vec<&Song> = picks
            .iter()
            .map(|t| st.songs.iter().find(|s| &s.track == t).unwrap())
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
        let mut c = pool("a", 4, 2, 1);
        for x in &mut c {
            x.title = "Hallelujah".into();
        }
        c.extend(pool("b", 20, 2, 2));
        let st = Station::new(c);
        let picks = st.pick(&[], 30, &mut Rng::seeded(4));
        let halle = picks.iter().filter(|t| t.starts_with('a')).count();
        assert!(halle <= 1, "{picks:?}");
    }

    #[test]
    fn recent_plays_elsewhere_count() {
        let st = Station::new(pool("a", 10, 1, 3));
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
        let st = Station::new(pool("a", 1, 2, 3));
        assert_eq!(st.spacing().artist, 0);
        let picks = st.pick(&[], 10, &mut Rng::seeded(5));
        assert_eq!(picks.len(), 10);
        for w in picks.windows(2) {
            assert_ne!(w[0], w[1]);
        }
        let tiny = Station::new(pool("a", 1, 1, 1));
        assert_eq!(tiny.pick(&[], 3, &mut Rng::seeded(6)).len(), 3);
        assert!(
            Station::new(vec![])
                .pick(&[], 3, &mut Rng::seeded(7))
                .is_empty()
        );
    }
}
