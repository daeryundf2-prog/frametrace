//! Raw H.264/H.265 elementary stream → MP4 without re-encoding.
//!
//! An elementary stream stores its pictures in decoding order and carries
//! no times. Remuxed directly, ffmpeg guesses the presentation times of
//! streams with B-frames wrong: the first pictures fall out and the rest
//! shift. Here the display order comes from the decoder and is written as
//! the MP4's composition offsets (`ctts`).

use crate::util::run_with_timeout;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// Remuxes `es` into `output` at a constant `fps`, every picture kept in
/// display order. Overwrites `output`; the caller owns that name.
pub(crate) fn remux(
    ffmpeg: &str,
    es: &Path,
    hevc: bool,
    fps: f64,
    output: &Path,
    timeout_secs: Option<u64>,
) -> Result<(), String> {
    let mut decode_order = output.as_os_str().to_os_string();
    decode_order.push(".decode-order.part");
    let decode_order = PathBuf::from(decode_order);
    let result = remux_through(ffmpeg, es, hevc, fps, &decode_order, output, timeout_secs);
    let _ = fs::remove_file(&decode_order);
    if result.is_err() {
        let _ = fs::remove_file(output);
    }
    result
}

fn remux_through(
    ffmpeg: &str,
    es: &Path,
    hevc: bool,
    fps: f64,
    decode_order: &Path,
    output: &Path,
    timeout_secs: Option<u64>,
) -> Result<(), String> {
    let (scale, delta) = frame_rate_fraction(fps)?;
    // Pass 1: the pictures in decoding order, their times written below; no
    // edit list, because the composition offsets move the track's end.
    let mut command = Command::new(ffmpeg);
    command
        .args(["-y", "-v", "error", "-r", &format!("{scale}/{delta}")])
        .args(["-f", if hevc { "hevc" } else { "h264" }, "-i"])
        .arg(es)
        .args(["-map", "0:v:0", "-c", "copy", "-bsf:v"])
        .arg("setts=pts=DTS")
        .args(["-use_editlist", "0", "-video_track_timescale"])
        .arg(scale.to_string())
        .args(["-f", "mp4"])
        .arg(decode_order);
    checked(
        run_with_timeout(&mut command, timeout_secs)?,
        "ffmpeg remux",
    )?;

    // Picture n at n·delta.
    write_picture_times(decode_order, delta, None)?;
    let shown = display_order(decode_order, delta, timeout_secs)?;
    if !shown.is_sorted() {
        write_picture_times(decode_order, delta, Some(&shown))?;
    }

    let mut command = Command::new(ffmpeg);
    command
        .args(["-y", "-v", "error", "-i"])
        .arg(decode_order)
        .args(["-c", "copy"]);
    // Some versions (6.0) halve the last picture's duration (field ticks).
    let version = crate::tool_policy::command_version(ffmpeg, &["ffmpeg"], "-version");
    if !crate::ffmpeg_encoders::before_5_1(&version) {
        command
            .arg("-bsf:v")
            .arg(format!("setts=pts=PTS:dts=DTS:duration={delta}"));
    }
    command
        .args(["-movflags", "+faststart", "-f", "mp4"])
        .arg(output);
    checked(
        run_with_timeout(&mut command, timeout_secs)?,
        "ffmpeg remux",
    )?;
    Ok(())
}

fn checked(output: Output, what: &str) -> Result<Vec<u8>, String> {
    if output.status.success() {
        return Ok(output.stdout);
    }
    Err(format!(
        "{what} failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    ))
}

pub(crate) const SUPPORTED_FPS: std::ops::RangeInclusive<f64> = 0.01..=1000.0;

/// `(timescale, ticks per frame)`; NTSC rates (29.97…) exactly n·1000/1001.
fn frame_rate_fraction(fps: f64) -> Result<(u32, u32), String> {
    if !SUPPORTED_FPS.contains(&fps) {
        return Err(format!("implausible frame rate {fps}"));
    }
    let ntsc = (fps * 1.001).round() * 1000.0;
    if (ntsc / 1001.0 - fps).abs() < 0.0005 {
        return Ok((ntsc as u32, 1001));
    }
    Ok(((fps * 1000.0).round() as u32, 1000))
}

/// The time limit for decoding `pictures`: `limit`, or more for a long
/// stream — 10 pictures a second is slow even for 4K in software.
fn decode_limit(limit: Option<u64>, pictures: u64) -> Option<u64> {
    limit.map(|secs| secs.max(pictures / 10))
}

/// The pictures of `video` (picture n at n·delta) in the order the decoder
/// shows them. Empty when the stream does not reorder pictures.
fn display_order(video: &Path, delta: u32, timeout_secs: Option<u64>) -> Result<Vec<u32>, String> {
    let ffprobe = crate::tool_policy::resolve_tool_binary("ffprobe", &["ffprobe"])
        .map_err(|err| format!("{err} (needed for the picture order of the rebuilt video)"))?;
    let probe = |entries: &str, limit: Option<u64>| -> Result<String, String> {
        let mut command = Command::new(&ffprobe);
        // `-strict strict`: a stream that does not state its reorder depth
        // is taken (and buffered) at the full depth; otherwise ffprobe
        // guesses it from the times, which here are in decoding order.
        command
            .args(["-v", "error", "-strict", "strict", "-threads", "0"])
            .args(["-select_streams", "v:0", "-of", "default=nw=1"])
            .args(["-show_entries", entries])
            .arg(video);
        let stdout = checked(run_with_timeout(&mut command, limit)?, "ffprobe")?;
        Ok(String::from_utf8_lossy(&stdout).into_owned())
    };
    let values = |text: &str, key: &str| -> Vec<u32> {
        text.lines()
            .filter_map(|line| line.strip_prefix(key)?.trim().parse().ok())
            .collect()
    };
    let stream = probe("stream=has_b_frames,nb_frames", timeout_secs)?;
    if values(&stream, "has_b_frames=").first() == Some(&0) {
        return Ok(Vec::new());
    }
    let pictures = values(&stream, "nb_frames=").first().copied().unwrap_or(0);
    let frames = probe("frame=pts", decode_limit(timeout_secs, u64::from(pictures)))?;
    Ok(values(&frames, "pts=")
        .into_iter()
        .map(|pts| pts / delta)
        .collect())
}

/// Composition offsets, in frames, for `count` pictures of which `shown`
/// lists the decodable ones in display order. An undecodable picture goes
/// right behind the picture decoded before it.
fn composition_offsets(shown: &[u32], count: u32) -> Vec<u32> {
    let mut place: Vec<Option<usize>> = vec![None; count as usize];
    for (rank, &picture) in shown.iter().enumerate() {
        if let Some(slot) = place.get_mut(picture as usize) {
            slot.get_or_insert(rank);
        }
    }
    let mut last = 0;
    let mut order: Vec<(usize, u32)> = (0..count)
        .map(|picture| {
            if let Some(rank) = place[picture as usize] {
                last = rank;
            }
            (last, picture)
        })
        .collect();
    order.sort_unstable();
    let mut offsets = vec![0i64; count as usize];
    for (display, &(_, picture)) in order.iter().enumerate() {
        offsets[picture as usize] = display as i64 - i64::from(picture);
    }
    // No picture may be shown before it is decoded.
    let delay = -offsets.iter().copied().min().unwrap_or(0);
    offsets
        .into_iter()
        .map(|offset| (offset + delay) as u32)
        .collect()
}

/// Gives the pictures of `video`'s single track one interval, `delta`
/// ticks (`stts`), and shows them in the order `shown` (`ctts`). `video` is
/// an MP4 whose `moov` is its last box, so no media offset moves.
fn write_picture_times(video: &Path, delta: u32, shown: Option<&[u32]>) -> Result<(), String> {
    let io = |err: std::io::Error| format!("failed to edit {}: {err}", video.display());
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(video)
        .map_err(io)?;
    let moov_at = last_box(&mut file, b"moov").map_err(io)?;
    let mut moov = Vec::new();
    file.seek(SeekFrom::Start(moov_at)).map_err(io)?;
    file.read_to_end(&mut moov).map_err(io)?;

    let malformed = || format!("unexpected MP4 layout in {}", video.display());
    // The box starts from moov down to stbl; every one changes size.
    let mut parents = vec![0usize];
    let mut media = 0;
    let (mut start, mut end) = (8, moov.len());
    for kind in [b"trak", b"mdia", b"minf", b"stbl"] {
        let (at, size) = find_box(&moov, start, end, kind).ok_or_else(malformed)?;
        parents.push(at);
        (start, end) = (at + 8, at + size);
        if kind == b"mdia" {
            (media, _) = find_box(&moov, start, end, b"mdhd").ok_or_else(malformed)?;
        }
    }
    let (stsz, _) = find_box(&moov, start, end, b"stsz").ok_or_else(malformed)?;
    let count = be32(&moov, stsz + 16).ok_or_else(malformed)?;
    let (stts, stts_size) = find_box(&moov, start, end, b"stts").ok_or_else(malformed)?;

    // The track's length: ffmpeg takes the last picture's duration from it.
    let length = u64::from(count) * u64::from(delta);
    if moov[media + 8] == 1 {
        moov[media + 32..media + 40].copy_from_slice(&length.to_be_bytes());
    } else {
        let length = u32::try_from(length).map_err(|_| malformed())?;
        moov[media + 24..media + 28].copy_from_slice(&length.to_be_bytes());
    }

    let mut times = pairs_box(b"stts", &[(count, delta)]);
    if let Some(shown) = shown {
        let offsets: Vec<(u32, u32)> = composition_offsets(shown, count)
            .into_iter()
            .map(|offset| (1, offset * delta))
            .collect();
        times.extend(pairs_box(b"ctts", &offsets));
    }
    for at in parents {
        let size = be32(&moov, at).ok_or_else(malformed)? + times.len() as u32 - stts_size as u32;
        moov[at..at + 4].copy_from_slice(&size.to_be_bytes());
    }
    moov.splice(stts..stts + stts_size, times);
    file.seek(SeekFrom::Start(moov_at)).map_err(io)?;
    file.write_all(&moov).map_err(io)?;
    file.set_len(moov_at + moov.len() as u64).map_err(io)
}

/// A version-0 box holding a counted list of number pairs.
fn pairs_box(kind: &[u8; 4], pairs: &[(u32, u32)]) -> Vec<u8> {
    let size = 16 + pairs.len() * 8;
    let mut out = Vec::with_capacity(size);
    out.extend_from_slice(&(size as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&(pairs.len() as u32).to_be_bytes());
    for (first, second) in pairs {
        out.extend_from_slice(&first.to_be_bytes());
        out.extend_from_slice(&second.to_be_bytes());
    }
    out
}

fn be32(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

/// `(start, size)` of the first `kind` box in `data[start..end]`.
fn find_box(data: &[u8], mut start: usize, end: usize, kind: &[u8; 4]) -> Option<(usize, usize)> {
    while start + 8 <= end {
        let size = be32(data, start)? as usize;
        if size < 8 || start + size > end {
            return None;
        }
        if &data[start + 4..start + 8] == kind {
            return Some((start, size));
        }
        start += size;
    }
    None
}

/// The offset of the file's last box, which must be of `kind`.
fn last_box(file: &mut File, kind: &[u8; 4]) -> std::io::Result<u64> {
    let len = file.seek(SeekFrom::End(0))?;
    let mut at = 0;
    loop {
        file.seek(SeekFrom::Start(at))?;
        let mut head = [0u8; 16];
        file.read_exact(&mut head)?;
        let size = match u32::from_be_bytes([head[0], head[1], head[2], head[3]]) {
            1 => u64::from_be_bytes(head[8..].try_into().expect("8 bytes")),
            size => u64::from(size),
        };
        if at + size == len && &head[4..8] == kind {
            return Ok(at);
        }
        if size < 8 || at + size >= len {
            return Err(std::io::Error::other("its moov is not the last box"));
        }
        at += size;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ntsc_rates_are_exact_fractions() {
        assert_eq!(frame_rate_fraction(29.97).unwrap(), (30000, 1001));
        assert_eq!(
            frame_rate_fraction(24000.0 / 1001.0).unwrap(),
            (24000, 1001)
        );
        assert_eq!(frame_rate_fraction(25.0).unwrap(), (25000, 1000));
        assert_eq!(frame_rate_fraction(14.925).unwrap(), (14925, 1000));
        assert!(frame_rate_fraction(f64::NAN).is_err());
        assert!(frame_rate_fraction(0.0).is_err());
    }

    /// Every picture is decoded: hours of 4K take longer than a fixed limit.
    #[test]
    fn the_time_limit_grows_with_the_picture_count() {
        assert_eq!(decode_limit(Some(600), 900), Some(600));
        assert!(decode_limit(Some(600), 4 * 3600 * 30).unwrap() > 4 * 3600 * 30 / 32);
        assert_eq!(decode_limit(None, 900), None);
    }

    #[test]
    fn offsets_reorder_and_keep_undecodable_pictures() {
        // Decoded I P B B, shown I B B P.
        assert_eq!(composition_offsets(&[0, 2, 3, 1], 4), [1, 3, 0, 0]);
        // Picture 2 does not decode: it follows picture 1, nothing is lost.
        assert_eq!(composition_offsets(&[0, 3, 1], 4), [2, 3, 3, 0]);
    }
}
