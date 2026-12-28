//! The virtual-track editor (D12): the human sets cuts in one file and names the pieces.
//! Saving writes `splits.json` in the disc folder (the file is the source of truth) and
//! rescans that folder.

use super::auth::User;
use super::{AppError, Shared, not_found};
use crate::scan::{self, SPLITS_FILE};
use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use minijinja::value::Serde;
use rusqlite::OptionalExtension;
use serde::Deserialize;
use serde_json::{Map, Value, json};

/// CD frames: cuts snap to these so a segment boundary is a sector boundary.
pub const FRAME: u64 = 588;

/// One file, as the editor needs it.
struct FileInfo {
    folder: String,
    file: String,
    stem: String,
    position: i64,
    total: u64,
    rate: u32,
    title: String,
    album: String,
    album_key: String,
}

/// Any track ID of the file (`folder/NN` or `folder/NN.S`) → the file.
fn file_info(app: &Shared, id: &str) -> Result<Option<FileInfo>, AppError> {
    let conn = app.db()?;
    let row: Option<(String, String, i64)> = conn
        .query_row(
            "SELECT folder, file, position FROM track WHERE id = ?",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((folder, file, position)) = row else {
        return Ok(None);
    };
    let (total, rate, tags, album, album_key): (i64, i64, String, String, String) = conn.query_row(
        "SELECT max(coalesce(t.end_sample, t.samples, 0)), coalesce(max(t.sample_rate), 44100), min(t.tags),
                coalesce(d.album, d.folder), coalesce(d.release_id, d.folder)
         FROM track t JOIN disc d ON d.folder = t.folder WHERE t.file = ?",
        [&file],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    )?;
    let title = serde_json::from_str::<Value>(&tags)
        .ok()
        .and_then(|t| t["TITLE"][0].as_str().map(str::to_string))
        .unwrap_or_default();
    let stem = file
        .rsplit('/')
        .next()
        .unwrap_or(&file)
        .split('.')
        .next()
        .unwrap_or("")
        .to_string();
    Ok(Some(FileInfo {
        folder,
        file,
        stem,
        position,
        total: total as u64,
        rate: rate as u32,
        title,
        album,
        album_key,
    }))
}

fn read_splits(app: &Shared, folder: &str) -> anyhow::Result<Map<String, Value>> {
    let path = app.cfg.library.join(folder).join(SPLITS_FILE);
    match std::fs::read_to_string(&path) {
        Ok(text) => match serde_json::from_str::<Value>(&text)? {
            Value::Object(m) => Ok(m),
            _ => anyhow::bail!("{} is not a JSON object", path.display()),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
        Err(e) => Err(e.into()),
    }
}

pub async fn page(
    State(app): State<Shared>,
    user: User,
    Path(id): Path<String>,
) -> Result<Response, AppError> {
    if !user.admin {
        return Ok((
            axum::http::StatusCode::FORBIDDEN,
            "Only an admin can do that.",
        )
            .into_response());
    }
    let Some(f) = file_info(&app, &id)? else {
        return Ok(not_found());
    };
    let splits = read_splits(&app, &f.folder)?;
    // Existing segments as written (unknown keys ride along untouched), or one segment
    // for the whole file.
    let segments = match splits.get(&f.stem) {
        Some(Value::Array(a)) if !a.is_empty() => Value::Array(a.clone()),
        _ => json!([{ "start": 0, "title": f.title }]),
    };
    let data = json!({
        "file": f.file, "stem": f.stem, "total": f.total, "rate": f.rate, "frame": FRAME,
        "segments": segments, "src": format!("/file/{}", f.file), "save": format!("/api/split/{}", f.file),
        "envelope": format!("/api/envelope/{}", f.file),
    });
    let ctx = minijinja::context! {
        user => Serde(&user), title => f.title, album => f.album, album_key => f.album_key, position => f.position,
        seconds => f.total as f64 / f.rate.max(1) as f64, data => Serde(&data),
    };
    Ok(app.render("split.html", ctx)?.into_response())
}

/// The whole file, whether or not it is split (the editor needs the full timeline).
pub async fn file(
    State(app): State<Shared>,
    _user: User,
    headers: HeaderMap,
    Path(file): Path<String>,
) -> Result<Response, AppError> {
    let known: bool = app.db()?.query_row(
        "SELECT count(*) > 0 FROM track WHERE file = ?",
        [&file],
        |r| r.get(0),
    )?;
    if !known {
        return Ok(not_found());
    }
    super::stream::whole_file_response(&app.cfg.library.join(&file), &headers).await
}

/// Loudness per CD frame (588 samples), for the editor's waveform and its snap-to-quiet.
/// One byte per frame: RMS level mapped from [-80 dBFS, 0 dBFS] to [0, 255]. Computed with
/// ffmpeg once per file version and cached under KHZ_DATA/envelopes.
pub async fn envelope(
    State(app): State<Shared>,
    _user: User,
    Path(file): Path<String>,
) -> Result<Response, AppError> {
    let known: bool = app.db()?.query_row(
        "SELECT count(*) > 0 FROM track WHERE file = ?",
        [&file],
        |r| r.get(0),
    )?;
    if !known {
        return Ok(not_found());
    }
    let path = app.cfg.library.join(&file);
    let cache_dir = app.cfg.data.join("envelopes");
    let bytes = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<u8>> {
        use sha1::{Digest, Sha1};
        let meta = std::fs::metadata(&path)?;
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        let key: String =
            Sha1::digest(format!("{}\t{}\t{mtime}", path.display(), meta.len()).as_bytes())
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
        let cached = cache_dir.join(format!("{key}.env"));
        if let Ok(b) = std::fs::read(&cached) {
            return Ok(b);
        }
        let env = measure_envelope(&path)?;
        std::fs::create_dir_all(&cache_dir)?;
        let tmp = cached.with_extension("tmp");
        std::fs::write(&tmp, &env)?;
        std::fs::rename(&tmp, &cached)?;
        Ok(env)
    })
    .await??;
    use base64::Engine;
    Ok(Json(json!({
        "frame": FRAME, "floor_db": -80, "levels": base64::engine::general_purpose::STANDARD.encode(&bytes),
    }))
    .into_response())
}

fn measure_envelope(path: &std::path::Path) -> anyhow::Result<Vec<u8>> {
    use std::io::Read;
    let mut child = std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-nostdin", "-i"])
        .arg(path)
        .args([
            "-f",
            "s16le",
            "-acodec",
            "pcm_s16le",
            "-ac",
            "1",
            "-ar",
            "44100",
            "-",
        ])
        .stdout(std::process::Stdio::piped())
        .stdin(std::process::Stdio::null())
        .spawn()?;
    let mut out = child.stdout.take().expect("piped");
    let mut buf = vec![0u8; 588 * 2 * 64];
    let (mut levels, mut sum, mut n) = (Vec::new(), 0f64, 0u64);
    let mut carry: Option<u8> = None;
    loop {
        let got = out.read(&mut buf)?;
        if got == 0 {
            break;
        }
        let mut bytes: Vec<u8> = Vec::with_capacity(got + 1);
        bytes.extend(carry.take());
        bytes.extend_from_slice(&buf[..got]);
        if bytes.len() % 2 == 1 {
            carry = bytes.pop();
        }
        for pair in bytes.as_chunks::<2>().0 {
            let v = i16::from_le_bytes([pair[0], pair[1]]) as f64 / 32768.0;
            sum += v * v;
            n += 1;
            if n == FRAME {
                levels.push(level_byte(sum / n as f64));
                sum = 0.0;
                n = 0;
            }
        }
    }
    if n > 0 {
        levels.push(level_byte(sum / n as f64));
    }
    if !child.wait()?.success() {
        anyhow::bail!("ffmpeg couldn't decode {}", path.display());
    }
    Ok(levels)
}

/// Mean square → RMS dBFS → one byte over [-80, 0] dB.
fn level_byte(mean_square: f64) -> u8 {
    let db = 10.0 * mean_square.max(1e-12).log10();
    (((db + 80.0) / 80.0).clamp(0.0, 1.0) * 255.0).round() as u8
}

#[derive(Deserialize)]
pub struct SaveBody {
    segments: Vec<Value>,
}

/// Replace this file's entry in `splits.json`. Fewer than two segments removes the entry
/// (the file plays whole again); an empty `splits.json` is deleted.
pub async fn save(
    State(app): State<Shared>,
    user: User,
    Path(file): Path<String>,
    Json(body): Json<SaveBody>,
) -> Result<Response, AppError> {
    if !user.admin {
        return Ok((
            StatusCode::FORBIDDEN,
            "Only an admin can change the library.",
        )
            .into_response());
    }
    let id = {
        let conn = app.db()?;
        conn.query_row(
            "SELECT id FROM track WHERE file = ? LIMIT 1",
            [&file],
            |r| r.get::<_, String>(0),
        )
        .optional()?
    };
    let Some(id) = id else { return Ok(not_found()) };
    let Some(f) = file_info(&app, &id)? else {
        return Ok(not_found());
    };
    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<String> {
        let _guard = app.writer.lock().unwrap_or_else(|p| p.into_inner());
        let segments = clean(body.segments, f.total)?;
        let mut splits = read_splits(&app, &f.folder)?;
        let msg = if segments.len() < 2 {
            splits.remove(&f.stem);
            "Removed the split: the track plays whole.".to_string()
        } else {
            let n = segments.len();
            splits.insert(f.stem.clone(), Value::Array(segments));
            format!("Saved: {n} tracks.")
        };
        let path = app.cfg.library.join(&f.folder).join(SPLITS_FILE);
        if splits.is_empty() {
            match std::fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
        } else {
            let tmp = path.with_extension("json.tmp");
            std::fs::write(
                &tmp,
                serde_json::to_string_pretty(&Value::Object(splits))? + "\n",
            )?;
            std::fs::rename(&tmp, &path)?;
        }
        let mut conn = app.db()?;
        let s = scan::rescan(&app.cfg, &mut conn, std::slice::from_ref(&f.folder))?;
        if let Some(bad) = s.bad_splits.first() {
            anyhow::bail!("saved, but the scan rejected it: {bad}");
        }
        Ok(msg)
    })
    .await?;
    Ok(match result {
        Ok(msg) => Json(json!({ "ok": true, "message": msg })).into_response(),
        Err(e) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "ok": false, "message": format!("{e:#}") })),
        )
            .into_response(),
    })
}

/// Sort by start, snap starts to CD frames, require the first at 0 and every start inside
/// the file, drop empty optional fields. Other keys on a segment are kept as they are.
fn clean(segments: Vec<Value>, total: u64) -> anyhow::Result<Vec<Value>> {
    let mut out: Vec<(u64, Map<String, Value>)> = Vec::new();
    for seg in segments {
        let Value::Object(mut m) = seg else {
            anyhow::bail!("a segment must be an object")
        };
        let start = m
            .get("start")
            .and_then(Value::as_f64)
            .ok_or_else(|| anyhow::anyhow!("every segment needs a start"))?;
        let start = ((start.max(0.0) as u64 + FRAME / 2) / FRAME) * FRAME;
        m.insert("start".into(), json!(start));
        for k in ["title", "recording", "artist", "work"] {
            if m.get(k)
                .and_then(Value::as_str)
                .is_some_and(|v| v.trim().is_empty())
            {
                m.remove(k);
            }
        }
        out.push((start, m));
    }
    out.sort_by_key(|s| s.0);
    if out.len() >= 2 {
        let segs: Vec<scan::Segment> = out
            .iter()
            .map(|(s, _)| scan::Segment {
                start: *s,
                title: None,
                artist: None,
                recording: None,
                work: None,
            })
            .collect();
        scan::spans(&segs, total)?;
    }
    Ok(out.into_iter().map(|(_, m)| Value::Object(m)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_and_validates() {
        let segs = vec![
            json!({"start": 1000.0, "title": "Song", "recording": ""}),
            json!({"start": 0, "title": "Intro", "x": 1}),
        ];
        let out = clean(segs, 100_000).unwrap();
        assert_eq!(out[0], json!({"start": 0, "title": "Intro", "x": 1}));
        assert_eq!(out[1], json!({"start": 1176, "title": "Song"})); // 1000 snaps to 2 frames
        assert!(
            clean(vec![json!({"start": 588}), json!({"start": 1176})], 100_000).is_err(),
            "must start at 0"
        );
        assert!(
            clean(
                vec![json!({"start": 0}), json!({"start": 200_000})],
                100_000
            )
            .is_err(),
            "cut past the end"
        );
        assert_eq!(
            clean(vec![json!({"start": 0, "title": "Whole"})], 10)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn levels() {
        assert_eq!(level_byte(0.0), 0);
        assert_eq!(level_byte(1.0), 255); // full-scale square wave: 0 dBFS
        assert_eq!(level_byte(1e-4), 128); // -40 dBFS sits in the middle
    }
}
