//! Dahua DAV / DHAV container support (first proprietary lane).
//!
//! Layout follows FFmpeg `libavformat/dhav.c` (the only public demuxer reference):
//! - optional `DAHUA` 0x400-byte file preamble, otherwise frames begin at offset 0
//! - per-frame `DHAV` header: type/subtype/channel/subnumber/frame#/length/date
//!   then (except type 0xF1) timestamp + ext_length + checksum + extension TLVs
//! - video types `0xFD` (key) / `0xFC` (non-key); audio `0xF0`; skip `0xF1`
//! - each frame ends with footer `dhav` + 4-byte back-pointer
//!
//! Remux prefers FFmpeg's native DHAV demuxer (`ffmpeg -i file.dav -c copy`)
//! for a single-camera file. That demuxer has one video stream index, so a
//! multi-channel recording would come out as one stream alternating the
//! cameras: such a file is exported one channel at a time through the
//! elementary-stream path, and proxies/clips refuse it
//! ([`refuse_mixed_channels`]).
//! Real recorder exports still need examiner intake via
//! `scripts/validate-dav-samples.ps1` before claiming field validation.

use crate::audit;
use crate::util::run_with_timeout;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::process::Command;

const DAHUA_PREAMBLE: u64 = 0x400;
const MIN_FRAME_LEN: u32 = 24;
const FOOTER_MAGIC: [u8; 4] = *b"dhav";
const STREAM_AUDIO: u8 = 0xF0;
const STREAM_SKIP: u8 = 0xF1;
/// Non-key video frame type (public for the anomaly scanner).
pub const STREAM_VIDEO_P: u8 = 0xFC;
/// Key video frame type (public for the anomaly scanner).
pub const STREAM_VIDEO_I: u8 = 0xFD;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DavFrame {
    pub offset: u64,
    pub stream_type: u8,
    pub channel: u16,
    /// Packed Dahua date field with 1-second resolution (FFmpeg
    /// `get_timeinfo`): year-2000 << 26 | month << 22 | day << 17 |
    /// hour << 12 | minute << 6 | second.
    pub date: u32,
    /// Free-running millisecond counter that wraps at 65535 (FFmpeg
    /// `get_pts`: `av_rescale`/diff added into a millisecond-domain pts,
    /// `+ 65535` wrap). NOT clock seconds — do not add to `date` as-is.
    pub timestamp_ms: u16,
    pub payload_offset: u64,
    pub payload_size: u64,
}

impl DavFrame {
    /// Raw packed date value, kept for byte-stable comparisons.
    pub fn date_packed(&self) -> u32 {
        self.date
    }

    pub fn date_breakdown(&self) -> (u32, u32, u32, u32, u32, u32) {
        // Same unpacking order FFmpeg uses for the DHAV date field.
        let year = 2000 + (self.date >> 26);
        let month = (self.date >> 22) & 0xF;
        let day = (self.date >> 17) & 0x1F;
        let hour = (self.date >> 12) & 0x1F;
        let minute = (self.date >> 6) & 0x3F;
        let second = self.date & 0x3F;
        (year, month, day, hour, minute, second)
    }
}

pub fn is_dav_header(bytes: &[u8]) -> bool {
    if bytes.len() >= 5 && &bytes[0..5] == b"DAHUA" {
        return true;
    }
    if bytes.len() >= 5 && &bytes[0..4] == b"DHAV" {
        return matches!(
            bytes[4],
            STREAM_AUDIO | STREAM_SKIP | STREAM_VIDEO_P | STREAM_VIDEO_I
        );
    }
    false
}

fn read_u32_le(buf: &[u8]) -> u32 {
    u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]])
}

/// Locates the first DHAV frame (skipping an optional DAHUA preamble).
fn locate_stream_start(file: &mut File) -> Result<u64, String> {
    let mut head = [0u8; 5];
    file.seek(SeekFrom::Start(0))
        .map_err(|err| format!("failed to seek DAV start: {err}"))?;
    file.read_exact(&mut head)
        .map_err(|err| format!("failed to read DAV header: {err}"))?;
    if &head[0..5] == b"DAHUA" {
        file.seek(SeekFrom::Start(DAHUA_PREAMBLE))
            .map_err(|err| format!("failed to seek past DAHUA preamble: {err}"))?;
        return Ok(DAHUA_PREAMBLE);
    }
    if &head[0..4] == b"DHAV" {
        file.seek(SeekFrom::Start(0))
            .map_err(|err| format!("failed to rewind DAV: {err}"))?;
        return Ok(0);
    }
    Err("not a DAV container (missing DHAV/DAHUA magic)".to_string())
}

/// Streaming frame iterator (E10): yields one audio/video frame record at
/// a time in FFmpeg order, holding only the current frame header in
/// memory — a multi-gigabyte DAV never materializes as a frame list.
/// The first parse error is yielded as `Err` and ends the iteration.
pub struct DavFrames {
    file: File,
    file_len: u64,
    pos: u64,
    done: bool,
    /// Ends quietly at the damage instead of yielding the error.
    intact_only: bool,
}

/// Opens `path` and positions a [`DavFrames`] iterator at the first frame.
pub fn frames(path: &Path) -> Result<DavFrames, String> {
    let mut file =
        File::open(path).map_err(|err| format!("failed to open DAV {}: {err}", path.display()))?;
    let file_len = file
        .seek(SeekFrom::End(0))
        .map_err(|err| format!("failed to stat DAV size: {err}"))?;
    let pos = locate_stream_start(&mut file)?;
    Ok(DavFrames {
        file,
        file_len,
        pos,
        done: false,
        intact_only: false,
    })
}

impl Iterator for DavFrames {
    type Item = Result<DavFrame, String>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        match self.next_frame() {
            Ok(Some(frame)) => Some(Ok(frame)),
            Ok(None) => {
                self.done = true;
                None
            }
            Err(err) => {
                self.done = true;
                (!self.intact_only).then_some(Err(err))
            }
        }
    }
}

/// Collects every frame record. Memory grows with the frame count — use
/// [`frames`] (streaming) or [`summarize_frames`] (counts only) for large
/// inputs; kept for callers that need random access to the frame list.
pub fn walk_frames(path: &Path) -> Result<Vec<DavFrame>, String> {
    frames(path)?.collect()
}

/// Per-channel frame counts from one streaming pass (E10).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DavFrameSummary {
    /// Video (key + non-key) frames per DHAV channel number.
    pub video_frames_by_channel: BTreeMap<u16, u64>,
    pub audio_frames: u64,
    /// Channel of the first video frame — the one the ES fallback pins.
    pub first_video_channel: Option<u16>,
}

impl DavFrameSummary {
    pub fn video_frames(&self) -> u64 {
        self.video_frames_by_channel.values().sum()
    }

    /// Video frames of the pinned (first) channel — what an ES-extract
    /// export actually contains.
    pub fn pinned_channel_frames(&self) -> u64 {
        self.first_video_channel
            .and_then(|channel| self.video_frames_by_channel.get(&channel).copied())
            .unwrap_or(0)
    }

    /// `{"1":120,"2":118}` — channel → video frame count.
    pub fn channels_json(&self) -> String {
        let body = self
            .video_frames_by_channel
            .iter()
            .map(|(channel, count)| format!("\"{channel}\":{count}"))
            .collect::<Vec<_>>()
            .join(",");
        format!("{{{body}}}")
    }
}

/// Counts frames per channel without retaining them. Any walk failure is
/// an error — a DAV whose frames cannot all be walked must not be logged
/// as "0 frames" or as a partial count.
pub fn summarize_frames(path: &Path) -> Result<DavFrameSummary, String> {
    let (summary, error) = inspect_channels(path)?;
    error.map_or(Ok(summary), Err)
}

/// Retain channel evidence even when no complete count can be certified.
pub(crate) fn inspect_channels(path: &Path) -> Result<(DavFrameSummary, Option<String>), String> {
    let mut summary = DavFrameSummary::default();
    for frame in frames(path)? {
        let frame = match frame {
            Ok(frame) => frame,
            Err(error) => return Ok((summary, Some(error))),
        };
        if is_video_frame(frame.stream_type) {
            *summary
                .video_frames_by_channel
                .entry(frame.channel)
                .or_insert(0) += 1;
            summary.first_video_channel.get_or_insert(frame.channel);
        } else if frame.stream_type == STREAM_AUDIO {
            summary.audio_frames += 1;
        }
    }
    Ok((summary, None))
}

impl DavFrames {
    fn next_frame(&mut self) -> Result<Option<DavFrame>, String> {
        let file_len = self.file_len;
        let file = &mut self.file;
        loop {
            let pos = self.pos;
            if pos + 20 > file_len {
                // Padding ends the recording; the start of a header is a
                // frame that was cut off.
                let mut tail = Vec::new();
                file.seek(SeekFrom::Start(pos))
                    .and_then(|_| (&mut *file).take(4).read_to_end(&mut tail))
                    .map_err(|err| format!("failed to read DAV tail at {pos}: {err}"))?;
                if tail.is_empty() || !b"DHAV".starts_with(&tail) {
                    return Ok(None);
                }
                return Err(format!(
                    "incomplete DAV header at offset {pos}: {} bytes left",
                    file_len - pos
                ));
            }
            match Self::read_frame(file, file_len, pos)? {
                FrameStep::End => return Ok(None),
                FrameStep::Skip(next) => self.pos = next,
                FrameStep::Frame(frame, next) => {
                    self.pos = next;
                    return Ok(Some(frame));
                }
            }
        }
    }

    fn read_frame(file: &mut File, file_len: u64, pos: u64) -> Result<FrameStep, String> {
        file.seek(SeekFrom::Start(pos))
            .map_err(|err| format!("failed to seek DAV frame at {pos}: {err}"))?;
        let mut prefix = [0u8; 20];
        match file.read_exact(&mut prefix) {
            Ok(()) => {}
            Err(ref err) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
                return Ok(FrameStep::End);
            }
            Err(err) => return Err(format!("failed to read DAV frame header: {err}")),
        }
        if &prefix[0..4] != b"DHAV" {
            return Err(format!(
                "DAV frame at offset {pos} is missing the DHAV frame magic (unsupported variant; real-sample validation pending)"
            ));
        }
        let stream_type = prefix[4];
        let channel = prefix[6] as u16;
        let date = read_u32_le(&prefix[16..20]);
        let frame_length = read_u32_le(&prefix[12..16]);
        if frame_length < MIN_FRAME_LEN {
            return Err(format!(
                "DAV frame at offset {pos} has invalid length {frame_length}"
            ));
        }
        let frame_end = pos.saturating_add(frame_length as u64);
        if frame_end > file_len {
            return Err(format!(
                "DAV frame at offset {pos} extends past EOF (length {frame_length})"
            ));
        }

        if stream_type == STREAM_SKIP {
            return Ok(FrameStep::Skip(frame_end));
        }

        let mut cursor = pos + 20;
        if cursor + 4 > file_len {
            return Ok(FrameStep::End);
        }
        let mut meta = [0u8; 4];
        file.seek(SeekFrom::Start(cursor))
            .map_err(|err| format!("failed to seek DAV meta: {err}"))?;
        file.read_exact(&mut meta)
            .map_err(|err| format!("failed to read DAV meta: {err}"))?;
        let timestamp_ms = u16::from_le_bytes([meta[0], meta[1]]);
        let ext_length = meta[2] as u64;
        cursor += 4 + ext_length;

        let footer_start = frame_end.saturating_sub(8);
        if cursor > footer_start {
            return Err(format!(
                "DAV frame at offset {pos} has no room for payload/footer"
            ));
        }
        let payload_size = footer_start - cursor;

        file.seek(SeekFrom::Start(footer_start))
            .map_err(|err| format!("failed to seek DAV footer: {err}"))?;
        let mut footer = [0u8; 8];
        file.read_exact(&mut footer)
            .map_err(|err| format!("failed to read DAV footer: {err}"))?;
        if footer[0..4] != FOOTER_MAGIC {
            return Err(format!(
                "DAV frame at offset {pos} has a corrupted end marker (found {:02x?})",
                &footer[0..4]
            ));
        }

        if matches!(stream_type, STREAM_AUDIO | STREAM_VIDEO_P | STREAM_VIDEO_I) {
            return Ok(FrameStep::Frame(
                DavFrame {
                    offset: pos,
                    stream_type,
                    channel,
                    date,
                    timestamp_ms,
                    payload_offset: cursor,
                    payload_size,
                },
                frame_end,
            ));
        }
        Ok(FrameStep::Skip(frame_end))
    }
}

enum FrameStep {
    End,
    Skip(u64),
    Frame(DavFrame, u64),
}

fn is_video_frame(stream_type: u8) -> bool {
    matches!(stream_type, STREAM_VIDEO_P | STREAM_VIDEO_I)
}

/// Video channels seen by a streaming walk that stops at the first frame
/// error: what a decoder fed the whole file would mix.
fn video_channels_seen(path: &Path) -> Result<BTreeMap<u16, u64>, String> {
    Ok(inspect_channels(path)?.0.video_frames_by_channel)
}

/// `channel 0: 10 frames, channel 1: 10 frames`.
pub fn describe_channels(channels: &BTreeMap<u16, u64>) -> String {
    channels
        .iter()
        .map(|(channel, count)| format!("channel {channel}: {count} frames"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Refuses a DAV source (by its DHAV/DAHUA magic, whatever its name) that
/// holds more than one video channel. FFmpeg's `dhav` demuxer puts every
/// channel's frames into its single video stream, so a proxy or clip made
/// from it would alternate the cameras (and predict one camera's P-frames
/// from the other's pictures). Not a DAV, or not walkable: left to ffmpeg.
pub fn refuse_mixed_channels(source: &Path, purpose: &str) -> Result<(), String> {
    let mut head = [0u8; 5];
    let read = File::open(source)
        .and_then(|mut file| file.read(&mut head))
        .unwrap_or(0);
    if !is_dav_header(&head[..read]) {
        return Ok(());
    }
    let Ok(channels) = video_channels_seen(source) else {
        return Ok(());
    };
    if channels.len() < 2 {
        return Ok(());
    }
    Err(format!(
        "이 DAV 파일에는 카메라 {}대의 영상이 섞여 있습니다 ({}) — ffmpeg로 바로 {purpose}을(를) 만들면 카메라가 번갈아 나오는 한 영상이 됩니다. `export-dav`로 채널마다 MP4를 따로 내보낸 뒤 그 파일로 만드십시오 (multi-channel DAV refused: FFmpeg's dhav demuxer mixes the channels into one stream)",
        channels.len(),
        describe_channels(&channels),
    ))
}

/// Copies the video-frame payloads of a single channel into an Annex-B
/// elementary stream. Multi-channel recorders interleave frames per
/// channel; concatenating across channels produces an unplayable mix, so
/// one channel is kept for the whole stream: `channel`, or the first video
/// frame's channel when `None`.
///
/// One streaming pass (E10): frames are copied as the walk reaches them,
/// so memory stays bounded by one 64 KiB copy buffer regardless of the
/// file's frame count. A walk error mid-file fails the extraction and
/// removes the partial ES output — it is never returned as a short
/// "successful" stream. A named channel keeps intact frames up to the
/// damage, which the caller reports separately.
pub fn extract_video_es(
    dav_path: &Path,
    es_output: &Path,
    channel: Option<u16>,
) -> Result<(u64, usize, Option<u16>), String> {
    let mut walk = frames(dav_path)?;
    walk.intact_only = channel.is_some();
    if let Some(parent) = es_output.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("failed to create ES output directory: {err}"))?;
    }
    // R5-P12: the output is created here, never truncated or replaced —
    // an existing file at that name is refused — so the cleanup below can
    // only ever remove the file this call made.
    let output = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(es_output)
        .map_err(|err| {
            format!(
                "failed to create ES output {} (an existing file is never overwritten): {err}",
                es_output.display()
            )
        })?;
    let result = copy_pinned_channel(walk, dav_path, output, channel);
    if result.is_err() {
        let _ = std::fs::remove_file(es_output);
    }
    result
}

fn copy_pinned_channel(
    walk: DavFrames,
    dav_path: &Path,
    mut output: File,
    mut channel: Option<u16>,
) -> Result<(u64, usize, Option<u16>), String> {
    let mut input =
        BufReader::new(File::open(dav_path).map_err(|err| format!("failed to open DAV: {err}"))?);
    let mut copied_frames = 0usize;
    let mut written = 0u64;
    let mut chunk = vec![0u8; 64 * 1024];
    for frame in walk {
        let frame = frame?;
        if !is_video_frame(frame.stream_type) {
            continue;
        }
        let pinned = *channel.get_or_insert(frame.channel);
        if frame.channel != pinned {
            continue;
        }
        input
            .seek(SeekFrom::Start(frame.payload_offset))
            .map_err(|err| format!("failed to seek DAV frame: {err}"))?;
        let mut remaining = frame.payload_size;
        while remaining > 0 {
            let want = remaining.min(chunk.len() as u64) as usize;
            input
                .read_exact(&mut chunk[..want])
                .map_err(|err| format!("failed to read DAV payload: {err}"))?;
            output
                .write_all(&chunk[..want])
                .map_err(|err| format!("failed to write ES output: {err}"))?;
            written += want as u64;
            remaining -= want as u64;
        }
        copied_frames += 1;
    }
    if copied_frames == 0 {
        return Err(match channel {
            Some(channel) => format!("DAV contains no video frames on channel {channel}"),
            None => "DAV contains no video frames".to_string(),
        });
    }
    output
        .flush()
        .and_then(|_| output.sync_all())
        .map_err(|err| format!("failed to finalize ES output: {err}"))?;
    Ok((written, copied_frames, channel))
}

/// `channel: None` (a single-camera file): prefer FFmpeg's native DHAV
/// demuxer, fall back to ES extract + remux of the first channel.
/// `Some(channel)`: that channel alone through the ES path — the native
/// demuxer cannot keep channels apart.
pub fn remux_dav_to_mp4(
    dav_path: &Path,
    mp4_output: &Path,
    channel: Option<u16>,
    timeout_secs: Option<u64>,
) -> Result<&'static str, String> {
    remux_with_fallback(dav_path, mp4_output, channel, None, timeout_secs)
}

/// A split forces ES. A damaged single-camera recording can still keep
/// audio via the native demuxer, with the observed channel pinned only if
/// the fallback is needed. The caller reports the incomplete walk.
pub(crate) fn remux_with_fallback(
    dav_path: &Path,
    mp4_output: &Path,
    channel: Option<u16>,
    fallback: Option<u16>,
    timeout_secs: Option<u64>,
) -> Result<&'static str, String> {
    if channel.is_some() {
        remux_through_es(dav_path, mp4_output, channel, timeout_secs)?;
        return Ok("es-extract-remux");
    }
    let ffmpeg = crate::tool_policy::resolve_tool_binary("ffmpeg", &["ffmpeg"])
        .map_err(|err| format!("{err} (install FFmpeg and ensure ffmpeg is in PATH)"))?;
    if let Some(parent) = mp4_output.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("failed to create export directory: {err}"))?;
    }

    let mut command = Command::new(&ffmpeg);
    command
        .args(["-y", "-v", "error", "-f", "dhav", "-i"])
        .arg(dav_path)
        .args(["-c", "copy", "-movflags", "+faststart"])
        .arg(mp4_output);
    let output = run_with_timeout(&mut command, timeout_secs)?;
    if output.status.success() && mp4_output.exists() {
        return Ok("ffmpeg-dhav-demux");
    }
    let native_err = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let _ = std::fs::remove_file(mp4_output);

    remux_through_es(dav_path, mp4_output, fallback, timeout_secs).map_err(|err| {
        format!("ffmpeg native demux failed ({native_err}); ES remux also failed: {err}")
    })?;
    Ok("es-extract-remux")
}

/// The frame rate given to an extracted stream whose frames' own counters
/// do not yield one (what ffmpeg assumes for an elementary stream).
pub const ASSUMED_ES_FPS: f64 = 25.0;

/// Extracts one video channel (the first when `None`) and remuxes it at
/// its estimated rate.
fn remux_through_es(
    dav_path: &Path,
    mp4_output: &Path,
    channel: Option<u16>,
    timeout_secs: Option<u64>,
) -> Result<(), String> {
    // R5-P12: a fresh name next to the output (never an existing file).
    let es_path = crate::util::unique_available_path(&mp4_output.with_extension("es.bin"));
    if let Some(parent) = es_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("failed to create export directory: {err}"))?;
    }
    extract_video_es(dav_path, &es_path, channel)?;
    let fps = match es_timing(dav_path, channel) {
        Ok(timing) => timing.fps,
        Err(err) => {
            let _ = std::fs::remove_file(&es_path);
            return Err(err);
        }
    };
    let result = remux_es_to_mp4(&es_path, mp4_output, fps, timeout_secs);
    let _ = std::fs::remove_file(&es_path);
    result
}

/// The timing of an extracted elementary stream, which itself has none:
/// every picture gets the same interval.
#[derive(Debug, Clone, PartialEq)]
pub struct EsTiming {
    pub fps: f64,
    /// `fps` was estimated from the frame counters; `false` =
    /// [`ASSUMED_ES_FPS`].
    pub estimated: bool,
    /// The length of the clip at `fps`.
    pub clip_seconds: f64,
    /// First to last picture by the frame counters. They wrap every 65.5 s;
    /// a longer pause is counted when the frames' dates agree with them.
    /// Without usable counters, by the dates if those never step back.
    pub recorded_seconds: Option<f64>,
    /// Times the frames' date moved against the counter: the clock was set,
    /// or the counter restarted after a pause. Not in `recorded_seconds`.
    pub clock_jumps: u32,
    /// The largest of them, in seconds (negative = back).
    pub largest_jump_seconds: i64,
}

impl EsTiming {
    /// Recorded time the constant-rate clip does not show: pauses, or
    /// stretches recorded at a lower rate that play too fast.
    pub fn missing_seconds(&self) -> Option<f64> {
        self.recorded_seconds
            .map(|recorded| recorded - self.clip_seconds)
            .filter(|missing| *missing > 0.5)
    }
}

/// Counters of display times step back by a few frames at B-pictures; a
/// larger step back is the counter wrapping.
const MAX_REORDER_MS: i64 = 2000;

/// Where the frames' millisecond counter starts over, as FFmpeg reads it.
const COUNTER_WRAP_MS: i64 = 65_535;

/// Estimates the timing of one video channel (the first when `None`). The rate is
/// the usual interval (median, averaged over intervals up to twice it) of
/// the frames' millisecond counters, which wrap at 65535 as FFmpeg reads
/// them. It is an estimate: a recorder that changes its rate has no single
/// one — see [`EsTiming::missing_seconds`].
pub fn es_timing(dav_path: &Path, mut channel: Option<u16>) -> Result<EsTiming, String> {
    let mut times: Vec<i64> = Vec::new();
    let mut dates: Option<(i64, i64)> = None;
    let mut dates_ascend = true;
    // The latest dated picture: (its place in `times`' clock, its date).
    let mut anchor: Option<(i64, i64)> = None;
    let (mut clock_jumps, mut largest_jump_seconds) = (0u32, 0i64);
    let mut walk = frames(dav_path)?;
    walk.intact_only = channel.is_some();
    for frame in walk {
        let frame = frame?;
        if !is_video_frame(frame.stream_type)
            || *channel.get_or_insert(frame.channel) != frame.channel
        {
            continue;
        }
        let counter = i64::from(frame.timestamp_ms);
        let mut time = match times.last() {
            None => counter,
            Some(&before) => {
                let step = (counter - before).rem_euclid(COUNTER_WRAP_MS);
                before
                    + if step >= COUNTER_WRAP_MS - MAX_REORDER_MS {
                        step - COUNTER_WRAP_MS
                    } else {
                        step
                    }
            }
        };
        if let Some(date) = crate::anomaly::packed_date_seconds(&frame) {
            if let Some((then, dated)) = anchor.filter(|(then, _)| time >= *then) {
                // What the date says beyond the counter: whole wraps are a
                // pause the counter ran through, anything else a jump.
                // Dates have whole seconds.
                let beyond = (date - dated) * 1000 - (time - then);
                let wraps = (beyond + COUNTER_WRAP_MS / 2).div_euclid(COUNTER_WRAP_MS);
                if wraps > 0 && (beyond - wraps * COUNTER_WRAP_MS).abs() <= 1500 {
                    time += wraps * COUNTER_WRAP_MS;
                } else if beyond.abs() > 2000 {
                    clock_jumps += 1;
                    if beyond.abs() / 1000 > largest_jump_seconds.abs() {
                        largest_jump_seconds = beyond / 1000;
                    }
                }
            }
            if anchor.is_none_or(|(then, _)| time >= then) {
                anchor = Some((time, date));
            }
            let (first, last) = dates.unwrap_or((date, date));
            dates_ascend &= date >= last - 1;
            dates = Some((first, last.max(date)));
        }
        times.push(time);
    }
    let count = times.len() as f64;
    times.sort_unstable();
    let mut steps: Vec<i64> = times.windows(2).map(|pair| pair[1] - pair[0]).collect();
    steps.sort_unstable();
    let usual = steps
        .get(steps.len() / 2)
        .copied()
        .filter(|median| (1..=2000).contains(median))
        .map(|median| {
            let regular = &steps[..steps.partition_point(|step| *step <= median * 2)];
            regular.iter().sum::<i64>() as f64 / regular.len() as f64 / 1000.0
        });
    let interval = usual.unwrap_or(1.0 / ASSUMED_ES_FPS);
    let by_counter = match (usual, times.first(), times.last()) {
        (Some(_), Some(first), Some(last)) => Some((last - first) as f64 / 1000.0),
        _ => None,
    };
    let by_date = dates
        .filter(|(first, last)| dates_ascend && last > first)
        .map(|(first, last)| (last - first) as f64);
    if usual.is_none() {
        // Counters that do not count say nothing about the dates.
        (clock_jumps, largest_jump_seconds) = (0, 0);
    }
    Ok(EsTiming {
        fps: 1.0 / interval,
        estimated: usual.is_some(),
        clip_seconds: count * interval,
        recorded_seconds: by_counter.or(by_date).map(|span| span + interval),
        clock_jumps,
        largest_jump_seconds,
    })
}

/// Remuxes an Annex-B elementary stream into MP4 at `fps` without
/// re-encoding.
pub fn remux_es_to_mp4(
    es_path: &Path,
    mp4_output: &Path,
    fps: f64,
    timeout_secs: Option<u64>,
) -> Result<(), String> {
    let ffmpeg = crate::tool_policy::resolve_tool_binary("ffmpeg", &["ffmpeg"])
        .map_err(|err| format!("{err} (install FFmpeg and ensure ffmpeg is in PATH)"))?;
    if let Some(parent) = mp4_output.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("failed to create export directory: {err}"))?;
    }
    let mut last_error = String::new();
    for hevc in [false, true] {
        match crate::es_remux::remux(&ffmpeg, es_path, hevc, fps, mp4_output, timeout_secs) {
            Ok(()) => return Ok(()),
            Err(err) => last_error = err,
        }
    }
    Err(format!(
        "DAV elementary stream could not be remuxed as h264 or hevc: {last_error}"
    ))
}

pub fn digest(path: &Path) -> Result<String, String> {
    audit::digest_file(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_frame(stream_type: u8, channel: u8, payload: &[u8]) -> Vec<u8> {
        let header_len = 24u32;
        let frame_length = header_len + payload.len() as u32 + 8;
        let mut bytes = Vec::with_capacity(frame_length as usize);
        bytes.extend_from_slice(b"DHAV");
        bytes.push(stream_type);
        bytes.push(0); // subtype
        bytes.push(channel);
        bytes.push(0); // frame_subnumber
        bytes.extend_from_slice(&1u32.to_le_bytes()); // frame_number
        bytes.extend_from_slice(&frame_length.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes()); // date
        bytes.extend_from_slice(&0u16.to_le_bytes()); // timestamp
        bytes.push(0); // ext_length
        bytes.push(0); // checksum
        bytes.extend_from_slice(payload);
        bytes.extend_from_slice(&FOOTER_MAGIC);
        bytes.extend_from_slice(&frame_length.to_le_bytes());
        bytes
    }

    fn fixture_bytes() -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend(build_frame(STREAM_VIDEO_I, 1, b"VIDEO_PAYLOAD_ONE"));
        bytes.extend(build_frame(STREAM_AUDIO, 1, b"AUDIO"));
        bytes.extend(build_frame(STREAM_VIDEO_P, 1, b"VIDEO_PAYLOAD_TWO"));
        bytes
    }

    fn fixture_path(name: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "{name}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::write(&path, fixture_bytes()).unwrap();
        path
    }

    #[test]
    fn header_gate_rejects_mp4_and_accepts_dav() {
        // Ordinary MP4 must never enter the DAV export path — ffmpeg would
        // happily remux it with `-c copy` and a pass would be miscounted.
        assert!(!is_dav_header(b"\x00\x00\x00\x20ftypisom"));
        assert!(!is_dav_header(b"RIFF...."));
        assert!(is_dav_header(b"DAHUA"));
        assert!(is_dav_header(b"DHAV\xFD"));
        assert!(is_dav_header(b"DHAV\xF0"));
        assert!(!is_dav_header(b"DHAV\x99")); // unknown frame type
        assert!(!is_dav_header(b"DHA"));
    }

    #[test]
    fn rejects_files_without_dhav_magic() {
        let path = std::env::temp_dir().join(format!("ft-dav-bad-{}", std::process::id()));
        std::fs::write(&path, b"not a dav file at all").unwrap();
        let error = walk_frames(&path).unwrap_err();
        assert!(error.contains("not a DAV container"), "{error}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn walks_video_and_audio_frames_in_order() {
        let path = fixture_path("ft-dav-walk");
        let frames = walk_frames(&path).unwrap();
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0].stream_type, STREAM_VIDEO_I);
        assert_eq!(frames[0].payload_size, b"VIDEO_PAYLOAD_ONE".len() as u64);
        assert_eq!(frames[1].stream_type, STREAM_AUDIO);
        assert_eq!(frames[2].channel, 1);
        assert_eq!(frames[2].payload_size, b"VIDEO_PAYLOAD_TWO".len() as u64);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn extract_concatenates_only_video_payloads() {
        let path = fixture_path("ft-dav-extract");
        let es = std::env::temp_dir().join(format!("ft-dav-es-{}.bin", std::process::id()));
        let (written, frames, channel) = extract_video_es(&path, &es, None).unwrap();
        assert_eq!(
            written,
            (b"VIDEO_PAYLOAD_ONE".len() + b"VIDEO_PAYLOAD_TWO".len()) as u64
        );
        assert_eq!(frames, 2);
        assert_eq!(channel, Some(1));
        let content = std::fs::read(&es).unwrap();
        assert_eq!(content, b"VIDEO_PAYLOAD_ONEVIDEO_PAYLOAD_TWO".to_vec());
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&es);
    }

    /// Multi-channel recorders interleave frames per channel; the ES must
    /// contain only the pinned first channel's payloads, never a mix.
    #[test]
    fn extract_pins_one_channel_in_multichannel_dav() {
        let mut bytes = Vec::new();
        bytes.extend(build_frame(STREAM_VIDEO_I, 1, b"CH1_A"));
        bytes.extend(build_frame(STREAM_VIDEO_I, 2, b"CH2_A"));
        bytes.extend(build_frame(STREAM_VIDEO_P, 1, b"CH1_B"));
        bytes.extend(build_frame(STREAM_VIDEO_P, 2, b"CH2_B"));
        let path = std::env::temp_dir().join(format!("ft-dav-mc-{}", std::process::id()));
        std::fs::write(&path, &bytes).unwrap();
        let es = std::env::temp_dir().join(format!("ft-dav-mc-es-{}.bin", std::process::id()));
        let (written, frames, channel) = extract_video_es(&path, &es, None).unwrap();
        assert_eq!(channel, Some(1));
        assert_eq!(frames, 2);
        let content = std::fs::read(&es).unwrap();
        assert_eq!(content, b"CH1_ACH1_B".to_vec());
        assert_eq!(written, (b"CH1_A".len() + b"CH1_B".len()) as u64);
        let _ = std::fs::remove_file(&es);
        // The second camera on its own, when asked for.
        let (_, frames, channel) = extract_video_es(&path, &es, Some(2)).unwrap();
        assert_eq!((frames, channel), (2, Some(2)));
        assert_eq!(std::fs::read(&es).unwrap(), b"CH2_ACH2_B".to_vec());
        let _ = std::fs::remove_file(&es);
        assert!(extract_video_es(&path, &es, Some(7)).is_err());
        assert!(!es.exists());
        // Proxies and clips refuse the file instead of letting ffmpeg's
        // dhav demuxer mix the two cameras; the error names the channels.
        let err = refuse_mixed_channels(&path, "proxy").unwrap_err();
        assert!(
            err.contains("channel 1: 2 frames, channel 2: 2 frames"),
            "{err}"
        );
        let single = fixture_path("ft-dav-mc-single");
        assert!(refuse_mixed_channels(&single, "proxy").is_ok());
        let _ = std::fs::remove_file(&single);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&es);
    }

    /// E10: per-channel counts in one streaming pass. The DAV export used
    /// to log every channel's video frames as "video_frames" next to the
    /// first channel's number (and 0 when the walk failed); the summary
    /// keeps channels apart and a walk failure is an error.
    #[test]
    fn summary_counts_frames_per_channel_and_fails_on_walk_errors() {
        let mut bytes = Vec::new();
        bytes.extend(build_frame(STREAM_VIDEO_I, 2, b"A"));
        bytes.extend(build_frame(STREAM_VIDEO_I, 1, b"B"));
        bytes.extend(build_frame(STREAM_AUDIO, 2, b"C"));
        bytes.extend(build_frame(STREAM_VIDEO_P, 2, b"D"));
        bytes.extend(build_frame(STREAM_VIDEO_P, 2, b"E"));
        let path = std::env::temp_dir().join(format!("ft-dav-summary-{}", std::process::id()));
        std::fs::write(&path, &bytes).unwrap();
        let summary = summarize_frames(&path).unwrap();
        assert_eq!(summary.first_video_channel, Some(2));
        assert_eq!(summary.video_frames(), 4);
        assert_eq!(summary.pinned_channel_frames(), 3);
        assert_eq!(summary.audio_frames, 1);
        assert_eq!(summary.channels_json(), r#"{"1":1,"2":3}"#);

        for n in [16, 20] {
            let mut cut = bytes.clone();
            cut.extend(&build_frame(STREAM_VIDEO_I, 3, b"F")[..n]);
            std::fs::write(&path, cut).unwrap();
            let (seen, error) = super::inspect_channels(&path).unwrap();
            assert_eq!(seen, summary);
            assert!(error.is_some());
        }
        for padding in [&[0u8; 12][..], b"\xff\xff\xff"] {
            std::fs::write(&path, [bytes.as_slice(), padding].concat()).unwrap();
            assert_eq!(summarize_frames(&path).unwrap(), summary);
        }
        // Same file with a corrupted last footer: an error, never a count.
        let last = bytes.len() - 8;
        bytes[last] = 0xFF;
        std::fs::write(&path, &bytes).unwrap();
        let err = summarize_frames(&path).unwrap_err();
        assert!(err.contains("corrupted end marker"), "{err}");
        // The iterator yields the good frames, then the error, then stops.
        let items: Vec<_> = frames(&path).unwrap().collect();
        assert_eq!(items.len(), 5);
        assert!(items[..4].iter().all(Result::is_ok));
        assert!(items[4].is_err());
        // ES extraction refuses and leaves no partial output behind.
        let es = std::env::temp_dir().join(format!("ft-dav-summary-es-{}.bin", std::process::id()));
        assert!(extract_video_es(&path, &es, None).is_err());
        assert!(!es.exists(), "partial ES output must be removed");
        let _ = std::fs::remove_file(&path);
    }

    /// R5-P12: ES extraction never deletes or truncates a file it did not
    /// create — an existing file at the output name is refused and kept.
    #[test]
    fn es_extract_never_removes_an_existing_file() {
        let mut bytes = fixture_bytes();
        let last_magic = bytes.len() - 8;
        bytes[last_magic] = 0xFF; // walk fails mid-file
        let path = std::env::temp_dir().join(format!("ft-dav-keep-{}", std::process::id()));
        std::fs::write(&path, &bytes).unwrap();
        let es = std::env::temp_dir().join(format!("ft-dav-keep-es-{}.bin", std::process::id()));
        std::fs::write(&es, b"examiner's own file").unwrap();
        assert!(extract_video_es(&path, &es, None).is_err());
        assert_eq!(std::fs::read(&es).unwrap(), b"examiner's own file");
        // Same for a walk that would succeed: refused, not overwritten.
        let good = fixture_path("ft-dav-keep-good");
        assert!(extract_video_es(&good, &es, None).is_err());
        assert_eq!(std::fs::read(&es).unwrap(), b"examiner's own file");
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&es);
        let _ = std::fs::remove_file(&good);
    }

    #[test]
    fn corrupt_end_marker_is_reported_not_guessed() {
        let mut bytes = fixture_bytes();
        let last_magic = bytes.len() - 8;
        bytes[last_magic] = 0xFF;
        let path = std::env::temp_dir().join(format!("ft-dav-corrupt-{}", std::process::id()));
        std::fs::write(&path, &bytes).unwrap();
        let error = walk_frames(&path).unwrap_err();
        assert!(error.contains("corrupted end marker"), "{error}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn accepts_dahua_preamble() {
        let mut bytes = vec![0u8; DAHUA_PREAMBLE as usize];
        bytes[0..5].copy_from_slice(b"DAHUA");
        bytes.extend(build_frame(STREAM_VIDEO_I, 2, b"PREAMBLE_VIDEO"));
        let path = std::env::temp_dir().join(format!("ft-dav-preamble-{}", std::process::id()));
        std::fs::write(&path, &bytes).unwrap();
        let frames = walk_frames(&path).unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].channel, 2);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn parses_packed_date_and_clock_timestamp() {
        // 2026-09-08 14:03:07 in the FFmpeg get_date() packing:
        // (year-2000)<<26 | month<<22 | day<<17 | hour<<12 | minute<<6 | second.
        let packed = (26u32 << 26) | (9 << 22) | (8 << 17) | (14 << 12) | (3 << 6) | 7;
        let mut bytes = Vec::new();
        bytes.extend(build_frame_with_date(
            STREAM_VIDEO_I,
            1,
            packed,
            42,
            b"DATED",
        ));
        let path = std::env::temp_dir().join(format!("ft-dav-date-{}", std::process::id()));
        std::fs::write(&path, &bytes).unwrap();
        let frames = walk_frames(&path).unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].date_packed(), packed);
        assert_eq!(frames[0].timestamp_ms, 42);
        assert_eq!(frames[0].date_breakdown(), (2026, 9, 8, 14, 3, 7));
        let _ = std::fs::remove_file(&path);
    }

    /// A 15 fps recording without usable native demux used to become a
    /// 25 fps MP4: played 1.7 times too fast, every time in it wrong.
    #[test]
    fn es_remux_keeps_the_recorded_frame_rate() {
        let write = |name: &str, times: &mut dyn Iterator<Item = u16>| {
            let mut bytes = Vec::new();
            for (n, ms) in times.enumerate() {
                let kind = if n == 0 {
                    STREAM_VIDEO_I
                } else {
                    STREAM_VIDEO_P
                };
                bytes.extend(build_frame_with_date(kind, 1, 0, ms, b"V"));
                // The second channel runs at its own pace.
                bytes.extend(build_frame_with_date(kind, 2, 0, ms / 2, b"W"));
            }
            let path = std::env::temp_dir().join(format!("ft-dav-{name}-{}", std::process::id()));
            std::fs::write(&path, &bytes).unwrap();
            let timing = es_timing(&path, None).unwrap();
            let _ = std::fs::remove_file(&path);
            timing.estimated.then_some(timing.fps)
        };
        // 0, 67, 133, 200 … ms from 60 s on, across the counter's wrap, with
        // a ten-second pause in the middle.
        let clock = |n: u32| {
            let ms = 60_000 + (n * 200 + 1) / 3 + if n >= 100 { 10_000 } else { 0 };
            (ms % 65_535) as u16
        };
        let fps = write("fps", &mut (0..200).map(clock)).unwrap();
        assert!((fps - 15.0).abs() < 0.01, "{fps}");
        assert_eq!(write("still", &mut (0..5).map(|_| 0)), None);
        assert_eq!(write("one", &mut (0..1).map(|_| 7)), None);
    }

    /// Review P2-4: the constant rate of the clip is an estimate; what it
    /// cannot carry is stated.
    #[test]
    fn es_timing_states_the_time_the_clip_does_not_hold() {
        let write = |name: &str, times: &[(u32, u32)]| {
            let bytes: Vec<u8> = times
                .iter()
                .flat_map(|(ms, date)| {
                    build_frame_with_date(STREAM_VIDEO_P, 1, *date, (ms % 65_535) as u16, b"V")
                })
                .collect();
            let path = std::env::temp_dir().join(format!("ft-dav-{name}-{}", std::process::id()));
            std::fs::write(&path, &bytes).unwrap();
            let timing = es_timing(&path, None).unwrap();
            let _ = std::fs::remove_file(&path);
            timing
        };
        // 8 s at 25 fps, then 99 s at 1 fps.
        let slow: Vec<_> = (0..200)
            .map(|n| n * 40)
            .chain((1..100).map(|n| 7960 + n * 1000))
            .map(|ms| (ms, 0))
            .collect();
        let timing = write("slow", &slow);
        assert!(timing.estimated);
        assert!((timing.fps - 25.0).abs() < 0.01, "{timing:?}");
        assert!((timing.clip_seconds - 11.96).abs() < 0.01, "{timing:?}");
        assert!(
            (timing.recorded_seconds.unwrap() - 107.0).abs() < 0.1,
            "{timing:?}"
        );
        assert!(
            (timing.missing_seconds().unwrap() - 95.04).abs() < 0.1,
            "{timing:?}"
        );
        // Counters holding display times of an I B B P stream, 25 fps.
        let reordered: Vec<_> = (0..50u32)
            .flat_map(|gop| [2, 0, 1].map(|n| ((gop * 3 + n) * 40, 0)))
            .collect();
        let timing = write("reordered", &reordered);
        assert!((timing.fps - 25.0).abs() < 0.01, "{timing:?}");
        assert_eq!(timing.missing_seconds(), None, "{timing:?}");
        // A pause longer than the counter's 65 s wrap shows in the dates.
        let date = |minute: u32| (26 << 26) | (9 << 22) | (8 << 17) | (14 << 12) | (minute << 6);
        let pause: Vec<_> = (0..50)
            .map(|n| {
                if n < 25 {
                    (n * 40, date(0))
                } else {
                    (600_000 + n * 40, date(10))
                }
            })
            .collect();
        let timing = write("pause", &pause);
        assert!(
            (timing.missing_seconds().unwrap() - 600.0).abs() < 1.5,
            "{timing:?}"
        );
        // The clock is corrected by an hour, forward or back, while the
        // counter runs on: no hour was recorded.
        let hour = |hour: u32| (26 << 26) | (9 << 22) | (8 << 17) | (hour << 12);
        for (before, after) in [(14, 15), (15, 14)] {
            let jump: Vec<_> = (0..50)
                .map(|n| (n * 40, hour(if n < 25 { before } else { after })))
                .collect();
            let timing = write("jump", &jump);
            assert_eq!(timing.missing_seconds(), None, "{timing:?}");
            assert_eq!(timing.clock_jumps, 1, "{timing:?}");
            assert!(timing.largest_jump_seconds.abs() >= 3598, "{timing:?}");
        }
        // No usable counters: an assumed rate, nothing measured.
        let timing = write("none", &[(0, 0), (0, 0)]);
        assert!(
            !timing.estimated && timing.recorded_seconds.is_none(),
            "{timing:?}"
        );
    }

    fn build_frame_with_date(
        stream_type: u8,
        channel: u8,
        date: u32,
        timestamp: u16,
        payload: &[u8],
    ) -> Vec<u8> {
        let header_len = 24u32;
        let frame_length = header_len + payload.len() as u32 + 8;
        let mut bytes = Vec::with_capacity(frame_length as usize);
        bytes.extend_from_slice(b"DHAV");
        bytes.push(stream_type);
        bytes.push(0);
        bytes.push(channel);
        bytes.push(0);
        bytes.extend_from_slice(&1u32.to_le_bytes());
        bytes.extend_from_slice(&frame_length.to_le_bytes());
        bytes.extend_from_slice(&date.to_le_bytes());
        bytes.extend_from_slice(&timestamp.to_le_bytes());
        bytes.push(0);
        bytes.push(0);
        bytes.extend_from_slice(payload);
        bytes.extend_from_slice(&FOOTER_MAGIC);
        bytes.extend_from_slice(&frame_length.to_le_bytes());
        bytes
    }
}
