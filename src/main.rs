mod config;
mod covers;
mod db;
mod dj;
mod identify;
mod import;
mod inventory;
mod manual;
mod matching;
mod mb;
mod playlist;
mod repair;
mod replaygain;
mod scan;
mod source;
mod toc;
mod upnp;
mod version;
mod web;

use anyhow::Result;
use clap::{Parser, Subcommand};
use rusqlite::Connection;

/// 441khz: a CD-centric music library.
#[derive(Parser)]
#[command(name = "khz", version = version::VERSION, long_version = version::long())]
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
    /// Pin a source disc to a MusicBrainz release (the human decision); `import` applies it.
    Match {
        /// Source disc number (as `khz flags` shows it, e.g. 12), source folder, or library folder (cd/<discid>).
        disc: String,
        /// MusicBrainz release URL or MBID.
        release: String,
        /// Medium (disc) of the release; needed when several have the same track count.
        #[arg(long)]
        medium: Option<u32>,
        /// Which disc of a multi-disc source folder.
        #[arg(long = "disc")]
        disc_in_folder: Option<u32>,
    },
    /// Rebuild the library index from library files and splits.json; check it against imports.
    Scan {
        /// Re-read every folder, not just changed ones.
        #[arg(long)]
        full: bool,
    },
    /// Run the web UI.
    Serve {
        /// Address to listen on (default: `listen` in the settings, or 0.0.0.0:4410).
        #[arg(long)]
        listen: Option<String>,
    },
    /// Manage web logins.
    #[command(subcommand)]
    User(UserCommand),
    /// Look for covers for albums without one (Cover Art Archive: the release, its release
    /// group, other releases of it; a name search for unmatched albums). Found covers wait
    /// on Review → Covers; nothing is applied here.
    Covers {
        /// Stop after this many albums.
        #[arg(long)]
        limit: Option<usize>,
        /// Search albums searched before, too.
        #[arg(long)]
        again: bool,
    },
    /// Make a key that lets servers use the gateway (docs/deploy.md). Prints the key, for
    /// KHZ_GATEWAY_KEY, and the entry for the gateway's HOME_KEYS secret.
    GatewayKey,
    /// One-off: rename library folders to the current layout (`diskid-<discid>`), then rescan.
    Relayout,
    /// Undo Repair placements today's rules reject (a whole CD imported in part), so
    /// identify / import can redo those discs.
    RepairUndo {
        #[arg(long)]
        dry_run: bool,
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

#[derive(Subcommand)]
enum UserCommand {
    /// Create a user, or reset their password. Reads the password from stdin.
    Add {
        name: String,
        /// Make the user an admin.
        #[arg(long)]
        admin: bool,
    },
    /// Make an API token for an admin, for the MCP endpoint (/mcp). Printed once; only a
    /// hash is kept.
    Token {
        name: String,
        /// What it's for, as shown by `khz user tokens`.
        #[arg(long, default_value = "mcp")]
        label: String,
    },
    /// List API tokens.
    Tokens,
    /// Revoke an API token by its id (from `khz user tokens`).
    Revoke { id: i64 },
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
    let cfg = config::Config::load()?;
    mb::set_contact(cfg.musicbrainz_contact.clone());
    let mut conn = db::open(&cfg.db_path())?;
    match cli.command {
        Command::Inventory => {
            eprintln!(
                "inventory of {} (library {} excluded)",
                cfg.source.display(),
                cfg.library.display()
            );
            let s = inventory::run(&cfg, &mut conn)?;
            println!(
                "{} folders seen, {} scanned, {} removed, {} discs added, {} unreadable files",
                s.folders_seen, s.folders_scanned, s.folders_removed, s.discs_added, s.read_errors
            );
            status(&conn)?;
        }
        Command::Identify {
            limit,
            folders,
            redo,
        } => {
            let folders = read_folders(folders)?;
            let mut mb = mb::Mb::new();
            let s = identify::run(
                &mut conn,
                &mut mb,
                &identify::Options {
                    limit,
                    folders,
                    redo,
                },
            )?;
            for (k, n) in &s.outcomes {
                println!("{k:<30} {n:>5}");
            }
            let r = repair::run(&mut conn, &mut mb)?;
            println!(
                "repair: {} of {} groups regrouped into {} plans; {} files placed, {} left flagged",
                r.repaired_groups, r.groups, r.plans, r.files_placed, r.files_left
            );
            println!(
                "{} MusicBrainz requests ({} throttled), {} cache hits",
                mb.requests, mb.throttled, mb.cache_hits
            );
        }
        Command::Import {
            dry_run,
            limit,
            folders,
        } => {
            let folders = read_folders(folders)?;
            let mut mb = mb::Mb::new();
            let s = import::run(
                &cfg,
                &mut conn,
                &mut mb,
                &import::Options {
                    dry_run,
                    limit,
                    folders,
                },
            )?;
            println!(
                "imported {} discs ({} with original tags), {} duplicates skipped, ReplayGain computed for {}, {} covers, {} without cover",
                s.imported, s.kept_tags, s.duplicates, s.replaygain, s.covers, s.no_cover
            );
            if s.damaged > 0 {
                println!(
                    "{} discs have damaged audio (flagged damaged_audio: re-rip them)",
                    s.damaged
                );
            }
            if s.skipped > 0 {
                println!(
                    "{} discs skipped because MusicBrainz failed; run import again to retry them",
                    s.skipped
                );
            }
        }
        Command::Match {
            disc,
            release,
            medium,
            disc_in_folder,
        } => {
            let mut mb = mb::Mb::new();
            let m = manual::run(
                &cfg,
                &mut conn,
                &mut mb,
                &disc,
                disc_in_folder,
                &release,
                medium,
            )?;
            println!(
                "#{} {} → {}, medium {} of {} ({})",
                m.disc_id, m.folder, m.release, m.medium, m.media_count, m.format
            );
            match m.max_diff_ms {
                Some(d) if d > 5000 => println!(
                    "warning: a track differs from MusicBrainz by {:.1} s",
                    d as f64 / 1000.0
                ),
                Some(d) => println!("track lengths agree within {:.1} s", d as f64 / 1000.0),
                None => {}
            }
            println!("recorded; run `khz import` to write it");
        }
        Command::Scan { full } => {
            let s = scan::run(&cfg, &mut conn, full)?;
            let one = |sql: &str| conn.query_row(sql, [], |r| r.get::<_, i64>(0));
            println!(
                "{} library folders ({} re-read, {} removed); index: {} discs, {} tracks, {} files split into {} segments",
                s.folders_seen,
                s.folders_scanned,
                s.folders_removed,
                one("SELECT count(*) FROM disc")?,
                one("SELECT count(*) FROM track")?,
                one(
                    "SELECT count(DISTINCT folder || '/' || position) FROM track WHERE segment IS NOT NULL"
                )?,
                one("SELECT count(*) FROM track WHERE segment IS NOT NULL")?,
            );
            for b in &s.bad_splits {
                println!("ignored split: {b}");
            }
            let c = scan::check(&conn)?;
            let show = |what: &str, v: &[String]| {
                if !v.is_empty() {
                    println!("{what}: {}", v.len());
                    for x in v.iter().take(10) {
                        println!("  {x}");
                    }
                }
            };
            show("imported but missing from the library", &c.missing);
            show("in the library but not imported by khz", &c.not_imported);
            show("release differs from the plan", &c.wrong_release);
            show("track count differs from the plan", &c.wrong_count);
            if c.missing.is_empty() && c.wrong_release.is_empty() && c.wrong_count.is_empty() {
                println!("index agrees with the import records");
            }
        }
        Command::Serve { listen } => {
            drop(conn);
            let listen = listen.unwrap_or_else(|| cfg.listen.clone());
            if let Some(f) = &cfg.file {
                eprintln!("settings from {}", f.display());
            }
            tokio::runtime::Runtime::new()?.block_on(web::serve(cfg, &listen))?;
        }
        Command::Covers { limit, again } => {
            let mut albums = covers::todo(&conn, again)?;
            albums.truncate(limit.unwrap_or(usize::MAX));
            let mut mb = mb::Mb::new();
            let mut caa = covers::Caa::new();
            let p = covers::run(&conn, &mut mb, &mut caa, &albums, |p, a| {
                eprintln!("[{}/{}] {} — {}", p.done, p.total, a.artist, a.title);
            })?;
            println!(
                "searched {} albums: {} with new covers to review, {} failed and {} skipped (MusicBrainz search busy): try those later; {} Cover Art Archive and {} MusicBrainz requests",
                p.done - p.skipped,
                p.found,
                p.errors,
                p.skipped,
                caa.requests,
                mb.requests
            );
        }
        Command::GatewayKey => {
            let (key, hash) = web::new_gateway_key()?;
            println!("KHZ_GATEWAY_KEY={key}");
            println!("HOME_KEYS entry (the gateway's secret): {hash}");
        }
        Command::User(UserCommand::Add { name, admin }) => {
            let password = read_password()?;
            let created = web::set_password(&conn, &name, &password, admin.then_some(true))?;
            println!(
                "{} {name}",
                if created {
                    "created"
                } else {
                    "password reset for"
                }
            );
        }
        Command::User(UserCommand::Token { name, label }) => {
            let token = web::new_token(&conn, &name, &label)?;
            println!("{token}");
            eprintln!(
                "For Claude Code: claude mcp add --transport http khz http://<this server>:4410/mcp --header \"Authorization: Bearer {token}\""
            );
        }
        Command::User(UserCommand::Tokens) => {
            for t in web::tokens(&conn)? {
                println!(
                    "{}\t{}\t{}\tcreated {}\tlast used {}",
                    t.id,
                    t.user,
                    t.label,
                    t.created_at,
                    t.last_used.as_deref().unwrap_or("never")
                );
            }
        }
        Command::User(UserCommand::Revoke { id }) => {
            println!(
                "{}",
                if web::revoke_token(&conn, id)? {
                    "revoked"
                } else {
                    "no such token"
                }
            );
        }
        Command::Relayout => {
            let moved = import::relayout(&cfg, &mut conn)?;
            println!("renamed {moved} library folders; rebuilding the index");
            let s = scan::run(&cfg, &mut conn, true)?;
            println!("{} library folders indexed", s.folders_seen);
            let c = scan::check(&conn)?;
            println!(
                "{} imported but missing, {} not imported by khz, {} release mismatches, {} track-count mismatches",
                c.missing.len(),
                c.not_imported.len(),
                c.wrong_release.len(),
                c.wrong_count.len()
            );
        }
        Command::RepairUndo { dry_run } => {
            let undone = repair::undo_rejected(&cfg, &mut conn, dry_run)?;
            println!(
                "{} source folders {}",
                undone.len(),
                if dry_run {
                    "would be redone"
                } else {
                    "to redo: run identify, import, scan"
                }
            );
        }
        Command::Status => status(&conn)?,
        Command::Flags { code, all } => flags(&conn, code.as_deref(), all)?,
    }
    Ok(())
}

/// One line from stdin; echo is turned off when it's a terminal.
fn read_password() -> Result<String> {
    use std::io::IsTerminal;
    let tty = std::io::stdin().is_terminal();
    if tty {
        eprint!("Password: ");
        let _ = std::process::Command::new("stty").arg("-echo").status();
    }
    let mut line = String::new();
    let read = std::io::stdin().read_line(&mut line);
    if tty {
        let _ = std::process::Command::new("stty").arg("echo").status();
        eprintln!();
    }
    read?;
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

fn read_folders(path: Option<std::path::PathBuf>) -> Result<Option<Vec<String>>> {
    Ok(match path {
        Some(p) => Some(
            std::fs::read_to_string(p)?
                .lines()
                .map(str::to_string)
                .filter(|l| !l.is_empty())
                .collect(),
        ),
        None => None,
    })
}

fn status(conn: &Connection) -> Result<()> {
    let one = |sql: &str| -> Result<i64> { Ok(conn.query_row(sql, [], |r| r.get(0))?) };
    println!(
        "source folders: {}",
        one("SELECT count(*) FROM source_folder")?
    );
    println!(
        "source discs:   {}",
        one("SELECT count(*) FROM source_disc")?
    );
    println!(
        "  with Disc ID: {} (from CDTOC {}, from samples {})",
        one("SELECT count(*) FROM source_disc WHERE discid IS NOT NULL")?,
        one("SELECT count(*) FROM source_disc WHERE toc_source = 'cdtoc'")?,
        one("SELECT count(*) FROM source_disc WHERE toc_source = 'samples'")?,
    );
    println!(
        "  with existing MB album ID: {}",
        one("SELECT count(*) FROM source_disc WHERE mb_album_id IS NOT NULL")?
    );
    println!(
        "planned discs: {} ({})",
        one("SELECT count(DISTINCT disc_id) FROM plan")?,
        conn.prepare(
            "SELECT via || ' ' || count(*) FROM plan GROUP BY via ORDER BY count(*) DESC"
        )?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .join(", ")
    );
    println!("open flags (discs):");
    let mut stmt = conn.prepare(
        "SELECT code, blocking, count(DISTINCT disc_id) FROM flag WHERE resolved_at IS NULL
         GROUP BY code ORDER BY blocking DESC, count(*) DESC",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, bool>(1)?,
            r.get::<_, i64>(2)?,
        ))
    })?;
    for row in rows {
        let (code, blocking, n) = row?;
        println!(
            "  {:<16} {:>5}  {}",
            code,
            n,
            if blocking { "blocking" } else { "advisory" }
        );
    }
    Ok(())
}

fn flags(conn: &Connection, code: Option<&str>, all: bool) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT f.code, d.folder, d.id, f.detail FROM flag f JOIN source_disc d ON d.id = f.disc_id
         WHERE f.resolved_at IS NULL AND (?1 IS NULL OR f.code = ?1) AND (?2 OR f.blocking)
         ORDER BY f.blocking DESC, f.code, d.folder, d.disc_in_folder",
    )?;
    let rows = stmt.query_map(rusqlite::params![code, all || code.is_some()], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, String>(3)?,
        ))
    })?;
    for row in rows {
        let (code, folder, id, detail) = row?;
        println!("{code:<15} #{id} {folder}\n                {detail}");
    }
    Ok(())
}
