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
];

pub fn open(path: &Path) -> Result<Connection> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let mut conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;")?;
    migrate(&mut conn)?;
    Ok(conn)
}

fn migrate(conn: &mut Connection) -> Result<()> {
    let done: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    for (i, sql) in MIGRATIONS.iter().enumerate().skip(done as usize) {
        let tx = conn.transaction()?;
        tx.execute_batch(sql).with_context(|| format!("migration {}", i + 1))?;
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
        let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v as usize, super::MIGRATIONS.len());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
