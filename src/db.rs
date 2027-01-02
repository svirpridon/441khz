use anyhow::{Context, Result};
use rusqlite::Connection;
use std::path::Path;

/// Schema migrations, applied in order. `PRAGMA user_version` records how many ran.
/// Append only: never edit a migration that has shipped.
const MIGRATIONS: &[&str] = &[
    // 1: source-side bookkeeping for `inventory`.
    r#"
    CREATE TABLE source_folder (
        path        TEXT PRIMARY KEY,        -- relative to KHZ_SOURCE
        fingerprint TEXT NOT NULL,           -- file names, sizes, mtimes
        scanned_at  TEXT NOT NULL DEFAULT (datetime('now'))
    );
    CREATE TABLE source_disc (
        id              INTEGER PRIMARY KEY,
        folder          TEXT NOT NULL REFERENCES source_folder(path) ON DELETE CASCADE,
        disc_in_folder  INTEGER NOT NULL,    -- 1-based, after splitting
        disc_label      TEXT,                -- disc number as tagged/named, if any
        toc             TEXT,                -- MusicBrainz toc param, if known
        toc_source      TEXT,                -- 'cdtoc' | 'samples'
        discid          TEXT,
        mb_album_id     TEXT,                -- existing MUSICBRAINZ_ALBUMID tag
        album           TEXT,
        artist          TEXT,
        UNIQUE (folder, disc_in_folder)
    );
    CREATE INDEX source_disc_discid ON source_disc(discid);
    CREATE TABLE source_track (
        disc_id   INTEGER NOT NULL REFERENCES source_disc(id) ON DELETE CASCADE,
        position  INTEGER NOT NULL,          -- 1-based order on the disc
        path      TEXT NOT NULL,             -- relative to KHZ_SOURCE
        format    TEXT NOT NULL,             -- 'flac', 'mp3', ...
        samples   INTEGER,                   -- FLAC only
        tags      TEXT NOT NULL,             -- JSON {KEY: [values]}
        PRIMARY KEY (disc_id, position)
    );
    CREATE TABLE flag (
        id          INTEGER PRIMARY KEY,
        disc_id     INTEGER NOT NULL REFERENCES source_disc(id) ON DELETE CASCADE,
        code        TEXT NOT NULL,
        blocking    INTEGER NOT NULL,
        detail      TEXT NOT NULL,
        created_at  TEXT NOT NULL DEFAULT (datetime('now')),
        resolved_at TEXT
    );
    CREATE INDEX flag_open ON flag(code) WHERE resolved_at IS NULL;
    "#,
    // 2: audio MD5 per track (bit-identical duplicate detection). Clearing fingerprints
    // makes the next inventory re-read every folder to fill it in.
    r#"
    ALTER TABLE source_track ADD COLUMN audio_md5 TEXT;
    CREATE INDEX source_track_md5 ON source_track(audio_md5);
    UPDATE source_folder SET fingerprint = '';
    "#,
    // 3: MusicBrainz response cache and identification plans.
    r#"
    CREATE TABLE mb_cache (
        url        TEXT PRIMARY KEY,
        status     INTEGER NOT NULL,         -- HTTP status (200, 404, ...)
        body       TEXT,
        fetched_at TEXT NOT NULL DEFAULT (datetime('now'))
    );
    -- A plan says which source files make up one library disc and what release/medium
    -- they are. Most plans cover one inventory disc; Repair plans may regroup files.
    CREATE TABLE plan (
        id          INTEGER PRIMARY KEY,
        disc_id     INTEGER REFERENCES source_disc(id) ON DELETE CASCADE,
        release_id  TEXT,                    -- MusicBrainz release MBID (NULL: keep tags)
        medium      INTEGER,                 -- 1-based medium position in the release
        discid      TEXT,                    -- Disc ID of the assembled files, if a CD
        via         TEXT NOT NULL,           -- existing | exact | fuzzy | repair | human | tags
        score       REAL,
        created_at  TEXT NOT NULL DEFAULT (datetime('now'))
    );
    CREATE INDEX plan_disc ON plan(disc_id);
    CREATE TABLE plan_track (
        plan_id   INTEGER NOT NULL REFERENCES plan(id) ON DELETE CASCADE,
        position  INTEGER NOT NULL,          -- track position on the medium
        path      TEXT NOT NULL,             -- source file, relative to KHZ_SOURCE
        PRIMARY KEY (plan_id, position)
    );
    "#,
    // 4: log of automatic fixes, shown (and undoable) on the Review page.
    r#"
    CREATE TABLE autofix (
        id         INTEGER PRIMARY KEY,
        disc_id    INTEGER REFERENCES source_disc(id) ON DELETE CASCADE,
        kind       TEXT NOT NULL,            -- regrouped | duplicate_disc | replaygain | ...
        detail     TEXT NOT NULL,
        created_at TEXT NOT NULL DEFAULT (datetime('now')),
        undone_at  TEXT
    );
    "#,
    // 5: what has been written to the library (one row per library folder, plus
    // "duplicate:" rows for source discs skipped as copies of an imported disc).
    r#"
    CREATE TABLE import (
        folder      TEXT PRIMARY KEY,        -- relative to KHZ_LIBRARY
        plan_id     INTEGER REFERENCES plan(id) ON DELETE SET NULL,
        disc_id     INTEGER REFERENCES source_disc(id) ON DELETE SET NULL,
        source      TEXT NOT NULL,           -- source folder, for humans
        imported_at TEXT NOT NULL DEFAULT (datetime('now'))
    );
    "#,
    // 6: inventory no longer flags missing genre/ReplayGain (import fixes them).
    "DELETE FROM flag WHERE code IN ('no_genre', 'no_replaygain') AND resolved_at IS NULL;",
    // 7: the library index, rebuilt from library files and splits.json by `khz scan`.
    r#"
    CREATE TABLE disc (
        folder           TEXT PRIMARY KEY,   -- relative to KHZ_LIBRARY, e.g. cd/<discid>
        media            TEXT NOT NULL,      -- cd | vinyl | tape | digital
        discid           TEXT,
        release_id       TEXT,
        release_group_id TEXT,
        medium           INTEGER,
        album            TEXT,
        albumartist      TEXT,
        date             TEXT,
        cover            TEXT,               -- cover image file name, if any
        fingerprint      TEXT NOT NULL,      -- file names, sizes, mtimes
        scanned_at       TEXT NOT NULL DEFAULT (datetime('now'))
    );
    -- One row per playable track: a whole file, or one segment of a split file (D12).
    CREATE TABLE track (
        id           TEXT PRIMARY KEY,       -- <folder>/<NN>, or <folder>/<NN>.<segment>
        folder       TEXT NOT NULL REFERENCES disc(folder) ON DELETE CASCADE,
        position     INTEGER NOT NULL,       -- track number on the disc (file NN)
        segment      INTEGER,                -- 1-based segment of a split file; NULL = whole file
        file         TEXT NOT NULL,          -- relative to KHZ_LIBRARY
        start_sample INTEGER,                -- NULL = start of file
        end_sample   INTEGER,                -- NULL = end of file
        samples      INTEGER,                -- length of this track in samples
        sample_rate  INTEGER,
        title        TEXT,
        artist       TEXT,
        recording_id TEXT,
        work_id      TEXT,
        tags         TEXT NOT NULL           -- JSON {KEY: [values]} of the file
    );
    CREATE INDEX track_folder ON track(folder, position, segment);
    CREATE INDEX track_recording ON track(recording_id);
    "#,
    // 8: web logins. Phase 3 adds more users without changing this.
    r#"
    CREATE TABLE user (
        id            INTEGER PRIMARY KEY,
        name          TEXT NOT NULL UNIQUE,
        password_hash TEXT NOT NULL,         -- argon2 PHC string
        admin         INTEGER NOT NULL DEFAULT 0,
        created_at    TEXT NOT NULL DEFAULT (datetime('now'))
    );
    CREATE TABLE session (
        token      TEXT PRIMARY KEY,         -- random, 256 bits, hex
        user_id    INTEGER NOT NULL REFERENCES user(id) ON DELETE CASCADE,
        created_at TEXT NOT NULL DEFAULT (datetime('now')),
        last_seen  TEXT NOT NULL DEFAULT (datetime('now'))
    );
    "#,
    // 9: browse by artist (sorted properly) and genre. Clearing fingerprints makes the
    // next scan re-read every folder to fill these in.
    r#"
    ALTER TABLE disc ADD COLUMN albumartistsort TEXT;
    CREATE TABLE disc_genre (
        folder TEXT NOT NULL REFERENCES disc(folder) ON DELETE CASCADE,
        genre  TEXT NOT NULL COLLATE NOCASE,
        PRIMARY KEY (folder, genre)
    );
    CREATE INDEX disc_genre_genre ON disc_genre(genre);
    UPDATE disc SET fingerprint = '';
    "#,
    // 10: how a flag was closed (matched | kept_tags | ignored), for the Review page.
    "ALTER TABLE flag ADD COLUMN resolution TEXT;",
    // 11: one MusicBrainz request clock for every process sharing this database (CLI,
    // container, web server). MusicBrainz limits per IP, not per process.
    r#"
    CREATE TABLE mb_clock (
        id      INTEGER PRIMARY KEY CHECK (id = 1),
        next_at REAL NOT NULL                -- unix seconds: earliest time for the next request
    );
    INSERT INTO mb_clock (id, next_at) VALUES (1, 0);
    "#,
    // 12: collections: chosen sets of albums. Owned by a user (who edits it) or public
    // (owner NULL: anyone edits). Everyone sees and plays every collection.
    r#"
    CREATE TABLE collection (
        id         INTEGER PRIMARY KEY,
        name       TEXT NOT NULL,
        owner      INTEGER REFERENCES user(id) ON DELETE SET NULL,
        created_at TEXT NOT NULL DEFAULT (datetime('now'))
    );
    CREATE TABLE collection_album (
        collection_id INTEGER NOT NULL REFERENCES collection(id) ON DELETE CASCADE,
        album_key     TEXT NOT NULL,         -- release MBID, or library folder when none
        added_at      TEXT NOT NULL DEFAULT (datetime('now')),
        PRIMARY KEY (collection_id, album_key)
    );
    CREATE INDEX collection_album_key ON collection_album(album_key);
    "#,
    // 13: the guided collection builder's other answers ("not for this collection",
    // "ask me later"). "Yes" is membership in collection_album.
    r#"
    CREATE TABLE collection_review (
        collection_id INTEGER NOT NULL REFERENCES collection(id) ON DELETE CASCADE,
        album_key     TEXT NOT NULL,
        decision      TEXT NOT NULL CHECK (decision IN ('no', 'later')),
        decided_at    TEXT NOT NULL DEFAULT (datetime('now')),
        PRIMARY KEY (collection_id, album_key)
    );
    "#,
    // 14: each user's guided-builder session, for "continue building" in the header and to
    // put albums imported after it started first.
    r#"
    CREATE TABLE guide_session (
        user_id       INTEGER PRIMARY KEY REFERENCES user(id) ON DELETE CASCADE,
        collection_id INTEGER NOT NULL REFERENCES collection(id) ON DELETE CASCADE,
        from_id       INTEGER REFERENCES collection(id) ON DELETE SET NULL,
        started_at    TEXT NOT NULL DEFAULT (datetime('now')),
        updated_at    TEXT NOT NULL DEFAULT (datetime('now'))
    );
    "#,
    // 15: guides belong to collections, not sessions. A guided collection has a source
    // (NULL source_id = the whole library); "new" means arrived in the source after
    // guide_since; guide_snooze hides it from the header until something newer arrives.
    // Every user gets a main "My music" collection, guided from the library.
    r#"
    ALTER TABLE collection ADD COLUMN guided INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE collection ADD COLUMN source_id INTEGER REFERENCES collection(id) ON DELETE SET NULL;
    ALTER TABLE collection ADD COLUMN guide_since TEXT;
    ALTER TABLE collection ADD COLUMN guide_snooze TEXT;
    ALTER TABLE collection ADD COLUMN main INTEGER NOT NULL DEFAULT 0;
    UPDATE collection SET guided = 1, guide_since = coalesce(guide_since, created_at),
           source_id = (SELECT g.from_id FROM guide_session g WHERE g.collection_id = collection.id LIMIT 1)
     WHERE id IN (SELECT collection_id FROM guide_session);
    DROP TABLE guide_session;
    -- A user's main collection: the one they were already guiding from the whole library,
    -- else one called "my music", else a new "My music" below.
    UPDATE collection SET main = 1
     WHERE owner IS NOT NULL AND guided = 1 AND source_id IS NULL
       AND id = (SELECT min(c.id) FROM collection c WHERE c.owner = collection.owner AND c.guided = 1 AND c.source_id IS NULL);
    UPDATE collection SET main = 1, guided = 1, guide_since = coalesce(guide_since, created_at)
     WHERE owner IS NOT NULL AND lower(trim(name)) = 'my music'
       AND NOT EXISTS (SELECT 1 FROM collection m WHERE m.owner = collection.owner AND m.main = 1)
       AND id = (SELECT min(c.id) FROM collection c WHERE c.owner = collection.owner AND lower(trim(c.name)) = 'my music');
    INSERT INTO collection (name, owner, main, guided, guide_since)
    SELECT 'My music', u.id, 1, 1, datetime('now') FROM user u
     WHERE NOT EXISTS (SELECT 1 FROM collection c WHERE c.owner = u.id AND c.main = 1);
    "#,
    // 16: the listening log (Phase 3). Raw facts from a player; the DJ weighs them later.
    // `uuid` is made by the client, so a re-sent batch is harmless. `file`,
    // `start_sample` and `recording_id` are what the track was when it played (track IDs
    // change when a file is split later).
    r#"
    CREATE TABLE event (
        uuid         TEXT PRIMARY KEY,
        user_id      INTEGER NOT NULL REFERENCES user(id) ON DELETE CASCADE,
        kind         TEXT NOT NULL CHECK (kind IN ('start', 'complete', 'skip', 'restart', 'back', 'return')),
        track_id     TEXT NOT NULL,
        file         TEXT,
        start_sample INTEGER,
        recording_id TEXT,
        position_s   REAL,                   -- where in the track it happened
        duration_s   REAL,
        at           TEXT NOT NULL,          -- client clock, UTC
        received_at  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
        device       TEXT,
        source       TEXT NOT NULL DEFAULT 'web',   -- web | sonos | phone
        context      TEXT                    -- what it was played from, e.g. /album/<key>
    );
    CREATE INDEX event_user_at ON event(user_id, at);
    CREATE INDEX event_recording ON event(recording_id);
    "#,
    // 17: 👍/👎 per user. `subject` is `rec:<recording MBID>`, so a rating follows the
    // recording onto every album it appears on, or `track:<file>#<start sample>` for a
    // track without one. No row = no opinion.
    r#"
    CREATE TABLE rating (
        user_id INTEGER NOT NULL REFERENCES user(id) ON DELETE CASCADE,
        subject TEXT NOT NULL,
        value   INTEGER NOT NULL CHECK (value IN (-1, 1)),
        at      TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
        PRIMARY KEY (user_id, subject)
    );
    "#,
    // 18: DJ stations (Phase 4): ordered collections, each with a share of the picks.
    // Ratings gain a scope: '' (general), 'collection:<id>' or 'station:<id>'. The DJ
    // uses the most specific one there is. Existing ratings become general.
    r#"
    CREATE TABLE station (
        id         INTEGER PRIMARY KEY,
        name       TEXT NOT NULL,
        owner      INTEGER NOT NULL REFERENCES user(id) ON DELETE CASCADE,
        created_at TEXT NOT NULL DEFAULT (datetime('now'))
    );
    CREATE TABLE station_source (
        station_id    INTEGER NOT NULL REFERENCES station(id) ON DELETE CASCADE,
        collection_id INTEGER NOT NULL REFERENCES collection(id) ON DELETE CASCADE,
        position      INTEGER NOT NULL,      -- 0 = top
        share         INTEGER NOT NULL CHECK (share > 0),
        PRIMARY KEY (station_id, collection_id)
    );
    CREATE TABLE rating_scoped (
        user_id INTEGER NOT NULL REFERENCES user(id) ON DELETE CASCADE,
        scope   TEXT NOT NULL DEFAULT '',
        subject TEXT NOT NULL,
        value   INTEGER NOT NULL CHECK (value IN (-1, 1)),
        at      TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
        PRIMARY KEY (user_id, scope, subject)
    );
    INSERT INTO rating_scoped (user_id, subject, value, at) SELECT user_id, subject, value, at FROM rating;
    DROP TABLE rating;
    ALTER TABLE rating_scoped RENAME TO rating;
    CREATE TRIGGER station_ratings_gone AFTER DELETE ON station
    BEGIN DELETE FROM rating WHERE scope = 'station:' || old.id; END;
    CREATE TRIGGER collection_ratings_gone AFTER DELETE ON collection
    BEGIN DELETE FROM rating WHERE scope = 'collection:' || old.id; END;
    "#,
    // 19: Sonos accounts (Phase 5). Adding 441khz in the Sonos app gets a link code; you
    // confirm it signed in on our /sonos/link page; Sonos then collects a token, which it
    // sends with every request. Only a hash of the token is kept.
    r#"
    CREATE TABLE sonos_link_code (
        code       TEXT PRIMARY KEY,
        device     TEXT NOT NULL,            -- secret Sonos echoes back (linkDeviceId)
        household  TEXT NOT NULL,
        user_id    INTEGER REFERENCES user(id) ON DELETE CASCADE,  -- set when confirmed
        created_at TEXT NOT NULL DEFAULT (datetime('now'))
    );
    CREATE TABLE sonos_link (
        token_hash TEXT PRIMARY KEY,         -- SHA-1 of the token, hex
        user_id    INTEGER NOT NULL REFERENCES user(id) ON DELETE CASCADE,
        household  TEXT NOT NULL,
        created_at TEXT NOT NULL DEFAULT (datetime('now')),
        last_used  TEXT
    );
    "#,
    // 20: Sonos cloud queues (Phase 5). One per room: the speaker playing a station asks
    // us for its upcoming songs, so what's coming lives here, where the DJ tops it up and
    // the web UI can show and change it.
    r#"
    CREATE TABLE sonos_queue (
        id         INTEGER PRIMARY KEY,
        player     TEXT NOT NULL UNIQUE,     -- playback session: RINCON_<speaker>:<session>
        user_id    INTEGER NOT NULL REFERENCES user(id) ON DELETE CASCADE,
        container  TEXT NOT NULL,            -- what's playing, e.g. smapicontainer:3
        version    INTEGER NOT NULL DEFAULT 1,   -- bumped when the queue changes under the speaker
        current    INTEGER,                  -- sonos_queue_item.id the speaker is on
        dropped    INTEGER NOT NULL DEFAULT 0,   -- items forgotten off the front
        updated_at TEXT NOT NULL DEFAULT (datetime('now'))
    );
    CREATE TABLE sonos_queue_item (
        id       INTEGER PRIMARY KEY AUTOINCREMENT,  -- the speaker sees it as q<id>; never reused
        queue_id INTEGER NOT NULL REFERENCES sonos_queue(id) ON DELETE CASCADE,
        pos      INTEGER NOT NULL,           -- order in the queue
        track_id TEXT NOT NULL
    );
    CREATE INDEX sonos_queue_item_order ON sonos_queue_item(queue_id, pos);
    "#,
    // 21: how a Sonos household knows a linked account: the service ID and the account's
    // serial number, seen when a room plays from 441khz. Starting a station from the web
    // needs both.
    r#"
    ALTER TABLE sonos_link ADD COLUMN sid INTEGER;
    ALTER TABLE sonos_link ADD COLUMN serial INTEGER;
    "#,
    // 22: covers found for albums without one (`khz covers`, Review → Covers), waiting for
    // a yes or no. An album is `coalesce(release_id, folder)`, as on its page.
    r#"
    CREATE TABLE cover_candidate (
        id         INTEGER PRIMARY KEY,
        album      TEXT NOT NULL,
        url        TEXT NOT NULL,              -- the image to save (about 1200 px)
        thumb      TEXT NOT NULL,              -- a small one for the review page
        source     TEXT NOT NULL,              -- release | release_group | other_release | search
        note       TEXT NOT NULL,              -- where it came from, in words
        status     TEXT NOT NULL DEFAULT 'new', -- new | used | rejected
        created_at TEXT NOT NULL DEFAULT (datetime('now')),
        UNIQUE (album, url)
    );
    CREATE TABLE cover_search (
        album       TEXT PRIMARY KEY,
        searched_at TEXT NOT NULL DEFAULT (datetime('now')),
        found       INTEGER NOT NULL
    );
    "#,
    // 23: API tokens for the MCP endpoint (`khz user token`); only a hash is kept.
    r#"
    CREATE TABLE api_token (
        id         INTEGER PRIMARY KEY,
        token_hash TEXT NOT NULL UNIQUE,     -- SHA-256 hex of the token
        user_id    INTEGER NOT NULL REFERENCES user(id) ON DELETE CASCADE,
        label      TEXT NOT NULL,
        created_at TEXT NOT NULL DEFAULT (datetime('now')),
        last_used  TEXT
    );
    "#,
    // 24: fixes proposed for an album (through the MCP endpoint), each waiting for a yes or
    // no on Review → Cards. Covers proposed stay in cover_candidate. Notes were flags
    // ('note') until now; the few there were go.
    r#"
    CREATE TABLE proposal (
        id         INTEGER PRIMARY KEY,
        album      TEXT NOT NULL,              -- coalesce(release_id, folder), as on its page
        disc_id    INTEGER REFERENCES source_disc(id) ON DELETE CASCADE, -- match | keep_tags
        kind       TEXT NOT NULL,              -- match | keep_tags | note
        release_id TEXT,                       -- match
        medium     INTEGER,                    -- match
        data       TEXT NOT NULL DEFAULT '{}', -- match: the release as MusicBrainz had it
        reason     TEXT NOT NULL,
        author     TEXT NOT NULL,
        status     TEXT NOT NULL DEFAULT 'new', -- new | accepted | rejected
        created_at TEXT NOT NULL DEFAULT (datetime('now')),
        decided_at TEXT
    );
    CREATE INDEX proposal_new ON proposal(album) WHERE status = 'new';
    DELETE FROM flag WHERE code = 'note';
    "#,
    // 25: cards on Review → Cards put off with Later, asked again after everything else
    // (oldest first). What's on the card stays waiting.
    r#"
    CREATE TABLE review_later (
        album TEXT PRIMARY KEY,
        at    TEXT NOT NULL DEFAULT (datetime('now'))
    );
    "#,
    // 26: images waiting on Review → Cards, fetched ahead (the Cover Art Archive is slow
    // to answer) and kept only while they wait.
    r#"
    CREATE TABLE remote_image (
        id         INTEGER PRIMARY KEY,
        url        TEXT NOT NULL UNIQUE,
        bytes      BLOB,                 -- the image as fetched; NULL if fetching failed
        error      TEXT,
        fetched_at TEXT NOT NULL DEFAULT (datetime('now'))
    );
    "#,
    // 27: signing in through an OpenID Connect provider (Authelia): sign-ins on their way
    // through the provider, and the provider's subject each user is linked to.
    r#"
    CREATE TABLE oidc_pending (
        state        TEXT PRIMARY KEY,
        nonce        TEXT NOT NULL,
        verifier     TEXT NOT NULL,      -- PKCE
        redirect_uri TEXT NOT NULL,
        next         TEXT NOT NULL,
        created_at   TEXT NOT NULL DEFAULT (datetime('now'))
    );
    ALTER TABLE user ADD COLUMN oidc_subject TEXT;
    CREATE UNIQUE INDEX user_oidc_subject ON user(oidc_subject) WHERE oidc_subject IS NOT NULL;
    "#,
    // 28: link codes the gateway handed out (one Sonos integration for every home) and
    // this home claimed.
    r#"
    ALTER TABLE sonos_link_code ADD COLUMN gateway INTEGER NOT NULL DEFAULT 0;
    "#,
    // 29: "My music" is called the Library in the UI now; main collections still named
    // the old default follow.
    "UPDATE collection SET name = 'Library' WHERE main = 1 AND name = 'My music';",
    // 30: some tracks of an album in a collection. An album with no picks in a collection
    // is all in; with picks, only those tracks. A pick of <folder>/07 also covers its split
    // segments (07.1, 07.2…); picks whose track has gone are ignored, and an album whose
    // picks have all gone counts as whole. `collection_track` is every track a collection
    // plays, for whatever turns a collection into tracks.
    r#"
    CREATE TABLE collection_pick (
        collection_id INTEGER NOT NULL REFERENCES collection(id) ON DELETE CASCADE,
        album_key     TEXT NOT NULL,
        track_id      TEXT NOT NULL,
        PRIMARY KEY (collection_id, track_id)
    );
    CREATE INDEX collection_pick_album ON collection_pick(collection_id, album_key);
    CREATE TRIGGER collection_album_gone AFTER DELETE ON collection_album
    BEGIN DELETE FROM collection_pick WHERE collection_id = old.collection_id AND album_key = old.album_key; END;
    CREATE VIEW collection_track AS
    SELECT ca.collection_id, ca.album_key, t.id AS track_id
    FROM collection_album ca
    JOIN disc d ON coalesce(d.release_id, d.folder) = ca.album_key
    JOIN track t ON t.folder = d.folder
    WHERE NOT EXISTS (
            SELECT 1 FROM collection_pick p
            JOIN disc pd ON coalesce(pd.release_id, pd.folder) = p.album_key
            JOIN track x ON x.folder = pd.folder
              AND (x.id = p.track_id OR (x.id > p.track_id || '.' AND x.id < p.track_id || '/'))
            WHERE p.collection_id = ca.collection_id AND p.album_key = ca.album_key)
       OR EXISTS (
            SELECT 1 FROM collection_pick p
            WHERE p.collection_id = ca.collection_id AND p.album_key = ca.album_key
              AND (t.id = p.track_id OR (t.id > p.track_id || '.' AND t.id < p.track_id || '/')));
    "#,
    // 31: a station is a set of collections, all in one pool; ratings decide what plays, not
    // their order or a share each.
    r#"
    ALTER TABLE station_source DROP COLUMN position;
    ALTER TABLE station_source DROP COLUMN share;
    "#,
    // 32: a fixed list (an album, a playlist, a collection, shuffled or not) sent to a Sonos
    // group from a Play button's menu. The speaker plays it from our cloud queue, like a
    // station, as smapicontainer:l<id>.
    r#"
    CREATE TABLE sonos_list (
        id         INTEGER PRIMARY KEY AUTOINCREMENT,
        user_id    INTEGER NOT NULL REFERENCES user(id) ON DELETE CASCADE,
        title      TEXT NOT NULL,
        context    TEXT NOT NULL,            -- where it was played from, for the listening log
        tracks     TEXT NOT NULL,            -- JSON array of track IDs, in order
        created_at TEXT NOT NULL DEFAULT (datetime('now'))
    );
    "#,
    // 33: a collection made of single songs: it opens as a list of songs, not albums. What
    // it holds is stored the same way (albums, with picks).
    "ALTER TABLE collection ADD COLUMN songs INTEGER NOT NULL DEFAULT 0;",
    // 34: signing in through the gateway: no passwords here any more, nor a provider of
    // our own. A user is whoever the gateway says has `account`. Sonos tokens from before
    // start with an ID the gateway no longer knows, so those systems link again.
    r#"
    ALTER TABLE user DROP COLUMN password_hash;
    DROP INDEX user_oidc_subject;
    ALTER TABLE user DROP COLUMN oidc_subject;
    DROP TABLE oidc_pending;
    ALTER TABLE user ADD COLUMN account TEXT;               -- their account at the gateway
    ALTER TABLE user ADD COLUMN email TEXT;                 -- what they sign in with there
    ALTER TABLE user ADD COLUMN invited INTEGER NOT NULL DEFAULT 0; -- waiting for someone
    CREATE UNIQUE INDEX user_account ON user(account) WHERE account IS NOT NULL;
    CREATE TABLE gateway (                   -- this server, as each gateway knows it
        url    TEXT PRIMARY KEY,
        server TEXT NOT NULL,                -- its ID there; Sonos tokens start with it
        key    TEXT NOT NULL,
        name   TEXT NOT NULL
    );
    CREATE TABLE sign_in_address (           -- where the gateway may send people back to
        origin TEXT PRIMARY KEY
    );
    CREATE TABLE signin_link (               -- `khz user signin-link`: in without the gateway
        hash    TEXT PRIMARY KEY,
        user_id INTEGER NOT NULL REFERENCES user(id) ON DELETE CASCADE,
        expires INTEGER NOT NULL
    );
    DELETE FROM sonos_link;
    DELETE FROM sonos_link_code;
    "#,
    // 35: a provider of our own again (`[oidc]` in the settings), beside the gateway: who
    // each user is there, as `<issuer> <subject>`.
    r#"
    ALTER TABLE user ADD COLUMN oidc TEXT;
    CREATE UNIQUE INDEX user_oidc ON user(oidc) WHERE oidc IS NOT NULL;
    "#,
];

pub fn open(path: &Path) -> Result<Connection> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let mut conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON; PRAGMA busy_timeout=10000;",
    )?;
    migrate(&mut conn)?;
    Ok(conn)
}

/// Open an already-migrated database (the server, per request).
pub fn connect(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
    conn.execute_batch("PRAGMA foreign_keys=ON; PRAGMA busy_timeout=10000;")?;
    Ok(conn)
}

fn migrate(conn: &mut Connection) -> Result<()> {
    let done: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    for (i, sql) in MIGRATIONS.iter().enumerate().skip(done as usize) {
        let tx = conn.transaction()?;
        tx.execute_batch(sql)
            .with_context(|| format!("migration {}", i + 1))?;
        tx.pragma_update(None, "user_version", (i + 1) as i64)?;
        tx.commit()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn migrations_apply_and_are_idempotent() {
        let dir = std::env::temp_dir().join(format!("khz-db-test-{}", std::process::id()));
        let path = dir.join("t.db");
        super::open(&path).unwrap();
        let conn = super::open(&path).unwrap();
        let v: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v as usize, super::MIGRATIONS.len());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
