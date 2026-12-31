//! The cover strips on Stations, Collections and Playlists cards: album covers that
//! show what each plays. A station's are picked by DJ rules (`dj::sample_albums`, a seed
//! that holds for the day); a collection's spread from A to Z; a playlist's in its order.
//! Only covers: no titles anywhere in a strip.

use super::auth::User;
use super::lists::Item;
use crate::dj::{self, Rng, SampleAlbum};
use rusqlite::Connection;
use std::collections::HashMap;

/// Covers per card: enough to fill a wide screen at half-overlap; CSS hides the rest.
pub const STRIP: usize = 24;

/// One album row: key, artist, year, cover URL.
type Row = (String, String, Option<i32>, String);

/// The albums with covers in a collection.
fn albums_in(conn: &Connection, collection: i64) -> rusqlite::Result<Vec<Row>> {
    conn.prepare_cached(
        "SELECT k, artist, year, cover FROM (
           SELECT coalesce(d.release_id, d.folder) AS k, coalesce(min(d.albumartist), '') AS artist,
                  CAST(substr(min(d.date), 1, 4) AS INTEGER) AS year,
                  (SELECT '/thumb/' || c.folder || '?v=' || substr(c.fingerprint, 1, 8) FROM disc c
                    WHERE coalesce(c.release_id, c.folder) = coalesce(d.release_id, d.folder) AND c.cover IS NOT NULL
                    ORDER BY c.medium LIMIT 1) AS cover
           FROM collection_album ca JOIN disc d ON coalesce(d.release_id, d.folder) = ca.album_key
           WHERE ca.collection_id = ? GROUP BY k)
         WHERE cover IS NOT NULL",
    )?
    .query_map([collection], |r| {
        Ok((
            r.get(0)?,
            r.get(1)?,
            r.get::<_, Option<i64>>(2)?.filter(|&y| y > 0).map(|y| y as i32),
            r.get(3)?,
        ))
    })?
    .collect()
}

/// The viewer's 👍 and 👎 by scope (`""`, `collection:<id>`, `station:<id>`) and album.
pub struct Likes(HashMap<(String, String), (u32, u32)>);

impl Likes {
    pub fn load(conn: &Connection, user: &User) -> rusqlite::Result<Likes> {
        // Two halves so each can use an index: recordings by recording_id, the rest by file.
        let mut m = HashMap::new();
        let mut stmt = conn.prepare(
            "SELECT r.scope, coalesce(d.release_id, d.folder), r.value
             FROM rating r JOIN track t ON t.recording_id = substr(r.subject, 5) JOIN disc d ON d.folder = t.folder
             WHERE r.user_id = ?1 AND r.subject LIKE 'rec:%'
             UNION ALL
             SELECT r.scope, coalesce(d.release_id, d.folder), r.value
             FROM rating r JOIN track t ON r.subject = 'track:' || t.file || '#' || coalesce(t.start_sample, 0)
                  JOIN disc d ON d.folder = t.folder
             WHERE r.user_id = ?1 AND r.subject LIKE 'track:%'",
        )?;
        let mut rows = stmt.query([user.id])?;
        while let Some(r) = rows.next()? {
            let e: &mut (u32, u32) = m.entry((r.get(0)?, r.get(1)?)).or_default();
            if r.get::<_, i64>(2)? > 0 {
                e.0 += 1;
            } else {
                e.1 += 1;
            }
        }
        Ok(Likes(m))
    }

    /// 2 when something on the album is liked here (or generally), 0 when all that's
    /// rated is 👎, else 1.
    fn weight(&self, scope: &str, album: &str) -> u64 {
        let mut up = 0;
        let mut down = 0;
        for s in [scope, ""] {
            if let Some((u, d)) = self.0.get(&(s.to_string(), album.to_string())) {
                up += u;
                down += d;
            }
        }
        match (up, down) {
            (0, 0) => 1,
            (0, _) => 0,
            _ => 2,
        }
    }
}

fn sample(
    conn: &Connection,
    likes: &Likes,
    sources: &[(i64, u32)],
    scope: &str,
    seed: &str,
) -> rusqlite::Result<Vec<String>> {
    let mut albums = Vec::new();
    for (tier, &(coll, _)) in sources.iter().enumerate() {
        for (key, artist, year, cover) in albums_in(conn, coll)? {
            albums.push(SampleAlbum {
                weight: likes.weight(scope, &key),
                key,
                cover,
                artist,
                year,
                tier,
            });
        }
    }
    let shares: Vec<u32> = sources.iter().map(|s| s.1).collect();
    Ok(dj::sample_albums(
        &shares,
        albums,
        STRIP,
        &mut Rng::seeded(dj::daily_seed(seed)),
    ))
}

/// A collection's strip: its albums from A to Z, spread evenly (dj::spread_albums).
pub fn collection(conn: &Connection, id: i64) -> rusqlite::Result<Vec<String>> {
    let albums: Vec<(String, String, String, String)> = conn
        .prepare_cached(
            "SELECT sortkey, artist, k, thumb FROM (
               SELECT coalesce(d.release_id, d.folder) AS k,
                      lower(coalesce(min(d.albumartistsort), min(d.albumartist), '')) || ' ' || lower(coalesce(min(d.album), '')) AS sortkey,
                      coalesce(min(d.albumartist), '') AS artist,
                      (SELECT '/thumb/' || c.folder || '?v=' || substr(c.fingerprint, 1, 8) FROM disc c
                        WHERE coalesce(c.release_id, c.folder) = coalesce(d.release_id, d.folder) AND c.cover IS NOT NULL
                        ORDER BY c.medium LIMIT 1) AS thumb
               FROM collection_album ca JOIN disc d ON coalesce(d.release_id, d.folder) = ca.album_key
               WHERE ca.collection_id = ? GROUP BY k)
             WHERE thumb IS NOT NULL",
        )?
        .query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(dj::spread_albums(&albums, STRIP))
}

/// A station's strip: its collections by share.
pub fn station(
    conn: &Connection,
    likes: &Likes,
    id: i64,
    sources: &[(i64, u32)],
) -> rusqlite::Result<Vec<String>> {
    sample(
        conn,
        likes,
        sources,
        &format!("station:{id}"),
        &format!("station:{id}"),
    )
}

/// A playlist's strip: its albums in order, artists spaced.
pub fn playlist(conn: &Connection, items: &[Item]) -> rusqlite::Result<Vec<String>> {
    let mut albums = Vec::new();
    let mut stmt = conn.prepare_cached(
        "SELECT coalesce(d.release_id, d.folder), coalesce(d.albumartist, '') FROM track t JOIN disc d ON d.folder = t.folder WHERE t.id = ?",
    )?;
    for i in items {
        let Some(cover) = &i.cover else { continue };
        let (key, artist): (String, String) =
            stmt.query_row([&i.id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        albums.push((key, artist, cover.clone()));
    }
    Ok(dj::spaced_in_order(&albums, STRIP))
}
