//! Covers for albums that have none: look for candidates and keep them for a yes or no on
//! the Review page (Review → Covers); nothing is applied without one.
//!
//! Where they come from, all MetaBrainz, so its rules apply (MusicBrainz at its usual
//! polite pace, the Cover Art Archive no faster than one request a second):
//! - the album's own release, when the Cover Art Archive has gained a front since import;
//! - its release group's chosen cover;
//! - other releases of the same album (other pressings, countries, reissues) with a front;
//! - for albums never matched to MusicBrainz, a search by album and artist name, and those
//!   release groups' covers.
//!
//! Each album is searched once (`cover_search`); `--again` searches them all over.

use crate::mb::Mb;
use crate::repair::{clean, encode};
use anyhow::{Result, bail};
use rusqlite::{Connection, params};
use serde_json::Value;
use std::time::{Duration, Instant};

/// Cover Art Archive requests are spaced at least this far apart.
const CAA_SPACING: Duration = Duration::from_secs(1);
/// Other releases of an album to ask the Cover Art Archive about.
const OTHER_RELEASES: usize = 3;
/// Search results looked at, and the MusicBrainz score each needs.
const SEARCH_RESULTS: usize = 3;
const MIN_SCORE: i64 = 90;

/// An album without a cover, keyed as on its page.
#[derive(Debug, Clone)]
pub struct Album {
    pub key: String,
    pub release: Option<String>,
    pub group: Option<String>,
    pub title: String,
    pub artist: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub url: String,
    pub thumb: String,
    pub source: &'static str,
    pub note: String,
}

/// Albums with no cover; only those never searched unless `again`.
pub fn todo(conn: &Connection, again: bool) -> Result<Vec<Album>> {
    let sql = format!(
        "SELECT coalesce(release_id, folder) AS k, max(release_id), max(release_group_id),
                coalesce(max(album), ''), coalesce(max(albumartist), '')
         FROM disc WHERE cover IS NULL GROUP BY k
         {} ORDER BY 5 COLLATE NOCASE, 4 COLLATE NOCASE",
        if again {
            ""
        } else {
            "HAVING k NOT IN (SELECT album FROM cover_search)"
        }
    );
    Ok(conn
        .prepare(&sql)?
        .query_map([], |r| {
            Ok(Album {
                key: r.get(0)?,
                release: r.get(1)?,
                group: r.get(2)?,
                title: r.get(3)?,
                artist: r.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

/// The Cover Art Archive's JSON listings, at a polite pace.
pub struct Caa {
    agent: ureq::Agent,
    last: Option<Instant>,
    pub requests: usize,
}

impl Caa {
    pub fn new() -> Caa {
        Caa {
            agent: ureq::Agent::config_builder()
                .timeout_global(Some(Duration::from_secs(30)))
                .http_status_as_error(false)
                .user_agent(crate::mb::user_agent())
                .build()
                .into(),
            last: None,
            requests: 0,
        }
    }

    /// `release/<id>` or `release-group/<id>`: the listing, or None when it has no images.
    fn get(&mut self, path: &str) -> Result<Option<Value>> {
        if let Some(t) = self.last {
            let wait = CAA_SPACING.saturating_sub(t.elapsed());
            std::thread::sleep(wait);
        }
        self.last = Some(Instant::now());
        self.requests += 1;
        let url = format!("https://coverartarchive.org/{path}");
        let mut resp = self.agent.get(&url).call()?;
        match resp.status().as_u16() {
            200 => Ok(Some(serde_json::from_str(
                &resp.body_mut().read_to_string()?,
            )?)),
            404 => Ok(None),
            s => bail!("GET {url}: HTTP {s}"),
        }
    }

    /// The front image in a listing, as (full ~1200 px, thumbnail).
    fn front(&mut self, path: &str) -> Result<Option<(String, String)>> {
        Ok(self.get(path)?.as_ref().and_then(front))
    }
}

/// The front image of a Cover Art Archive listing.
fn front(listing: &Value) -> Option<(String, String)> {
    let img = listing["images"].as_array()?.iter().find(|i| {
        i["front"].as_bool() == Some(true)
            || i["types"]
                .as_array()
                .is_some_and(|t| t.iter().any(|t| t == "Front"))
    })?;
    let pick = |keys: &[&str]| {
        keys.iter()
            .find_map(|k| img["thumbnails"][k].as_str())
            .or_else(|| img["image"].as_str())
            .map(https)
    };
    Some((pick(&["1200", "large"])?, pick(&["250", "small"])?))
}

fn https(u: &str) -> String {
    match u.strip_prefix("http://") {
        Some(rest) => format!("https://{rest}"),
        None => u.to_string(),
    }
}

/// "1994 · GB · CD" from a release.
fn describe(r: &Value) -> String {
    let format = r["media"]
        .as_array()
        .and_then(|m| m.first())
        .and_then(|m| m["format"].as_str());
    [r["date"].as_str(), r["country"].as_str(), format]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
}

/// Other releases of the group with a front image, CDs first, oldest first.
fn other_releases(browse: &Value, except: Option<&str>) -> Vec<Value> {
    let mut rs: Vec<Value> = browse["releases"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| r["cover-art-archive"]["front"].as_bool() == Some(true))
        .filter(|r| r["id"].as_str() != except)
        .cloned()
        .collect();
    let cd = |r: &Value| {
        r["media"]
            .as_array()
            .and_then(|m| m.first())
            .and_then(|m| m["format"].as_str())
            .is_some_and(|f| f.contains("CD"))
    };
    rs.sort_by_key(|r| {
        (
            !cd(r),
            r["date"]
                .as_str()
                .filter(|d| !d.is_empty())
                .map(String::from)
                .unwrap_or("9999".into()),
        )
    });
    rs
}

/// Release groups a name search turns up, good enough to show.
fn search_hits(resp: &Value) -> Vec<(String, String)> {
    resp["release-groups"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|g| g["score"].as_i64().unwrap_or(0) >= MIN_SCORE)
        .take(SEARCH_RESULTS)
        .filter_map(|g| {
            let artist: String = g["artist-credit"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|c| {
                    format!(
                        "{}{}",
                        c["name"].as_str().unwrap_or(""),
                        c["joinphrase"].as_str().unwrap_or("")
                    )
                })
                .collect();
            let title = g["title"].as_str()?;
            Some((
                g["id"].as_str()?.to_string(),
                if artist.is_empty() {
                    title.to_string()
                } else {
                    format!("{title} — {artist}")
                },
            ))
        })
        .collect()
}

/// Look for an album's cover candidates. None when the album needs a name search and
/// `search` is false: MusicBrainz turned searches away earlier in this run (it does when
/// its search servers are busy, for everyone), so the album waits for the next run.
pub fn find(
    conn: &Connection,
    mb: &mut Mb,
    caa: &mut Caa,
    a: &Album,
    search: &mut bool,
) -> Result<Option<Vec<Candidate>>> {
    let mut out: Vec<Candidate> = Vec::new();
    let mut add = |c: Option<(String, String)>, source: &'static str, note: String| {
        if let Some((url, thumb)) = c
            && !out.iter().any(|o| o.url == url)
        {
            out.push(Candidate {
                url,
                thumb,
                source,
                note,
            });
        }
    };
    if let Some(rel) = &a.release {
        let own = caa.front(&format!("release/{rel}"))?;
        let found = own.is_some();
        add(
            own,
            "release",
            "This release (added to the Cover Art Archive since import)".into(),
        );
        if found {
            return Ok(Some(out)); // the exact release: nothing could be closer
        }
    }
    if let Some(rg) = &a.group {
        add(
            caa.front(&format!("release-group/{rg}"))?,
            "release_group",
            "The album's usual cover".into(),
        );
        if let Some(browse) = mb.get(
            conn,
            &format!("release?release-group={rg}&limit=100&inc=media"),
        )? {
            for r in other_releases(&browse, a.release.as_deref())
                .iter()
                .take(OTHER_RELEASES)
            {
                let Some(id) = r["id"].as_str() else { continue };
                let what = describe(r);
                add(
                    caa.front(&format!("release/{id}"))?,
                    "other_release",
                    if what.is_empty() {
                        "Another release of this album".into()
                    } else {
                        format!("Another release: {what}")
                    },
                );
            }
        }
    } else if a.release.is_none() && !a.title.trim().is_empty() {
        if !*search {
            return Ok(None);
        }
        let mut q = format!("releasegroup:\"{}\"", clean(&a.title));
        if !a.artist.trim().is_empty() && !crate::matching::norm(&a.artist).starts_with("various") {
            q.push_str(&format!(" AND artist:\"{}\"", clean(&a.artist)));
        }
        let resp = mb
            .get(
                conn,
                &format!("release-group?limit=10&query={}", encode(&q)),
            )
            .inspect_err(|_| *search = false)?;
        if let Some(resp) = resp {
            for (id, what) in search_hits(&resp) {
                add(
                    caa.front(&format!("release-group/{id}"))?,
                    "search",
                    format!("Search match: {what}"),
                );
            }
        }
    }
    Ok(Some(out))
}

/// Keep an album's candidates and note that it was searched.
pub fn store(conn: &Connection, album: &str, cands: &[Candidate]) -> Result<usize> {
    let mut n = 0;
    for c in cands {
        n += conn.execute(
            "INSERT OR IGNORE INTO cover_candidate (album, url, thumb, source, note)
             VALUES (?, ?, ?, ?, ?)",
            params![album, c.url, c.thumb, c.source, c.note],
        )?;
    }
    conn.execute(
        "INSERT INTO cover_search (album, found) VALUES (?, ?)
         ON CONFLICT (album) DO UPDATE SET searched_at = datetime('now'), found = excluded.found",
        params![album, cands.len() as i64],
    )?;
    Ok(n)
}

#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct Progress {
    pub done: usize,
    pub total: usize,
    /// Albums with at least one new candidate.
    pub found: usize,
    pub errors: usize,
    /// Albums left for next time because MusicBrainz wasn't taking searches.
    pub skipped: usize,
}

/// Search each album in turn, reporting progress after each. An album whose search fails
/// (network trouble) is left unsearched, to be tried next time; after a name search fails,
/// the rest of the run asks MusicBrainz for no more of them.
pub fn run(
    conn: &Connection,
    mb: &mut Mb,
    caa: &mut Caa,
    albums: &[Album],
    mut progress: impl FnMut(&Progress, &Album),
) -> Result<Progress> {
    let mut p = Progress {
        total: albums.len(),
        ..Default::default()
    };
    let mut search = true;
    for a in albums {
        match find(conn, mb, caa, a, &mut search) {
            Ok(Some(cands)) => {
                if store(conn, &a.key, &cands)? > 0 {
                    p.found += 1;
                }
            }
            Ok(None) => p.skipped += 1,
            Err(e) => {
                p.errors += 1;
                eprintln!("covers: {} — {}: {e:#}", a.artist, a.title);
            }
        }
        p.done += 1;
        progress(&p, a);
    }
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn front_image() {
        let listing = json!({"images": [
            {"front": false, "types": ["Back"], "image": "http://coverartarchive.org/release/x/1.jpg",
             "thumbnails": {"250": "http://coverartarchive.org/release/x/1-250.jpg"}},
            {"front": true, "types": ["Front"], "image": "http://coverartarchive.org/release/x/2.jpg",
             "thumbnails": {"250": "http://coverartarchive.org/release/x/2-250.jpg",
                            "1200": "http://coverartarchive.org/release/x/2-1200.jpg"}}
        ]});
        assert_eq!(
            front(&listing),
            Some((
                "https://coverartarchive.org/release/x/2-1200.jpg".into(),
                "https://coverartarchive.org/release/x/2-250.jpg".into()
            ))
        );
        // No 1200 thumbnail: the original image.
        let listing = json!({"images": [{"front": true, "image": "https://a/b.png",
            "thumbnails": {"small": "https://a/b-250.jpg"}}]});
        assert_eq!(
            front(&listing),
            Some(("https://a/b.png".into(), "https://a/b-250.jpg".into()))
        );
        assert_eq!(
            front(&json!({"images": [{"front": false, "image": "x"}]})),
            None
        );
    }

    #[test]
    fn other_releases_cds_first() {
        let browse = json!({"releases": [
            {"id": "own", "cover-art-archive": {"front": true}, "date": "1990"},
            {"id": "lp", "cover-art-archive": {"front": true}, "date": "1985",
             "media": [{"format": "12\" Vinyl"}]},
            {"id": "none", "cover-art-archive": {"front": false}, "date": "1986",
             "media": [{"format": "CD"}]},
            {"id": "cd2", "cover-art-archive": {"front": true}, "date": "1999",
             "media": [{"format": "CD"}], "country": "GB"},
            {"id": "cd1", "cover-art-archive": {"front": true}, "date": "1987",
             "media": [{"format": "CD"}]}
        ]});
        let ids: Vec<_> = other_releases(&browse, Some("own"))
            .iter()
            .map(|r| r["id"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(ids, ["cd1", "cd2", "lp"]);
        assert_eq!(describe(&browse["releases"][3]), "1999 · GB · CD");
    }

    #[test]
    fn search_needs_a_good_score() {
        let resp = json!({"release-groups": [
            {"id": "a", "score": 100, "title": "Kick",
             "artist-credit": [{"name": "INXS", "joinphrase": ""}]},
            {"id": "b", "score": 95, "title": "Kick (Deluxe)",
             "artist-credit": [{"name": "A", "joinphrase": " & "}, {"name": "B"}]},
            {"id": "c", "score": 60, "title": "Kicks"}
        ]});
        assert_eq!(
            search_hits(&resp),
            [
                ("a".to_string(), "Kick — INXS".to_string()),
                ("b".to_string(), "Kick (Deluxe) — A & B".to_string())
            ]
        );
    }

    #[test]
    fn todo_and_store() {
        let dir = std::env::temp_dir().join(format!("khz-covers-test-{}", std::process::id()));
        let conn = crate::db::open(&dir.join("t.db")).unwrap();
        for (folder, rel, cover, album) in [
            ("cd/a", Some("r1"), None, "A"),
            ("cd/b", Some("r1"), None, "A"),
            ("cd/c", None, None, "C"),
            ("cd/d", Some("r2"), Some("cover.jpg"), "D"),
        ] {
            conn.execute(
                "INSERT INTO disc (folder, media, release_id, cover, album, albumartist, fingerprint)
                 VALUES (?, 'cd', ?, ?, ?, 'X', '')",
                params![folder, rel, cover, album],
            )
            .unwrap();
        }
        let keys = |again| -> Vec<String> {
            todo(&conn, again)
                .unwrap()
                .into_iter()
                .map(|a| a.key)
                .collect()
        };
        assert_eq!(keys(false), ["r1", "cd/c"]);
        let c = Candidate {
            url: "u".into(),
            thumb: "t".into(),
            source: "release",
            note: "n".into(),
        };
        assert_eq!(store(&conn, "r1", std::slice::from_ref(&c)).unwrap(), 1);
        assert_eq!(
            store(&conn, "r1", &[c]).unwrap(),
            0,
            "the same image is kept once"
        );
        assert_eq!(keys(false), ["cd/c"]);
        assert_eq!(keys(true), ["r1", "cd/c"]);
        drop(conn);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
