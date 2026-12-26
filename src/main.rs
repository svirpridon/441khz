mod config;
mod db;
mod identify;
mod import;
mod inventory;
mod matching;
mod mb;
mod repair;
mod replaygain;
mod source;
mod toc;

use anyhow::Result;
use clap::{Parser, Subcommand};
use rusqlite::Connection;

/// 441khz: a CD-centric music library.
#[derive(Parser)]
#[command(name = "khz", version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Walk the source rips, split folders into discs, compute TOCs and Disc IDs. No network.
    Inventory,
    /// Decide each disc's MusicBrainz release, or flag it. Resumable; responses are cached.
    Identify {
        /// Stop after this many discs.
        #[arg(long)]
        limit: Option<usize>,
        /// Only folders listed in this file (one path per line, relative to KHZ_SOURCE).
        #[arg(long)]
        folders: Option<std::path::PathBuf>,
        /// Re-decide discs that already have an automatic plan.
        #[arg(long)]
        redo: bool,
    },
    /// Write planned discs into the library: reflink, tags, cover art, ReplayGain.
    Import {
        /// Show what would be written without touching the library.
        #[arg(long)]
        dry_run: bool,
        /// Stop after this many discs.
        #[arg(long)]
        limit: Option<usize>,
        /// Only folders listed in this file (one path per line, relative to KHZ_SOURCE).
        #[arg(long)]
        folders: Option<std::path::PathBuf>,
    },
    /// Show counts per stage and per flag.
    Status,
    /// List open flags.
    Flags {
        /// Only this flag code (e.g. bad_tracks, not_cd, duplicate_disc).
        #[arg(long)]
        code: Option<String>,
        /// Include advisory flags (no_genre, no_replaygain).
        #[arg(long)]
        all: bool,
    },
}

fn main() -> Result<()> {
    // Exit quietly when piped into `head` and friends instead of panicking on EPIPE.
    std::panic::set_hook(Box::new(|info| {
        let msg = info.to_string();
        if msg.contains("Broken pipe") {
            std::process::exit(0);
        }
        eprintln!("{msg}");
    }));
    let cli = Cli::parse();
    let cfg = config::Config::from_env();
    let mut conn = db::open(&cfg.db_path())?;
    match cli.command {
        Command::Inventory => {
            eprintln!("inventory of {} (library {} excluded)", cfg.source.display(), cfg.library.display());
            let s = inventory::run(&cfg, &mut conn)?;
            println!(
                "{} folders seen, {} scanned, {} removed, {} discs added, {} unreadable files",
                s.folders_seen, s.folders_scanned, s.folders_removed, s.discs_added, s.read_errors
            );
            status(&conn)?;
        }
        Command::Identify { limit, folders, redo } => {
            let folders = read_folders(folders)?;
            let mut mb = mb::Mb::new();
            let s = identify::run(&mut conn, &mut mb, &identify::Options { limit, folders, redo })?;
            for (k, n) in &s.outcomes {
                println!("{k:<30} {n:>5}");
            }
            let r = repair::run(&mut conn, &mut mb)?;
            println!(
                "repair: {} of {} groups regrouped into {} plans; {} files placed, {} left flagged",
                r.repaired_groups, r.groups, r.plans, r.files_placed, r.files_left
            );
            println!("{} MusicBrainz requests ({} throttled), {} cache hits", mb.requests, mb.throttled, mb.cache_hits);
        }
        Command::Import { dry_run, limit, folders } => {
            let folders = read_folders(folders)?;
            let mut mb = mb::Mb::new();
            let s = import::run(&cfg, &mut conn, &mut mb, &import::Options { dry_run, limit, folders })?;
            println!(
                "imported {} discs ({} with original tags), {} duplicates skipped, ReplayGain computed for {}, {} covers, {} without cover",
                s.imported, s.kept_tags, s.duplicates, s.replaygain, s.covers, s.no_cover
            );
        }
        Command::Status => status(&conn)?,
        Command::Flags { code, all } => flags(&conn, code.as_deref(), all)?,
    }
    Ok(())
}

fn read_folders(path: Option<std::path::PathBuf>) -> Result<Option<Vec<String>>> {
    Ok(match path {
        Some(p) => Some(std::fs::read_to_string(p)?.lines().map(str::to_string).filter(|l| !l.is_empty()).collect()),
        None => None,
    })
}

fn status(conn: &Connection) -> Result<()> {
    let one = |sql: &str| -> Result<i64> { Ok(conn.query_row(sql, [], |r| r.get(0))?) };
    println!("source folders: {}", one("SELECT count(*) FROM source_folder")?);
    println!("source discs:   {}", one("SELECT count(*) FROM source_disc")?);
    println!(
        "  with Disc ID: {} (from CDTOC {}, from samples {})",
        one("SELECT count(*) FROM source_disc WHERE discid IS NOT NULL")?,
        one("SELECT count(*) FROM source_disc WHERE toc_source = 'cdtoc'")?,
        one("SELECT count(*) FROM source_disc WHERE toc_source = 'samples'")?,
    );
    println!("  with existing MB album ID: {}", one("SELECT count(*) FROM source_disc WHERE mb_album_id IS NOT NULL")?);
    println!(
        "planned discs: {} ({})",
        one("SELECT count(DISTINCT disc_id) FROM plan")?,
        conn.prepare("SELECT via || ' ' || count(*) FROM plan GROUP BY via ORDER BY count(*) DESC")?
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .join(", ")
    );
    println!("open flags (discs):");
    let mut stmt = conn.prepare(
        "SELECT code, blocking, count(DISTINCT disc_id) FROM flag WHERE resolved_at IS NULL
         GROUP BY code ORDER BY blocking DESC, count(*) DESC",
    )?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?, r.get::<_, i64>(2)?)))?;
    for row in rows {
        let (code, blocking, n) = row?;
        println!("  {:<16} {:>5}  {}", code, n, if blocking { "blocking" } else { "advisory" });
    }
    Ok(())
}

fn flags(conn: &Connection, code: Option<&str>, all: bool) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT f.code, d.folder, d.disc_in_folder, f.detail FROM flag f JOIN source_disc d ON d.id = f.disc_id
         WHERE f.resolved_at IS NULL AND (?1 IS NULL OR f.code = ?1) AND (?2 OR f.blocking)
         ORDER BY f.blocking DESC, f.code, d.folder, d.disc_in_folder",
    )?;
    let rows = stmt.query_map(rusqlite::params![code, all || code.is_some()], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, String>(3)?))
    })?;
    for row in rows {
        let (code, folder, disc, detail) = row?;
        println!("{code:<15} {folder} [disc {disc}]\n                {detail}");
    }
    Ok(())
}
