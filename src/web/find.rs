//! Searching inside a page's music. On the Catalog or one collection: the artists, albums
//! and tracks that match (`find`). On the Collections and Playlists listings: which lists
//! hold something that matches, and what (`Hits`), so the cards filter as you type.

use super::lists::Item;
use rusqlite::{Connection, params_from_iter, types::Value};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};

/// Which tracks a search looks through.
pub enum Scope {
    /// Everything on the server.
    Catalog,
    /// What one collection plays (its picks, when it has some).
    Collection(i64),
}

#[derive(Serialize)]
pub struct Album {
    pub key: String,
    pub album: String,
    pub artist: String,
    pub year: String,
    pub discs: i64,
    pub cover: Option<String>,
}

#[derive(Serialize)]
pub struct Artist {
    pub name: String,
    pub albums: i64,
}

#[derive(Serialize)]
pub struct Track {
    #[serde(flatten)]
    pub item: Item,
    pub album_key: String,
}

#[derive(Serialize, Default)]
pub struct Found {
    pub artists: Vec<Artist>,
    pub albums: Vec<Album>,
    pub tracks: Vec<Track>,
    pub more: bool,
}

const TRACKS_SHOWN: usize = 200;

/// SQL limiting track `t` to the scope, and its arguments.
fn scope_sql(scope: &Scope) -> (String, Vec<Value>) {
    match scope {
        Scope::Catalog => ("1".into(), vec![]),
        Scope::Collection(id) => (
            "t.id IN (SELECT track_id FROM collection_track WHERE collection_id = ?)".into(),
            vec![(*id).into()],
        ),
    }
}

/// Artists, albums and tracks in `scope` matching `q` (in a name or title).
pub fn find(conn: &Connection, scope: &Scope, q: &str) -> anyhow::Result<Found> {
    let q = q.trim();
    if q.is_empty() {
        return Ok(Found::default());
    }
    let (within, args) = scope_sql(scope);
    let with_q = |extra: &[Value]| -> Vec<Value> {
        let mut v = args.clone();
        v.extend_from_slice(extra);
        v
    };
    let q_val: Value = q.to_string().into();
    // Discs holding a track in scope.
    let discs = format!("SELECT DISTINCT t.folder FROM track t WHERE {within}");
    let artists: Vec<Artist> = conn
        .prepare(&format!(
            "SELECT d.albumartist, count(DISTINCT coalesce(d.release_id, d.folder)) FROM disc d
             WHERE d.folder IN ({discs}) AND instr(lower(d.albumartist), lower(?)) > 0
             GROUP BY d.albumartist COLLATE NOCASE
             ORDER BY lower(coalesce(min(d.albumartistsort), d.albumartist)) LIMIT 50"
        ))?
        .query_map(
            params_from_iter(with_q(std::slice::from_ref(&q_val))),
            |r| {
                Ok(Artist {
                    name: r.get(0)?,
                    albums: r.get(1)?,
                })
            },
        )?
        .collect::<rusqlite::Result<_>>()?;
    let albums: Vec<Album> = conn
        .prepare(&format!(
            "SELECT coalesce(d.release_id, d.folder) AS k, coalesce(min(d.album), min(d.folder)), coalesce(min(d.albumartist), ''),
                    coalesce(substr(min(d.date), 1, 4), ''), count(*),
                    (SELECT '/thumb/' || c.folder || '?v=' || substr(c.fingerprint, 1, 8) FROM disc c
                      WHERE coalesce(c.release_id, c.folder) = coalesce(d.release_id, d.folder) AND c.cover IS NOT NULL
                      ORDER BY c.medium LIMIT 1)
             FROM disc d
             WHERE d.folder IN ({discs})
               AND (instr(lower(d.album), lower(?1)) > 0 OR instr(lower(d.albumartist), lower(?1)) > 0)
             GROUP BY k ORDER BY lower(coalesce(min(d.albumartistsort), min(d.albumartist), '')), min(d.date) LIMIT 100"
        ).replace("?1", "?"))?
        .query_map(params_from_iter(with_q(&[q_val.clone(), q_val.clone()])), |r| {
            Ok(Album {
                key: r.get(0)?,
                album: r.get(1)?,
                artist: r.get(2)?,
                year: r.get(3)?,
                discs: r.get(4)?,
                cover: r.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut tracks: Vec<Track> = conn
        .prepare(&format!(
            "{} WHERE {within}
               AND (instr(lower(t.title), lower(?)) > 0 OR instr(lower(t.artist), lower(?)) > 0)
             ORDER BY lower(t.title), lower(t.artist) LIMIT {}",
            super::lists::ITEM_SELECT.replace(
                "SELECT t.id,",
                "SELECT coalesce(d.release_id, d.folder) AS album_key, t.id,"
            ),
            TRACKS_SHOWN + 1
        ))?
        .query_map(params_from_iter(with_q(&[q_val.clone(), q_val])), |r| {
            Ok(Track {
                album_key: r.get(0)?,
                item: Item {
                    id: r.get(1)?,
                    title: r.get(2)?,
                    artist: r.get(3)?,
                    album: r.get(4)?,
                    cover: r.get(5)?,
                    seconds: r.get(6)?,
                },
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let more = tracks.len() > TRACKS_SHOWN;
    tracks.truncate(TRACKS_SHOWN);
    Ok(Found {
        artists,
        albums,
        tracks,
        more,
    })
}

/// What matched a search inside one list: a few names of each kind, and how many more.
#[derive(Serialize, Default, Debug, PartialEq)]
pub struct Hits {
    pub artists: Vec<String>,
    pub albums: Vec<String>,
    pub tracks: Vec<String>,
    pub more: usize,
}

const HITS_SHOWN: usize = 3;

/// Gathers matches for one list, each name once (ignoring case).
#[derive(Default)]
struct Gather([BTreeMap<String, String>; 3]);

impl Gather {
    fn add(&mut self, q: &str, artist: &str, album: &str, title: &str) {
        for (i, v) in [artist, album, title].into_iter().enumerate() {
            let low = v.to_lowercase();
            if !v.is_empty() && low.contains(q) {
                self.0[i].entry(low).or_insert_with(|| v.to_string());
            }
        }
    }

    fn done(self) -> Option<Hits> {
        let mut more = 0;
        let [artists, albums, tracks] = self.0.map(|m| {
            more += m.len().saturating_sub(HITS_SHOWN);
            m.into_values().take(HITS_SHOWN).collect::<Vec<_>>()
        });
        (!artists.is_empty() || !albums.is_empty() || !tracks.is_empty()).then_some(Hits {
            artists,
            albums,
            tracks,
            more,
        })
    }
}

/// For each collection holding something that matches `q` (an artist, an album or a track
/// it plays), what matched.
pub fn in_collections(conn: &Connection, q: &str) -> rusqlite::Result<HashMap<i64, Hits>> {
    in_lists(
        conn,
        q,
        "SELECT collection_id AS list, track_id FROM collection_track",
    )
}

/// The same for stations: what's in their collections.
pub fn in_stations(conn: &Connection, q: &str) -> rusqlite::Result<HashMap<i64, Hits>> {
    in_lists(
        conn,
        q,
        "SELECT ss.station_id AS list, ct.track_id FROM station_source ss
         JOIN collection_track ct ON ct.collection_id = ss.collection_id",
    )
}

/// `lists`: SQL giving each list's tracks (`list`, `track_id`).
fn in_lists(conn: &Connection, q: &str, lists: &str) -> rusqlite::Result<HashMap<i64, Hits>> {
    let q = q.trim().to_lowercase();
    let mut by: HashMap<i64, Gather> = HashMap::new();
    if q.is_empty() {
        return Ok(HashMap::new());
    }
    let mut stmt = conn.prepare(&format!(
        "SELECT ct.list, coalesce(d.albumartist, ''), coalesce(d.album, ''), coalesce(t.title, ''), coalesce(t.artist, '')
         FROM ({lists}) ct JOIN track t ON t.id = ct.track_id JOIN disc d ON d.folder = t.folder
         WHERE instr(lower(d.albumartist), ?1) > 0 OR instr(lower(d.album), ?1) > 0
            OR instr(lower(t.title), ?1) > 0 OR instr(lower(t.artist), ?1) > 0"
    ))?;
    let mut rows = stmt.query([&q])?;
    while let Some(r) = rows.next()? {
        let (artist, track_artist): (String, String) = (r.get(1)?, r.get(4)?);
        let g = by.entry(r.get(0)?).or_default();
        g.add(
            &q,
            &artist,
            &r.get::<_, String>(2)?,
            &r.get::<_, String>(3)?,
        );
        if track_artist != artist {
            g.add(&q, &track_artist, "", "");
        }
    }
    Ok(by
        .into_iter()
        .filter_map(|(id, g)| Some((id, g.done()?)))
        .collect())
}

/// What in these tracks (a playlist's) matches `q`, if anything.
pub fn in_items(items: &[Item], q: &str) -> Option<Hits> {
    let q = q.trim().to_lowercase();
    if q.is_empty() {
        return None;
    }
    let mut g = Gather::default();
    for i in items {
        g.add(&q, &i.artist, &i.album, &i.title);
    }
    g.done()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn searches_stay_inside_their_scope() {
        let dir = std::env::temp_dir().join(format!("khz-find-{}", std::process::id()));
        let conn = crate::db::open(&dir.join("t.db")).unwrap();
        conn.execute_batch(
            "INSERT INTO user (id, name, password_hash) VALUES (1, 'u', 'x');
             INSERT INTO collection (id, name, owner, main) VALUES (1, 'Library', 1, 1), (2, 'Road', 1, 0);
             INSERT INTO disc (folder, media, release_id, album, albumartist, fingerprint) VALUES
               ('a', 'cd', 'R', 'Blue Album', 'Weezer', ''), ('b', 'cd', NULL, 'Blue Train', 'Coltrane', '');
             INSERT INTO track (id, folder, position, title, artist, file, tags) VALUES
               ('a/01', 'a', 1, 'Buddy Holly', 'Weezer', 'a/01.flac', '{}'),
               ('a/02', 'a', 2, 'Say It Aint So', 'Weezer', 'a/02.flac', '{}'),
               ('b/01', 'b', 1, 'Blue Train', 'John Coltrane', 'b/01.flac', '{}');
             INSERT INTO collection_album VALUES (1, 'b', datetime('now')), (2, 'R', datetime('now'));
             INSERT INTO collection_pick VALUES (2, 'R', 'a/02');",
        )
        .unwrap();
        let all = find(&conn, &Scope::Catalog, "blue").unwrap();
        assert_eq!(all.albums.len(), 2);
        let road = find(&conn, &Scope::Collection(2), "blue").unwrap();
        assert_eq!(
            road.albums
                .iter()
                .map(|a| a.key.as_str())
                .collect::<Vec<_>>(),
            ["R"]
        );
        // Only the picked track of the album counts.
        assert!(
            find(&conn, &Scope::Collection(2), "buddy")
                .unwrap()
                .tracks
                .is_empty()
        );
        // The listing: which collections hold a match, and what.
        let hits = in_collections(&conn, "BLUE").unwrap();
        assert_eq!(hits[&1].albums, ["Blue Train"]);
        assert_eq!(hits[&1].tracks, ["Blue Train"]);
        assert_eq!(hits[&2].albums, ["Blue Album"]);
        assert!(!in_collections(&conn, "buddy").unwrap().contains_key(&2));
        assert_eq!(
            in_collections(&conn, "john").unwrap()[&1].artists,
            ["John Coltrane"]
        );
        let items = [Item {
            id: "b/01".into(),
            title: "Blue Train".into(),
            artist: "John Coltrane".into(),
            album: "Blue Train".into(),
            cover: None,
            seconds: 1.0,
        }];
        assert_eq!(
            in_items(&items, "coltrane").unwrap().artists,
            ["John Coltrane"]
        );
        assert_eq!(in_items(&items, "weezer"), None);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
