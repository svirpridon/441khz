//! ReplayGain 2.0: EBU R128 loudness relative to −18 LUFS, sample peaks. Computed in
//! process (FLAC decode + `ebur128`), so no external tool is needed.

use anyhow::{Context, Result, bail};
use ebur128::{EbuR128, Mode};
use std::path::Path;

pub const REFERENCE_LUFS: f64 = -18.0;

pub struct Gain {
    pub track_gain: f64,
    pub track_peak: f64,
}

pub struct AlbumGain {
    pub tracks: Vec<Gain>,
    pub album_gain: f64,
    pub album_peak: f64,
}

/// Measure every track of a disc (in order) plus the album as a whole.
pub fn measure_album(paths: &[impl AsRef<Path>]) -> Result<AlbumGain> {
    let mut meters = Vec::with_capacity(paths.len());
    let mut tracks = Vec::with_capacity(paths.len());
    for p in paths {
        let (meter, peak) = measure(p.as_ref())?;
        tracks.push(Gain {
            track_gain: REFERENCE_LUFS - meter.loudness_global()?,
            track_peak: peak,
        });
        meters.push(meter);
    }
    let album = EbuR128::loudness_global_multiple(meters.iter())?;
    let album_peak = tracks.iter().map(|t| t.track_peak).fold(0.0, f64::max);
    Ok(AlbumGain {
        tracks,
        album_gain: REFERENCE_LUFS - album,
        album_peak,
    })
}

fn measure(path: &Path) -> Result<(EbuR128, f64)> {
    let mut reader =
        claxon::FlacReader::open(path).with_context(|| format!("decoding {}", path.display()))?;
    let info = reader.streaminfo();
    if info.bits_per_sample != 16 {
        bail!(
            "{}: {}-bit audio not supported",
            path.display(),
            info.bits_per_sample
        );
    }
    let channels = info.channels;
    let mut meter = EbuR128::new(channels, info.sample_rate, Mode::I | Mode::SAMPLE_PEAK)?;
    let mut blocks = reader.blocks();
    let mut buffer = Vec::new();
    let mut frames: Vec<i16> = Vec::new();
    let mut done: u64 = 0;
    while let Some(block) = blocks.read_next_or_eof(buffer).with_context(|| {
        let at = done / info.sample_rate as u64;
        format!(
            "{} is damaged at {}:{:02}",
            path.display(),
            at / 60,
            at % 60
        )
    })? {
        done += block.duration() as u64;
        frames.clear();
        for i in 0..block.duration() {
            for c in 0..channels {
                frames.push(block.sample(c, i) as i16);
            }
        }
        meter.add_frames_i16(&frames)?;
        buffer = block.into_buffer();
    }
    let peak = (0..channels)
        .map(|c| meter.sample_peak(c))
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .fold(0.0, f64::max);
    Ok((meter, peak))
}

pub fn format_gain(db: f64) -> String {
    format!("{db:.2} dB")
}

pub fn format_peak(p: f64) -> String {
    format!("{p:.6}")
}
