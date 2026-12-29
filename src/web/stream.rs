//! `/stream/<track id>`. Whole-file tracks are the file itself; segments of a split file
//! (D12) are cut on the fly by ffmpeg (`atrim`, sample-exact) and sent as WAV. Both
//! support `Range`, so the browser can seek: for WAV, a byte offset maps straight to a
//! sample offset because the header is a fixed 44 bytes.

use super::signed::Allowed;
use super::{AppError, Shared, not_found};
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::stream;
use rusqlite::OptionalExtension;
use std::process::Stdio;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

const WAV_HEADER: u64 = 44;
const CHANNELS: u64 = 2;
const BYTES_PER_FRAME: u64 = CHANNELS * 2; // 16-bit

struct Span {
    file: String,
    start: Option<i64>,
    end: Option<i64>,
    rate: Option<i64>,
}

pub async fn stream(
    State(app): State<Shared>,
    _ok: Allowed,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, AppError> {
    let span: Option<Span> = app
        .db()?
        .query_row(
            "SELECT file, start_sample, end_sample, sample_rate FROM track WHERE id = ?",
            [&id],
            |r| {
                Ok(Span {
                    file: r.get(0)?,
                    start: r.get(1)?,
                    end: r.get(2)?,
                    rate: r.get(3)?,
                })
            },
        )
        .optional()?;
    let Some(span) = span else {
        return Ok(not_found());
    };
    let path = app.cfg.library.join(&span.file);
    let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    match (span.start, span.end) {
        (Some(start), Some(end)) => {
            segment(
                &path,
                start as u64,
                end as u64,
                span.rate.unwrap_or(44_100) as u32,
                range,
            )
            .await
        }
        _ => whole_file(&path, range).await,
    }
}

/// `bytes=a-b`, `bytes=a-` or `bytes=-n` → inclusive `(a, b)` within `total`.
/// `Ok(None)`: no Range header. `Err`: unsatisfiable.
fn parse_range(h: Option<&str>, total: u64) -> Result<Option<(u64, u64)>, ()> {
    let Some(h) = h else { return Ok(None) };
    let Some(spec) = h.trim().strip_prefix("bytes=") else {
        return Ok(None);
    };
    if spec.contains(',') || total == 0 {
        return Ok(None); // multi-range: just send everything
    }
    let (a, b) = spec.split_once('-').ok_or(())?;
    let (a, b) = match (a.trim(), b.trim()) {
        ("", n) => {
            let n: u64 = n.parse().map_err(|_| ())?;
            (total.saturating_sub(n), total - 1)
        }
        (a, "") => (a.parse().map_err(|_| ())?, total - 1),
        (a, b) => (
            a.parse().map_err(|_| ())?,
            b.parse::<u64>().map_err(|_| ())?.min(total - 1),
        ),
    };
    if a > b || a >= total {
        return Err(());
    }
    Ok(Some((a, b)))
}

fn respond(body: Body, mime: &str, total: u64, range: Option<(u64, u64)>) -> Response {
    let (status, len) = match range {
        Some((a, b)) => (StatusCode::PARTIAL_CONTENT, b - a + 1),
        None => (StatusCode::OK, total),
    };
    let mut r = (status, body).into_response();
    let h = r.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(mime).unwrap_or(HeaderValue::from_static("application/octet-stream")),
    );
    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(len));
    if let Some((a, b)) = range {
        h.insert(
            header::CONTENT_RANGE,
            HeaderValue::from_str(&format!("bytes {a}-{b}/{total}")).unwrap(),
        );
    }
    r
}

fn unsatisfiable(total: u64) -> Result<Response, AppError> {
    let mut r = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
    r.headers_mut().insert(
        header::CONTENT_RANGE,
        HeaderValue::from_str(&format!("bytes */{total}"))?,
    );
    Ok(r)
}

/// The whole file with Range support, for callers that already checked access.
pub async fn whole_file_response(
    path: &std::path::Path,
    headers: &HeaderMap,
) -> Result<Response, AppError> {
    whole_file(
        path,
        headers.get(header::RANGE).and_then(|v| v.to_str().ok()),
    )
    .await
}

async fn whole_file(path: &std::path::Path, range: Option<&str>) -> Result<Response, AppError> {
    let mut file = tokio::fs::File::open(path).await?;
    let total = file.metadata().await?.len();
    let Ok(range) = parse_range(range, total) else {
        return unsatisfiable(total);
    };
    let (a, b) = range.unwrap_or((0, total.saturating_sub(1)));
    file.seek(std::io::SeekFrom::Start(a)).await?;
    let body = Body::from_stream(tokio_util::io::ReaderStream::new(file.take(b + 1 - a)));
    let mime = match crate::source::extension(path).as_deref() {
        Some("flac") => "audio/flac",
        Some("mp3") => "audio/mpeg",
        Some("m4a" | "aac") => "audio/mp4",
        Some("ogg" | "opus") => "audio/ogg",
        Some("wav") => "audio/wav",
        _ => "application/octet-stream",
    };
    Ok(respond(body, mime, total, range))
}

fn wav_header(frames: u64, rate: u32) -> [u8; 44] {
    let data = (frames * BYTES_PER_FRAME) as u32;
    let mut h = [0u8; 44];
    h[0..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(&(36 + data).to_le_bytes());
    h[8..16].copy_from_slice(b"WAVEfmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes());
    h[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
    h[22..24].copy_from_slice(&(CHANNELS as u16).to_le_bytes());
    h[24..28].copy_from_slice(&rate.to_le_bytes());
    h[28..32].copy_from_slice(&(rate * BYTES_PER_FRAME as u32).to_le_bytes());
    h[32..34].copy_from_slice(&(BYTES_PER_FRAME as u16).to_le_bytes());
    h[34..36].copy_from_slice(&16u16.to_le_bytes());
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&data.to_le_bytes());
    h
}

/// Which frames to decode for byte range `[a, b]` of the WAV, and how many leading PCM
/// bytes to drop (when `a` isn't on a frame boundary). `None` when only header bytes are asked for.
fn pcm_window(a: u64, b: u64) -> Option<(u64, u64, u64)> {
    if b < WAV_HEADER {
        return None;
    }
    let p0 = a.max(WAV_HEADER) - WAV_HEADER;
    let p1 = b + 1 - WAV_HEADER; // exclusive
    Some((
        p0 / BYTES_PER_FRAME,
        p1.div_ceil(BYTES_PER_FRAME),
        p0 % BYTES_PER_FRAME,
    ))
}

async fn segment(
    path: &std::path::Path,
    start: u64,
    end: u64,
    rate: u32,
    range: Option<&str>,
) -> Result<Response, AppError> {
    let frames = end - start;
    let total = WAV_HEADER + frames * BYTES_PER_FRAME;
    let Ok(range) = parse_range(range, total) else {
        return unsatisfiable(total);
    };
    let (a, b) = range.unwrap_or((0, total - 1));
    let header = wav_header(frames, rate);
    let head: Vec<u8> = if a < WAV_HEADER {
        header[a as usize..(b + 1).min(WAV_HEADER) as usize].to_vec()
    } else {
        Vec::new()
    };
    let Some((f0, f1, skip)) = pcm_window(a, b) else {
        return Ok(respond(Body::from(head), "audio/wav", total, range));
    };
    let want = b + 1 - a.max(WAV_HEADER);
    let mut child = tokio::process::Command::new("ffmpeg")
        .args(["-v", "error", "-nostdin", "-i"])
        .arg(path)
        .args([
            "-af",
            &format!(
                "atrim=start_sample={}:end_sample={}",
                start + f0,
                start + f1
            ),
        ])
        .args([
            "-f",
            "s16le",
            "-acodec",
            "pcm_s16le",
            "-ac",
            "2",
            "-ar",
            &rate.to_string(),
            "-",
        ])
        .stdout(Stdio::piped())
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let stdout = child.stdout.take().expect("piped stdout");
    // The child rides along in the stream state, so a client hanging up kills ffmpeg.
    let state = (child, stdout, skip, want, Some(head));
    let body = stream::unfold(
        state,
        |(child, mut out, mut skip, mut want, head)| async move {
            if let Some(h) = head.filter(|h| !h.is_empty()) {
                return Some((Ok(bytes(h)), (child, out, skip, want, None)));
            }
            while want > 0 {
                let mut buf = vec![0u8; (64 * 1024).min((want + skip) as usize)];
                let n = match out.read(&mut buf).await {
                    Ok(0) => return None,
                    Ok(n) => n,
                    Err(e) => return Some((Err(e), (child, out, skip, 0, None))),
                };
                buf.truncate(n);
                let drop = (skip as usize).min(buf.len());
                buf.drain(..drop);
                skip -= drop as u64;
                if buf.is_empty() {
                    continue;
                }
                buf.truncate(want as usize);
                want -= buf.len() as u64;
                return Some((Ok(bytes(buf)), (child, out, skip, want, None)));
            }
            None
        },
    );
    Ok(respond(Body::from_stream(body), "audio/wav", total, range))
}

fn bytes(v: Vec<u8>) -> axum::body::Bytes {
    axum::body::Bytes::from(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        assert_eq!(parse_range(None, 100), Ok(None));
        assert_eq!(parse_range(Some("bytes=0-"), 100), Ok(Some((0, 99))));
        assert_eq!(parse_range(Some("bytes=10-19"), 100), Ok(Some((10, 19))));
        assert_eq!(parse_range(Some("bytes=90-200"), 100), Ok(Some((90, 99))));
        assert_eq!(parse_range(Some("bytes=-10"), 100), Ok(Some((90, 99))));
        assert_eq!(parse_range(Some("bytes=100-"), 100), Err(()));
    }

    #[test]
    fn wav_windows() {
        // Header only.
        assert_eq!(pcm_window(0, 43), None);
        // Whole thing from the start: frames 0..n, nothing skipped.
        assert_eq!(pcm_window(0, 44 + 400 - 1), Some((0, 100, 0)));
        // Mid-frame start: begin at the containing frame and drop 2 bytes.
        assert_eq!(pcm_window(44 + 10, 44 + 19), Some((2, 5, 2)));
        let h = wav_header(100, 44_100);
        assert_eq!(&h[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(h[40..44].try_into().unwrap()), 400);
    }
}
