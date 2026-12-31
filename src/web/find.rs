//! Searching inside a page's music: artists, albums and tracks within the Library, the
//! Catalog, one collection, every collection, or the playlists. One query shape; the
//! scope is which tracks count.

use super::auth::User;
use super::lists::Item;
use rusqlite::{Connection, params_from_iter, types::Value};
use serde::Serialize;
use std::collections::HashMap;

/// Which tracks a search looks through.
pub enum Scope {
    /// Everything on the server.
    Catalog,
    /// What one collection plays (its picks, when it has some).
    Collection(i64),
    /// What every collection on the Collections page plays (not your own Library).
    Collections(i64),
    /// These tracks (a playlist's), each with where it's from.
    Tracks(HashMap<String, Vec<String>>),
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
    /// The collections or playlists it's in, for a search across several.
    pub r#in: Vec<String>,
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
fn scope_sql(conn: &Connection, scope: &Scope) -> rusqlite::Result<(String, Vec<Value>)> {
    Ok(match scope {
        Scope::Catalog => ("1".into(), vec![]),
        Scope::Collection(id) => (
            "t.id IN (SELECT track_id FROM collection_track WHERE collection_id = ?)".into(),
            vec![(*id).into()],
        ),
        Scope::Collections(user) => (
            "t.id IN (SELECT track_id FROM collection_track WHERE collection_id IN
               (SELECT id FROM collection WHERE NOT (main = 1 AND owner IS ?)))"
                .into(),
            vec![(*user).into()],
        ),
        Scope::Tracks(ids) => {
            conn.execute_batch(
                "CREATE TEMP TABLE IF NOT EXISTS find_scope (id TEXT PRIMARY KEY); DELETE FROM find_scope;",
            )?;
            let mut stmt = conn.prepare("INSERT OR IGNORE INTO find_scope (id) VALUES (?)")?;
            for id in ids.keys() {
                stmt.execute([id])?;
            }
            ("t.id IN (SELECT id FROM find_scope)".into(), vec![])
        }
    })
}

/// Artists, albums and tracks in `scope` matching `q` (in a name or title).
pub fn find(conn: &Connection, user: &User, scope: &Scope, q: &str) -> anyhow::Result<Found> {
    let q = q.trim();
    if q.is_empty() {
        return Ok(Found::default());
    }
    let (within, args) = scope_sql(conn, scope)?;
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
                r#in: Vec::new(),
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let more = tracks.len() > TRACKS_SHOWN;
    tracks.truncate(TRACKS_SHOWN);
    // Say where each track is from when a search spans several lists.
    match scope {
        Scope::Collections(_) => {
            let mut stmt = conn.prepare_cached(
                "SELECT c.name FROM collection_track ct JOIN collection c ON c.id = ct.collection_id
                 WHERE ct.track_id = ?1 AND NOT (c.main = 1 AND c.owner IS ?2) ORDER BY lower(c.name)",
            )?;
            for t in &mut tracks {
                t.r#in = stmt
                    .query_map(rusqlite::params![t.item.id, user.id], |r| r.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
            }
        }
        Scope::Tracks(from) => {
            for t in &mut tracks {
                t.r#in = from.get(&t.item.id).cloned().unwrap_or_default();
            }
        }
        _ => {}
    }
    Ok(Found {
        artists,
        albums,
        tracks,
        more,
    })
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
        let user = User {
            id: 1,
            name: "u".into(),
            admin: false,
        };
        let all = find(&conn, &user, &Scope::Catalog, "blue").unwrap();
        assert_eq!(all.albums.len(), 2);
        let road = find(&conn, &user, &Scope::Collection(2), "blue").unwrap();
        assert_eq!(
            road.albums
                .iter()
                .map(|a| a.key.as_str())
                .collect::<Vec<_>>(),
            ["R"]
        );
        // Only the picked track of the album counts.
        assert!(
            find(&conn, &user, &Scope::Collection(2), "buddy")
                .unwrap()
                .tracks
                .is_empty()
        );
        let colls = find(&conn, &user, &Scope::Collections(1), "say").unwrap();
        assert_eq!(colls.tracks[0].r#in, ["Road"]);
        // Your own Library isn't one of the Collections page's.
        assert!(
            find(&conn, &user, &Scope::Collections(1), "train")
                .unwrap()
                .albums
                .is_empty()
        );
        let mut from = HashMap::new();
        from.insert("b/01".to_string(), vec!["Jazz mix".to_string()]);
        let pl = find(&conn, &user, &Scope::Tracks(from.clone()), "train").unwrap();
        assert_eq!(pl.tracks[0].r#in, ["Jazz mix"]);
        let pl = find(&conn, &user, &Scope::Tracks(from), "coltrane").unwrap();
        assert_eq!(pl.artists[0].name, "Coltrane");
        assert!(pl.albums.iter().all(|a| a.key == "b"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
