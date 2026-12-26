mod config;
mod db;
mod inventory;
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
        Command::Status => status(&conn)?,
        Command::Flags { code, all } => flags(&conn, code.as_deref(), all)?,
    }
    Ok(())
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
