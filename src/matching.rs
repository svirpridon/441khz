//! Comparing what we have on disk (tags, track lengths) with MusicBrainz releases.

use serde_json::Value;

/// What we know locally about one disc's worth of files.
#[derive(Debug, Clone)]
pub struct Local {
    pub album: Option<String>,
    pub artist: Option<String>,
    pub titles: Vec<Option<String>>,
    pub lengths_ms: Vec<u64>,
}

/// One medium (disc) of a MusicBrainz release.
#[derive(Debug)]
pub struct Medium<'a> {
    pub release: &'a Value,
    pub position: u32,
    pub format: Option<&'a str>,
    pub discids: Vec<&'a str>,
    pub tracks: Vec<MbTrack<'a>>,
}

#[derive(Debug)]
pub struct MbTrack<'a> {
    pub title: &'a str,
    pub length_ms: Option<u64>,
}

pub fn mediums(release: &Value) -> Vec<Medium<'_>> {
    let Some(media) = release["media"].as_array() else {
        return Vec::new();
    };
    media
        .iter()
        .enumerate()
        .map(|(i, m)| Medium {
            release,
            position: m["position"].as_u64().map_or(i as u32 + 1, |p| p as u32),
            format: m["format"].as_str(),
            discids: m["discs"].as_array().map_or(Vec::new(), |d| {
                d.iter().filter_map(|x| x["id"].as_str()).collect()
            }),
            tracks: m["tracks"].as_array().map_or(Vec::new(), |t| {
                t.iter()
                    .map(|x| MbTrack {
                        title: x["title"].as_str().unwrap_or(""),
                        length_ms: x["length"].as_u64(),
                    })
                    .collect()
            }),
        })
        .collect()
}

pub fn release_group_id(release: &Value) -> &str {
    release["release-group"]["id"]
        .as_str()
        .unwrap_or_else(|| release["id"].as_str().unwrap_or(""))
}

pub fn artist_credit(v: &Value) -> String {
    v["artist-credit"].as_array().map_or(String::new(), |ac| {
        ac.iter()
            .map(|c| {
                format!(
                    "{}{}",
                    c["name"].as_str().unwrap_or(""),
                    c["joinphrase"].as_str().unwrap_or("")
                )
            })
            .collect()
    })
}

/// Lowercase, drop apostrophes ("it's" = "its"), unify ampersands/underscores, turn other
/// punctuation into spaces, collapse spaces, drop a leading "the".
pub fn norm(s: &str) -> String {
    let s = s
        .to_lowercase()
        .replace(['\'', '’', '‘', '`'], "")
        .replace('_', " ")
        .replace('&', " and ");
    let s: String = s
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == ' ' {
                c
            } else {
                ' '
            }
        })
        .collect();
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    s.strip_prefix("the ").map(str::to_string).unwrap_or(s)
}

/// Strip a trailing subtitle: "(…)", "[…]", ": …", " - …".
fn main_title(s: &str) -> &str {
    let cut = [" (", " [", ": ", " - ", " – "]
        .iter()
        .filter_map(|p| s.find(p))
        .min();
    cut.map_or(s, |i| &s[..i])
}

/// Similarity in 0..=1 that forgives subtitles: "Reality Bites" vs
/// "Reality Bites (Original Motion Picture Soundtrack)" scores 0.95.
pub fn title_sim(a: &str, b: &str) -> f64 {
    let (na, nb) = (norm(a), norm(b));
    if na.is_empty() || nb.is_empty() {
        return 0.0;
    }
    if na == nb {
        return 1.0;
    }
    let (ma, mb) = (norm(main_title(a)), norm(main_title(b)));
    if !ma.is_empty() && (ma == nb || mb == na || ma == mb) {
        return 0.95;
    }
    strsim::normalized_levenshtein(&na, &nb).max(strsim::normalized_levenshtein(&ma, &mb) * 0.95)
}

fn is_various(s: &str) -> bool {
    let n = norm(s);
    n == "various" || n == "various artists" || n == "va"
}

/// How well a medium agrees with our tags, 0..=1. `None` when we have no tags to compare.
pub fn tag_score(local: &Local, m: &Medium) -> Option<f64> {
    let mut parts: Vec<(f64, f64)> = Vec::new(); // (weight, score)
    if let Some(album) = &local.album {
        let title = m.release["title"].as_str().unwrap_or("");
        parts.push((0.3, title_sim(album, title)));
    }
    if let Some(artist) = &local.artist {
        let credit = artist_credit(m.release);
        let s = if is_various(artist) && is_various(&credit) {
            1.0
        } else {
            title_sim(artist, &credit)
        };
        parts.push((0.2, s));
    }
    let pairs: Vec<f64> = local
        .titles
        .iter()
        .zip(&m.tracks)
        .filter_map(|(t, mt)| t.as_ref().map(|t| title_sim(t, mt.title)))
        .collect();
    if !pairs.is_empty() {
        let n = local.titles.len().max(m.tracks.len()) as f64;
        parts.push((0.5, pairs.iter().sum::<f64>() / n));
    }
    let w: f64 = parts.iter().map(|p| p.0).sum();
    (w > 0.0).then(|| parts.iter().map(|p| p.0 * p.1).sum::<f64>() / w)
}

/// Largest per-track length difference in ms, ignoring tracks MusicBrainz has no length
/// for. `None` when the track counts differ.
pub fn max_length_diff(local: &Local, m: &Medium) -> Option<u64> {
    (local.lengths_ms.len() == m.tracks.len()).then(|| {
        local
            .lengths_ms
            .iter()
            .zip(&m.tracks)
            .filter_map(|(&ours, t)| t.length_ms.map(|l| l.abs_diff(ours)))
            .max()
            .unwrap_or(0)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes() {
        assert_eq!(norm("Guns_N’_Roses"), "guns n roses");
        assert_eq!(norm("The B-52's"), "b 52s");
        assert_eq!(norm("Brooks & Dunn"), "brooks and dunn");
    }

    #[test]
    fn forgives_subtitles() {
        assert_eq!(
            title_sim(
                "Reality Bites",
                "Reality Bites (Original Motion Picture Soundtrack)"
            ),
            0.95
        );
        assert_eq!(
            title_sim("Sunset Boulevard: World Premiere", "Sunset Boulevard"),
            0.95
        );
        assert_eq!(title_sim("Its_a_Mans_World", "It's a Man's World"), 1.0);
        assert!(title_sim("Rose Garden", "Calypso Dawn: 1912") < 0.4);
    }

    #[test]
    fn scores_and_lengths() {
        let rel: Value = serde_json::json!({
            "title": "Kick", "artist-credit": [{"name": "INXS", "joinphrase": ""}],
            "release-group": {"id": "rg"},
            "media": [{"position": 1, "format": "CD", "discs": [{"id": "d1"}],
                       "tracks": [{"title": "Guns in the Sky", "length": 141000},
                                  {"title": "New Sensation", "length": 219000}]}]
        });
        let m = &mediums(&rel)[0];
        let local = Local {
            album: Some("Kick".into()),
            artist: Some("INXS".into()),
            titles: vec![Some("Guns in the Sky".into()), Some("New Sensation".into())],
            lengths_ms: vec![141500, 218200],
        };
        assert!(tag_score(&local, m).unwrap() > 0.99);
        assert_eq!(max_length_diff(&local, m), Some(800));
        assert_eq!(m.discids, vec!["d1"]);
    }
}
