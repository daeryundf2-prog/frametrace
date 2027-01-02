use crate::audit;
use crate::tool_policy::{command_version, require_case_output_path, resolve_tool_binary};
use crate::util::{
    canonicalize_display, json_escape, now_unix, read_to_string, unique_available_path,
};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportFormat {
    Mp4,
    Avi,
}

impl ExportFormat {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.to_ascii_lowercase().as_str() {
            "mp4" => Ok(Self::Mp4),
            "avi" => Ok(Self::Avi),
            other => Err(format!(
                "unsupported export format: {other} (use mp4 or avi)"
            )),
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::Avi => "avi",
        }
    }
}

/// Court-submission burn-in request: draw the exhibit label, case id,
/// and a short source-hash prefix onto every frame plus a millisecond
/// timecode, so a derived clip stays self-identifying when detached
/// from the case report.
#[derive(Debug, Clone)]
pub struct BurnInSpec {
    /// Exhibit label such as "갑 제3호증" — empty still burns the
    /// case id, hash prefix, and timecode.
    pub exhibit: String,
}

#[derive(Debug, Clone)]
pub struct ExportOptions {
    pub format: ExportFormat,
    pub start_seconds: Option<f64>,
    pub duration_seconds: Option<f64>,
    /// `start_seconds` was read off the review proxy, which begins at 0
    /// even when the source's own times do not.
    pub from_proxy: bool,
    pub output_path: Option<PathBuf>,
    pub timeout_secs: Option<u64>,
    pub burn_in: Option<BurnInSpec>,
    /// Record a live digest even when the index has none.
    pub hash_source: bool,
}

#[derive(Debug, Clone)]
pub struct ExportResult {
    pub source_path: PathBuf,
    pub output_path: PathBuf,
    pub format: ExportFormat,
    /// Seconds at the end of the requested range for which the source has
    /// no video (range past its end, sound running on, cut-off file).
    pub missing_seconds: Option<f64>,
    /// Seconds at its beginning that lie before the file's first picture.
    pub missing_at_start_seconds: Option<f64>,
    /// How the clip's pictures differ from the source's in that range;
    /// `None` = they do not, or it could not be told.
    pub picture_difference: Option<PictureCheck>,
    pub pictures_verified: bool,
    /// The range was marked on a proxy, and these proxies show other
    /// pictures at its times than the source (made before proxies kept
    /// uneven intervals).
    pub outdated_proxies: Vec<String>,
    /// The newest proxy is one of them.
    pub newest_proxy_outdated: bool,
    pub source_warnings: Vec<String>,
}

/// The pictures of a clip against those of the source range.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PictureCheck {
    pub source: usize,
    pub clip: usize,
    /// The largest deviation of a picture's time, counted from the first
    /// picture. `None` when the counts differ.
    pub max_time_error: Option<f64>,
}

impl PictureCheck {
    /// Same pictures, times within `slack` seconds.
    fn same(&self, slack: f64) -> bool {
        self.max_time_error.is_some_and(|error| error <= slack)
    }
}

impl ExportResult {
    /// What the examiner must know about the clip, one sentence each.
    pub fn warnings(&self) -> Vec<String> {
        let mut out = self.source_warnings.clone();
        if let Some(missing) = self.missing_at_start_seconds {
            out.push(format!(
                "선택한 구간의 앞 {missing:.1}초는 첫 영상 프레임이 나오기 전입니다 (export-log missing_at_start_seconds)"
            ));
        }
        if let Some(missing) = self.missing_seconds {
            out.push(format!(
                "원본의 영상 프레임이 선택한 구간의 끝보다 {missing:.1}초 먼저 끝납니다 — 구간이 영상 끝을 지났거나, 소리만 더 길거나, 원본이 손상·잘린 경우입니다 (export-log missing_seconds)"
            ));
        }
        if self.newest_proxy_outdated {
            out.push(
                "이 구간을 찍은 검토용 프록시는 장면의 시각이 원본과 다릅니다 — 구간이 다른 장면을 가리킬 수 있습니다. frametrace make-proxy <사건 폴더> <영상 ID>로 프록시를 다시 만들고, 뷰어를 새로 고친 뒤 구간을 다시 찍으십시오 (export-log outdated_proxies)"
                    .to_string(),
            );
        } else if !self.outdated_proxies.is_empty() {
            // A saved range does not tell which proxy it was marked on.
            out.push(format!(
                "장면의 시각이 원본과 다른 옛 프록시가 있습니다: {} — 이 구간을 프록시를 다시 만들기 전에 찍었다면 다른 장면을 가리킬 수 있으니 다시 찍으십시오. 그 뒤에 찍은 구간이면 맞습니다 (export-log outdated_proxies)",
                self.outdated_proxies.join(", ")
            ));
        }
        if !self.pictures_verified {
            out.push("프레임 목록을 읽지 못했거나 검증 한도를 넘었습니다. 출력과 원본의 프레임 일치 여부는 미확인입니다".into());
        }
        if let Some(check) = self.picture_difference {
            let what = match check.max_time_error {
                None => format!(
                    "프레임 수가 다릅니다: 원본 구간 {}장, 클립 {}장",
                    check.source, check.clip
                ),
                Some(error) => format!("프레임 시각이 원본과 최대 {error:.3}초 다릅니다"),
            };
            let why = match self.format {
                ExportFormat::Avi => {
                    "AVI는 고른 간격만 담을 수 있습니다. 원본 시각이 필요하면 MP4로 내보내십시오"
                }
                ExportFormat::Mp4 => "원본에 디코드되지 않는 프레임이 있을 수 있습니다",
            };
            out.push(format!(
                "{what} — {why} (export-log source_pictures, clip_pictures)"
            ));
        }
        out
    }
}

pub fn export_video(
    case_dir: &Path,
    selector: &str,
    options: &ExportOptions,
) -> Result<ExportResult, String> {
    // Time-range args must be sane BEFORE ffmpeg runs: a negative start
    // silently exports the full video while the audit log records the
    // bogus value, and a start past EOF produces a "successful" 0-frame
    // clip. Reject both instead of handing over mislabeled deliverables.
    for (label, value) in [
        ("start", options.start_seconds),
        ("duration", options.duration_seconds),
    ] {
        if let Some(value) = value
            && (value.is_sign_negative() || !value.is_finite())
        {
            return Err(format!(
                "invalid {label} seconds {value}: must be a finite non-negative number"
            ));
        }
    }
    let source_path = resolve_video_source(case_dir, selector)?;
    media_path(&source_path)?;
    crate::dav::refuse_mixed_channels(&source_path, "클립")?;
    let export_unix = now_unix()?;
    let output_path = if let Some(output_path) = &options.output_path {
        require_case_output_path(case_dir, output_path, "video export")?;
        if output_path.exists() {
            return Err(format!(
                "output already exists: {} (choose a new --output path)",
                output_path.display()
            ));
        }
        output_path.clone()
    } else {
        // Not reserved (no empty placeholder under the final name): the
        // clip is written to a `.part` and published without clobbering.
        unique_available_path(&case_dir.join("artifacts/clips").join(format!(
            "{}_{}.{}",
            sanitize_filename(selector),
            export_unix,
            options.format.extension()
        )))
    };

    if let Some(parent) = output_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("failed to create output directory: {err}"))?;
        // Leftovers of an export that was killed long ago (C4).
        for (path, result) in crate::join::sweep_stale_parts(parent) {
            if let Err(err) = result {
                eprintln!("warning: {err} ({})", path.display());
            }
        }
    }

    let indexed_sha256 = audit::indexed_source_hash(case_dir, selector, &source_path);
    let source_stamp = crate::media_receipt::stamp(&source_path);
    let export_sha256 =
        (indexed_sha256.is_some() || options.hash_source || options.burn_in.is_some())
            .then(|| audit::digest_file(&source_path))
            .transpose()?;
    if let (Some(index), Some(current)) = (&indexed_sha256, &export_sha256)
        && !index.eq_ignore_ascii_case(current)
    {
        return Err("source SHA-256 mismatch — 원본이 바뀌어 내보내기를 중단했습니다. 다시 색인하고 영상을 확인하십시오.".into());
    }

    // C4: ffmpeg writes a pid-tagged `.part`; only a complete, non-empty
    // clip ever gets the deliverable's name (a killed export leaves the
    // `.part`, which the server sweeps).
    let ffmpeg = resolve_tool_binary("ffmpeg", &["ffmpeg"])
        .map_err(|err| format!("{err} (install FFmpeg and ensure ffmpeg is in PATH)"))?;
    // The resolved ffmpeg may lack libx264 (the BtbN build the guided
    // installer fetches does; FrameTrace bundles none): pick the encoders
    // this build really has, and log the same pick (reproducible command
    // line).
    let encoders = crate::ffmpeg_encoders::for_binary(&ffmpeg);
    let codecs = match options.format {
        // Fix round 16: a frame too large for h264_mf is encoded (at full
        // size) with the next working encoder; the audit line says why.
        ExportFormat::Mp4 => crate::ffmpeg_encoders::choice_for_frame(
            &ffmpeg,
            &encoders,
            crate::ffmpeg_encoders::output_frame_if_h264_mf(&encoders, &source_path, None),
        ),
        ExportFormat::Avi => export_codecs(&encoders, options.format),
    };
    // Fix round 11 H5: the version of the binary that encodes, asked
    // BEFORE encoding from the same resolved path — asked afterwards, a
    // guided install finishing meanwhile would record the new build's
    // version for a clip made with the old one.
    let ffmpeg_version = command_version(&ffmpeg, &["ffmpeg"], "-version");
    let part = crate::join::pid_part_path(&output_path, std::process::id());
    let source = MediaSource::probe(&source_path);
    let clock = SourceClock::of(
        &source,
        options.from_proxy,
        options.start_seconds.is_some() || options.duration_seconds.is_some(),
    )?;
    let timing = match options.format {
        ExportFormat::Mp4 => crate::ffmpeg_encoders::source_timing_args(
            &ffmpeg_version,
            clock.time_base,
            codecs.video,
        )
        .to_vec(),
        // AVI stores one fixed interval and no times.
        // (An audio encoder's start-up delay would move all but the first
        // picture by one interval.)
        ExportFormat::Avi => ["-avoid_negative_ts", "disabled"]
            .map(str::to_string)
            .to_vec(),
    };
    run_ffmpeg_export(
        &ffmpeg,
        case_dir,
        &source_path,
        &output_path,
        &part,
        options,
        clock,
        &timing,
        export_sha256.as_deref(),
        &codecs,
    )
    .inspect_err(|_| {
        let _ = crate::join::remove_file_retry(&part);
    })?;
    let video_end = video_end_check(&source_path, options, clock);
    let missing_seconds = video_end.unwrap_or(None);
    let pictures = check_pictures(&source_path, &part, options, clock);
    // Like join-video, also check for changes while ffmpeg was reading.
    if source_stamp != crate::media_receipt::stamp(&source_path) {
        let _ = crate::join::remove_file_retry(&part);
        return Err("source changed during export — 원본이 바뀌어 내보내기를 중단했습니다.".into());
    }
    match crate::join::publish_part_as(&part, &output_path) {
        Ok(true) => {}
        Ok(false) => {
            let _ = crate::join::remove_file_retry(&part);
            return Err(format!(
                "output already exists: {} (choose a new --output path)",
                output_path.display()
            ));
        }
        Err(err) => {
            let _ = crate::join::remove_file_retry(&part);
            return Err(err);
        }
    }
    let proxies = options
        .from_proxy
        .then(|| outdated_proxies(case_dir, selector, &source_path, options, clock))
        .flatten();
    write_export_log(
        case_dir,
        selector,
        &source_path,
        &output_path,
        options,
        indexed_sha256.as_deref(),
        export_sha256.as_deref(),
        &codecs,
        &ffmpeg_version,
        clock,
        &timing,
        video_end,
        pictures,
        proxies.as_ref(),
        &source.warnings,
    )?;

    let newest_proxy_outdated = proxies.as_ref().is_some_and(|proxies| proxies.newest);
    Ok(ExportResult {
        source_path,
        output_path,
        format: options.format,
        missing_seconds,
        missing_at_start_seconds: clock.before_picture(options),
        // Container ticks may round a time by a millisecond at each end.
        pictures_verified: pictures.is_some(),
        picture_difference: pictures.filter(|check| !check.same(0.002)),
        outdated_proxies: proxies.map_or_else(Vec::new, |proxies| proxies.names),
        newest_proxy_outdated,
        source_warnings: source.warnings,
    })
}

/// The encoders for one export: MP4 = best H.264 (libx264 -> h264_mf ->
/// libopenh264 -> mpeg4) + aac; AVI = mpeg4 + MP3 (libmp3lame) or native MP2.
/// (An MP4 export also checks its frame against h264_mf's limit —
/// [`crate::ffmpeg_encoders::choice_for_frame`].)
fn export_codecs(
    encoders: &crate::ffmpeg_encoders::Encoders,
    format: ExportFormat,
) -> crate::ffmpeg_encoders::CodecChoice {
    match format {
        ExportFormat::Mp4 => encoders.choice(encoders.video(), encoders.aac()),
        ExportFormat::Avi => encoders.choice(
            crate::ffmpeg_encoders::VideoEncoder::Mpeg4,
            encoders.avi_audio(),
        ),
    }
}

/// Puts a complete copy of `source` at `target`. A copy of another size (cut
/// short by a kill) is replaced; other exports of the case may do the same
/// at the same time.
fn stage_file(source: &Path, target: &Path) -> std::io::Result<()> {
    let size = std::fs::metadata(source)?.len();
    let complete = || std::fs::metadata(target).is_ok_and(|meta| meta.len() == size);
    if complete() {
        return Ok(());
    }
    let part = crate::join::pid_part_path(target, std::process::id());
    let result = std::fs::copy(source, &part).and_then(|_| std::fs::rename(&part, target));
    if result.is_err() {
        let _ = std::fs::remove_file(&part);
        // Windows does not replace a file another export has open.
        if complete() {
            return Ok(());
        }
    }
    result
}

pub(crate) struct MediaSource {
    json: serde_json::Value,
    format_name: Option<String>,
    error: Option<String>,
    pub warnings: Vec<String>,
}

impl MediaSource {
    pub fn probe(path: &Path) -> Self {
        let probe = crate::ffprobe::probe(path);
        let json: serde_json::Value = probe
            .raw_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        let mut warnings = Vec::new();
        if let Some(cut) = probe.cut_off {
            warnings.push(cut.note());
        }
        // Keep counting all video streams for legacy thumbnail checks. Here
        // the selection is known: 0:v:0, which can itself be a cover image.
        let mut videos = json["streams"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|s| s["codec_type"] == "video");
        if let Some(first) = videos.next() {
            let others = videos
                .filter(|s| !crate::validation::is_cover_art(s))
                .count();
            if crate::validation::is_cover_art(first) {
                warnings.push(
                    "첫 트랙(0:v:0)은 표지 사진입니다. 원본에서 녹화 영상을 확인하십시오.".into(),
                );
            } else if others > 0 {
                warnings.push(format!("원본 영상 트랙 {}개 중 첫 트랙(0:v:0)만 담았습니다. 다른 트랙은 원본에서 확인하십시오.", others + 1));
            }
        }
        Self {
            json,
            warnings,
            format_name: probe.format_name,
            error: probe.error,
        }
    }

    pub fn time_base(&self) -> Option<(u32, u32)> {
        crate::ffprobe::video_time_base(&self.json)
    }
}

/// How the times of a range relate to the source file.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct SourceClock {
    /// The file's own time of its first picture or sound; `None` = unknown.
    file_start: Option<f64>,
    /// What the range's times read there: the same in a player showing the
    /// file itself, 0 for a proxy and for files only seen through one.
    range_start: f64,
    /// On the player's clock. Sound can start before the first picture.
    first_picture: f64,
    /// Seconds per tick of the source's picture times.
    time_base: Option<(u32, u32)>,
}

impl SourceClock {
    /// Refuses a range whose times cannot be placed in the file.
    fn of(probe: &MediaSource, from_proxy: bool, has_range: bool) -> Result<Self, String> {
        let json = &probe.json;
        let start_time = |item: &serde_json::Value| {
            item["start_time"]
                .as_str()?
                .parse::<f64>()
                .ok()
                .filter(|s| s.is_finite())
        };
        let file_start = start_time(&json["format"]);
        let video_start = json["streams"]
            .as_array()
            .and_then(|streams| streams.iter().find(|s| s["codec_type"] == "video"))
            .and_then(start_time);
        // Players show the times written in MP4 and Matroska/WebM files
        // (a negative start as 0); other containers play as a proxy.
        let played_directly = probe
            .format_name
            .as_deref()
            .is_none_or(|name| name.contains("mp4") || name.contains("matroska"));
        let own_times = played_directly && !from_proxy;
        if own_times && has_range && file_start.is_none() {
            return Err(format!(
                "원본의 시작 시각을 확인할 수 없어 구간을 내보내지 않았습니다 — 구간이 다른 장면을 가리킬 수 있습니다 (ffprobe: {})",
                probe.error.as_deref().unwrap_or("no start time").trim()
            ));
        }
        let range_start = file_start.filter(|_| own_times).unwrap_or(0.0).max(0.0);
        let delay = video_start
            .zip(file_start)
            .map_or(0.0, |(video, file)| (video - file).max(0.0));
        Ok(Self {
            file_start,
            range_start,
            first_picture: range_start + delay,
            time_base: probe.time_base(),
        })
    }

    fn before_picture(self, options: &ExportOptions) -> Option<f64> {
        let before = self.first_picture - options.start_seconds?;
        (before > 0.1).then_some(before)
    }

    /// `(start, end)` in seconds from the file's first picture or sound,
    /// as ffmpeg counts them.
    fn range(self, options: &ExportOptions) -> (Option<f64>, Option<f64>) {
        let start = options.start_seconds.map(|start| start - self.range_start);
        let end = options
            .duration_seconds
            .map(|duration| (start.unwrap_or(0.0) + duration).max(0.0));
        (start.map(|start| start.max(0.0)), end)
    }
}

// Relative times need no playback clock. Recognize the usual indexed
// containers without starting ffprobe or trusting a possibly wrong suffix.
fn has_seekable_header(source: &Path) -> bool {
    use std::io::Read;
    let mut head = [0; 12];
    std::fs::File::open(source)
        .and_then(|mut f| f.read_exact(&mut head))
        .is_ok()
        && ((head[0] == 0 && &head[4..8] == b"ftyp")
            || head.starts_with(&[0x1a, 0x45, 0xdf, 0xa3])
            || (head.starts_with(b"RIFF") && &head[8..] == b"AVI "))
}

// Input seeking can skip the first decodable picture in unindexed streams.
// Keep fast seeks for containers with a keyframe index.
pub(crate) fn thumbnail_position(
    source: &Path,
    seconds: f64,
    playback_time: bool,
) -> Result<(f64, bool), String> {
    if !playback_time {
        if has_seekable_header(source) {
            return Ok((seconds, true));
        }
        if seek_before(0.0, seconds).is_none() {
            return Ok((seconds, false));
        }
    }
    let probe = MediaSource::probe(source);
    let input_seek = probe.format_name.as_deref().is_some_and(|names| {
        names
            .split(',')
            .any(|name| matches!(name, "mp4" | "matroska" | "avi"))
    });
    if !playback_time {
        return Ok((seconds, input_seek));
    }
    let clock = SourceClock::of(&probe, false, true)?;
    if seconds + IN_TOLERANCE < clock.first_picture {
        return Err(format!(
            "요청한 시각이 첫 영상 프레임({:.6}초)보다 빠릅니다",
            clock.first_picture
        ));
    }
    Ok(((seconds - clock.range_start).max(0.0), input_seek))
}

// Millisecond IN points can be up to 0.5 ms after the intended picture.
const IN_TOLERANCE: f64 = 0.0005;

pub(crate) fn picture_seek(start: f64) -> String {
    format!("{:.6}", (start - IN_TOLERANCE).max(0.0))
}

/// Whether the source has video up to the end of the range: `Some(None)` =
/// yes, `Some(Some(s))` = its video ends `s` seconds earlier, `None` = not
/// checked (no end asked for, or ffprobe could not tell).
fn video_end_check(
    source: &Path,
    options: &ExportOptions,
    clock: SourceClock,
) -> Option<Option<f64>> {
    let (start, end) = clock.range(options);
    let file_start = clock.file_start?;
    let start = start.unwrap_or(0.0) + file_start;
    let end = end? + file_start;
    // Near the end first; the whole range only when nothing is found there
    // (a cut-off file whose index points past its last byte).
    let near = video_covered_until(source, file_start, start.max(end - 10.0), end + 2.0);
    let covered = match near {
        Some(until) if until >= end => near,
        _ => video_covered_until(source, file_start, start, end + 60.0)
            .into_iter()
            .chain(near)
            .reduce(f64::max),
    }?;
    // Half a second of slack: frame intervals and audio padding.
    Some(Some(end - covered).filter(|missing| *missing > 0.5))
}

/// Where to begin reading for the pictures from `from` on. `None` = at the
/// file's beginning: ffprobe asked to seek there skips the first pictures.
fn seek_before(file_start: f64, from: f64) -> Option<f64> {
    // A seek in MPEG-TS lands a little late.
    Some(from - 2.0).filter(|seek| *seek > file_start + 8.0)
}

/// Until when the pictures stored between two file times last.
fn video_covered_until(source: &Path, file_start: f64, from: f64, to: f64) -> Option<f64> {
    stored_pictures(source, seek_before(file_start, from), Some(to))?
        .into_iter()
        .map(|(shown, lasts)| shown + lasts)
        .reduce(f64::max)
}

/// `(time, duration)` of the pictures `video` stores (around `from`..`to`), in
/// stored order. `None` when ffprobe fails or a picture has no time.
fn stored_pictures(video: &Path, from: Option<f64>, to: Option<f64>) -> Option<Vec<(f64, f64)>> {
    let ffprobe = resolve_tool_binary("ffprobe", &["ffprobe"]).ok()?;
    let mut command = Command::new(ffprobe);
    command
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-of",
            "compact=p=0",
        ])
        .args([
            "-show_entries",
            "packet=pts_time,dts_time,duration_time,size,flags",
        ]);
    if from.is_some() || to.is_some() {
        let time = |time: Option<f64>| time.map_or(String::new(), |time| format!("{time:.6}"));
        command.args(["-read_intervals", &format!("{}%{}", time(from), time(to))]);
    }
    let output =
        crate::util::capture_limited(command.arg(video), Some(600), 16 * 1024 * 1024).ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| line.contains("_time="))
        .filter_map(|line| {
            let field = |key: &str| {
                line.split('|')
                    .find_map(|field| field.strip_prefix(key)?.strip_prefix('='))
            };
            // Empty AVI chunks and pictures an edit list hides are not shown.
            if field("size") == Some("0") || field("flags").is_some_and(|f| f.contains('D')) {
                return None;
            }
            let seconds = |key| field(key)?.parse::<f64>().ok();
            // AVI only has the decoding times.
            let shown = seconds("pts_time").or_else(|| seconds("dts_time"));
            Some(shown.map(|shown| (shown, seconds("duration_time").unwrap_or(0.0))))
        })
        .collect()
}

fn in_shown_order(pictures: Vec<(f64, f64)>) -> Vec<f64> {
    let mut times: Vec<f64> = pictures.into_iter().map(|(shown, _)| shown).collect();
    times.sort_unstable_by(f64::total_cmp);
    times
}

/// File times of the pictures the source stores in the range.
fn source_picture_times(
    source: &Path,
    options: &ExportOptions,
    clock: SourceClock,
) -> Option<Vec<f64>> {
    let (start, end) = clock.range(options);
    if start.is_none() && end.is_none() {
        return Some(in_shown_order(stored_pictures(source, None, None)?));
    }
    let file_start = clock.file_start?;
    let from = start.map_or(f64::NEG_INFINITY, |start| file_start + start - IN_TOLERANCE);
    let to = end.map(|end| file_start + end);
    // Pictures are stored in decoding order: read past the end.
    let mut times = in_shown_order(stored_pictures(
        source,
        seek_before(file_start, from),
        to.map(|to| to + 2.0),
    )?);
    // ffmpeg subtracts the file origin in stream ticks *before* settb=AVTB.
    // Subtracting two rounded ffprobe times can move OUT by one microsecond.
    let micros = |time: f64| (time * 1_000_000.0).round();
    let ticks = clock
        .time_base
        .map(|(num, den)| f64::from(den) / f64::from(num));
    let from = start.map_or(f64::NEG_INFINITY, |t| micros((t - IN_TOLERANCE).max(0.0)));
    let to = end.map(micros);
    times.retain(|time| {
        let relative = match ticks {
            Some(hz) if hz <= 1_000_000.0 => {
                ((*time * hz).round() - (file_start * hz).round()) / hz
            }
            _ => *time - file_start,
        };
        let at = micros(relative);
        at >= from && to.is_none_or(|to| at < to)
    });
    Some(times)
}

/// The proxies of the record, newest first, that lack a picture of the
/// source range at that picture's time.
struct OutdatedProxies {
    names: Vec<String>,
    /// The newest proxy is one of them.
    newest: bool,
    /// Every proxy could be read; otherwise `names` may lack some.
    complete: bool,
}

/// `None` when the source's pictures cannot be listed.
fn outdated_proxies(
    case_dir: &Path,
    selector: &str,
    source: &Path,
    options: &ExportOptions,
    clock: SourceClock,
) -> Option<OutdatedProxies> {
    let file_name = |path: &Path| {
        path.file_name()
            .map(|name| name.to_string_lossy().into_owned())
    };
    // One made with the source's times differs only where the source is
    // damaged; making it again would change nothing.
    let keep_times: std::collections::HashSet<String> =
        crate::audit::read_lane_rows(&case_dir.join("artifacts/proxies/proxy-log.jsonl"))
            .map(|lane| lane.usable_values())
            .unwrap_or_default()
            .iter()
            .filter(|entry| {
                entry["command_args"]
                    .as_array()
                    .is_some_and(|args| args.iter().any(|arg| arg == "-enc_time_base:v"))
            })
            .filter_map(|entry| file_name(Path::new(entry["output_path"].as_str()?)))
            .collect();
    let mut out = OutdatedProxies {
        names: Vec::new(),
        newest: false,
        complete: true,
    };
    let mut wanted = None;
    for (age, proxy) in crate::artifacts::existing_proxies(case_dir, selector)
        .iter()
        .enumerate()
    {
        let Some(name) = file_name(proxy).filter(|name| !keep_times.contains(name)) else {
            continue;
        };
        let file_start = clock.file_start?;
        let wanted = match &mut wanted {
            Some(times) => times,
            none => none.insert(source_picture_times(source, options, clock)?),
        };
        let Some(shown) = stored_pictures(proxy, None, None).map(in_shown_order) else {
            out.complete = false;
            continue;
        };
        // The proxy counts from the file's first picture or sound.
        let differs = wanted.iter().any(|time| {
            let time = time - file_start;
            let next = shown.partition_point(|shown| *shown < time - 0.002);
            shown.get(next).is_none_or(|shown| *shown > time + 0.002)
        });
        if differs {
            out.newest |= age == 0;
            out.names.push(name);
        }
    }
    Some(out)
}

/// Compares the clip's pictures with those the source stores in the range.
/// `None` when either cannot be listed.
fn check_pictures(
    source: &Path,
    clip: &Path,
    options: &ExportOptions,
    clock: SourceClock,
) -> Option<PictureCheck> {
    let wanted = source_picture_times(source, options, clock)?;
    let got = in_shown_order(stored_pictures(clip, None, None)?);
    let max_time_error = (wanted.len() == got.len()).then(|| {
        wanted
            .iter()
            .zip(&got)
            .map(|(a, b)| ((a - wanted[0]) - (b - got[0])).abs())
            .fold(0.0, f64::max)
    });
    Some(PictureCheck {
        source: wanted.len(),
        clip: got.len(),
        max_time_error,
    })
}

/// Encodes the range into `write_path`.
#[allow(clippy::too_many_arguments)]
fn run_ffmpeg_export(
    ffmpeg: &str,
    case_dir: &Path,
    source_path: &Path,
    output_path: &Path,
    write_path: &Path,
    options: &ExportOptions,
    clock: SourceClock,
    timing: &[String],
    source_sha256: Option<&str>,
    codecs: &crate::ffmpeg_encoders::CodecChoice,
) -> Result<(), String> {
    let mut args = ffmpeg_export_args(
        case_dir,
        source_path,
        output_path,
        options,
        clock,
        timing,
        source_sha256,
        codecs,
    );
    // The container is named by `-f` (the `.part` name has no usable
    // extension); ffmpeg writes to the in-progress name.
    if let Some(last) = args.last_mut() {
        // Absolute: with a burn-in label ffmpeg runs in the clips folder.
        *last = audit::path_string(
            &std::path::absolute(write_path)
                .map_err(|err| format!("failed to resolve the output path: {err}"))?,
        );
    }
    let final_path = output_path;
    let output_path = write_path;
    // Windows ffmpeg builds neither accept non-ASCII argv text nor resolve
    // absolute font paths inside filter options (any scheme — C:/, /c/ —
    // silently falls back to a Latin-only font, boxing Hangul). The label
    // is written to a UTF-8 sidecar and Malgun Gothic is copied beside the
    // clip; both are referenced by relative name with ffmpeg's cwd pinned
    // to the clips dir, so no path or label byte crosses argv at all.
    let label_cwd = if let Some(spec) = &options.burn_in {
        let info = burn_in_info_text(case_dir, source_path, spec, source_sha256);
        let label_path = burn_in_label_path(final_path);
        // A UTF-8 BOM keeps every drawtext build on the UTF-8 path.
        std::fs::write(&label_path, format!("\u{feff}{info}"))
            .map_err(|err| format!("failed to write burn-in label file: {err}"))?;
        let clips_dir = label_path.parent().map(Path::to_path_buf);
        if burn_in_font_available()
            && let Some(dir) = &clips_dir
        {
            stage_file(Path::new(BURN_IN_FONT_SOURCE), &dir.join(BURN_IN_FONT_NAME))
                .map_err(|err| format!("failed to stage burn-in font: {err}"))?;
        }
        clips_dir
    } else {
        None
    };
    let mut command = Command::new(ffmpeg);
    command.args(&args);
    if let Some(dir) = &label_cwd {
        command.current_dir(dir);
    }
    let output =
        crate::util::run_with_timeout(&mut command, options.timeout_secs).map_err(|err| {
            if err.contains("os error 2") {
                format!("{err} (install FFmpeg and ensure ffmpeg is in PATH)")
            } else {
                err
            }
        })?;

    if !output.status.success() {
        let _ = std::fs::remove_file(output_path);
        return Err(format!(
            "ffmpeg export failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    // ffmpeg can exit 0 while refusing to write (historically with -n);
    // a "successful" export must always produce a non-empty file, and a
    // 0-byte deliverable must never reach the audit log.
    let size = std::fs::metadata(output_path)
        .map(|meta| meta.len())
        .unwrap_or(0);
    if size == 0 {
        let _ = std::fs::remove_file(output_path);
        return Err(format!(
            "ffmpeg reported success but wrote no output bytes: {}",
            output_path.display()
        ));
    }
    // A range past the end of the footage: ffmpeg exits 0 with a container
    // that holds no picture.
    if encoded_frames(&output.stderr) == Some(0) {
        let _ = std::fs::remove_file(output_path);
        return Err(
            "선택한 구간에 영상 프레임이 없습니다 — 시작 시각이 영상 끝을 지났는지 확인하십시오 (no video frame in the selected range)"
                .to_string(),
        );
    }
    Ok(())
}

/// The video frame count of ffmpeg's last progress line (`frame=   90 …`).
fn encoded_frames(stderr: &[u8]) -> Option<u64> {
    let text = String::from_utf8_lossy(stderr);
    let (_, last) = text.rsplit_once("frame=")?;
    last.split_whitespace().next()?.parse().ok()
}

#[allow(clippy::too_many_arguments)]
fn ffmpeg_export_args(
    case_dir: &Path,
    source_path: &Path,
    output_path: &Path,
    options: &ExportOptions,
    clock: SourceClock,
    timing: &[String],
    source_sha256: Option<&str>,
    codecs: &crate::ffmpeg_encoders::CodecChoice,
) -> Vec<String> {
    let mut args = vec![
        // The output path was claimed exclusively by unique_path's O_EXCL
        // reservation, so overwriting our own placeholder with -y is the
        // intended flow. (-n refused the placeholder and ffmpeg still
        // exited 0, which produced 0-byte deliverables logged as success.)
        "-y".to_string(),
        "-hide_banner".to_string(),
        "-i".to_string(),
        audit::path_string(source_path),
    ];
    let (start, end) = clock.range(options);
    if let Some(start) = start {
        args.push("-ss".to_string());
        args.push(picture_seek(start));
    }
    let mut video_filters = Vec::new();
    if let Some(end) = end {
        // Not `-t`: ffmpeg counts that from the first frame it keeps, which
        // moves the end of the clip whenever that is not exactly IN.
        // Trim rounds OUT to filter ticks. AVTB keeps the requested microseconds.
        video_filters.push(format!("settb=AVTB,trim=end={end:.6}"));
        args.push("-af".to_string());
        args.push(format!("atrim=end={end:.6}"));
    }
    args.extend([
        "-map".to_string(),
        "0:v:0".to_string(),
        "-map".to_string(),
        "0:a?".to_string(),
    ]);

    if let Some(burn_in) = &options.burn_in {
        let label_name = burn_in_label_path(output_path)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        video_filters.push(burn_in_filter(
            case_dir,
            source_path,
            burn_in,
            Some(&label_name),
            source_sha256,
            clock.range_start,
        ));
    }
    if !video_filters.is_empty() {
        args.push("-vf".to_string());
        args.push(video_filters.join(","));
    }

    args.extend_from_slice(timing);
    match options.format {
        ExportFormat::Mp4 => {
            args.extend(codecs.video_args(crate::ffmpeg_encoders::Purpose::Export));
            args.extend(
                ["-c:a", codecs.audio, "-movflags", "+faststart"]
                    .iter()
                    .map(|arg| arg.to_string()),
            );
        }
        ExportFormat::Avi => {
            // Historical AVI line (no -pix_fmt); only the audio encoder
            // depends on the build.
            args.extend(
                ["-c:v", "mpeg4", "-q:v", "3", "-c:a", codecs.audio]
                    .iter()
                    .map(|arg| arg.to_string()),
            );
        }
    }
    args.push("-f".to_string());
    args.push(
        match options.format {
            ExportFormat::Mp4 => "mp4",
            ExportFormat::Avi => "avi",
        }
        .to_string(),
    );
    args.push(audit::path_string(output_path));
    args
}

/// The UTF-8 sidecar that carries the burn-in info line to drawtext's
/// `textfile=` option. Sits next to the exported clip inside the case dir.
///
/// Named by a hash of the clip's name: the name goes into a filter option,
/// where `'`, `:` or `%` of the clip's own name would break it.
fn burn_in_label_path(output_path: &Path) -> PathBuf {
    let name = output_path.file_name().unwrap_or_default();
    let hash = crate::sha256::digest_bytes(name.as_encoded_bytes());
    output_path.with_file_name(format!("{}.burn-in.txt", &hash[..16]))
}

/// The human-readable burn-in info line: optional exhibit label, case id,
/// and the source's sha256 prefix.
fn burn_in_info_text(
    case_dir: &Path,
    source_path: &Path,
    spec: &BurnInSpec,
    source_sha256: Option<&str>,
) -> String {
    let case_id = read_to_string(&case_dir.join("case.json"))
        .ok()
        .and_then(|text| {
            serde_json::from_str::<serde_json::Value>(&text)
                .ok()
                .and_then(|v| {
                    v.get("case_id")
                        .and_then(|id| id.as_str().map(str::to_string))
                })
        })
        .unwrap_or_else(|| "case".to_string());
    let hash_prefix = source_sha256
        .map(|hash| hash.chars().take(8).collect::<String>())
        .or_else(|| {
            audit::indexed_source_hash(case_dir, "", source_path)
                .map(|hash| hash.chars().take(8).collect::<String>())
        })
        .unwrap_or_else(|| "unhashed".to_string());
    if spec.exhibit.trim().is_empty() {
        format!("{case_id} · sha256:{hash_prefix}")
    } else {
        format!("{} · {case_id} · sha256:{hash_prefix}", spec.exhibit.trim())
    }
}

/// Builds the drawtext chain for court-submission burn-in: an info line
/// (exhibit label · case id · sha256 prefix) at the top-left and a
/// millisecond pts:hms timecode at the bottom-left. Malgun Gothic is
/// used when present so Korean exhibit labels do not render as boxes.
///
/// `label_file` is the basename of the UTF-8 sidecar written beside the
/// output — drawtext reads it via `textfile=` because Windows ffmpeg
/// builds mangle non-ASCII argv. When absent (tests), the info line is
/// inlined into `text=`.
const BURN_IN_FONT_SOURCE: &str = "C:/Windows/Fonts/malgun.ttf";
const BURN_IN_FONT_NAME: &str = "malgun.ttf";

fn burn_in_font_available() -> bool {
    Path::new(BURN_IN_FONT_SOURCE).is_file()
}

fn burn_in_filter(
    case_dir: &Path,
    source_path: &Path,
    spec: &BurnInSpec,
    label_file: Option<&str>,
    source_sha256: Option<&str>,
    clock_offset: f64,
) -> String {
    // The font is staged next to the clip and referenced by basename —
    // absolute font paths inside filter options silently fail to load on
    // Windows ffmpeg builds, boxing every Hangul glyph.
    let font_arg = if burn_in_font_available() {
        ":fontfile='malgun.ttf'"
    } else {
        ""
    };
    let label_arg = match label_file {
        // The sidecar is examiner text, not a drawtext template.
        Some(name) => format!("textfile='{}':expansion=none", escape_drawtext(name)),
        None => format!(
            "text='{}'",
            escape_drawtext(&burn_in_info_text(
                case_dir,
                source_path,
                spec,
                source_sha256
            ))
        ),
    };
    format!(
        "drawtext={label_arg}:x=12:y=10:fontsize=22:fontcolor=white:borderw=2:bordercolor=black@0.85{font_arg},\
         drawtext=text='%{{pts\\:hms\\:{clock_offset:.3}}}':x=12:y=h-th-12:fontsize=24:fontcolor=white:borderw=2:bordercolor=black@0.85{font_arg}"
    )
}

/// Escapes text for the drawtext `text='...'` option: `\`, `'`, `:`,
/// `,`, and `%` all have filter-graph or expansion meaning.
fn escape_drawtext(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            ':' => out.push_str("\\:"),
            ',' => out.push_str("\\,"),
            '%' => out.push_str("%%"),
            _ => out.push(ch),
        }
    }
    out
}

/// C6: per-thumbnail bound for make-review's ffmpeg frame grab. A damaged
/// or endlessly-streaming source used to hang make-review (and with it the
/// whole pipeline) forever.
pub const REVIEW_THUMB_TIMEOUT_SECS: u64 = 60;

pub(crate) fn thumbnail_input_hash(source: &Path, indexed: Option<&str>) -> Result<String, String> {
    let measured = audit::digest_file(source)?;
    if indexed.is_some_and(|hash| !hash.eq_ignore_ascii_case(&measured)) {
        return Err(
            "thumbnail input differs from index, rescan before generating a thumbnail".into(),
        );
    }
    Ok(measured)
}

/// C6: grabs one review thumbnail (`seek` seconds in, 288 px wide) from
/// `source` into `output` through a pid-tagged `.part`, bounded by
/// `timeout_secs`. Only a complete, non-empty JPEG ever gets the final
/// name; on any failure (exit, timeout, empty) the `.part` is removed and
/// the caller shows a placeholder plus a warning.
pub fn extract_review_thumbnail(
    ffmpeg: &Path,
    source: &str,
    output: &Path,
    indexed: Option<&str>,
    seek: &str,
    timeout_secs: u64,
) -> Result<(), String> {
    let input_sha = thumbnail_input_hash(Path::new(source), indexed)?;
    extract_frame(ffmpeg, source, output, &input_sha, seek, timeout_secs)
        .or_else(|_| extract_frame(ffmpeg, source, output, &input_sha, "0", timeout_secs))
}

fn extract_frame(
    ffmpeg: &Path,
    source: &str,
    output: &Path,
    input_sha: &str,
    seek: &str,
    timeout_secs: u64,
) -> Result<(), String> {
    let mut part = crate::join::pid_part_path(output, std::process::id()).into_os_string();
    // Keep a `.jpg` suffix so ffmpeg's image2 muxer accepts the name.
    part.push(".jpg");
    let part = PathBuf::from(part);
    let mut command = Command::new(ffmpeg);
    command.args(["-y", "-loglevel", "error"]);
    if has_seekable_header(Path::new(source)) {
        command.args(["-ss", seek, "-i", source]);
    } else {
        command.args(["-i", source, "-ss", seek]);
    }
    command
        .args([
            "-map",
            "0:v:0",
            "-frames:v",
            "1",
            "-vf",
            "scale=288:-2",
            "-q:v",
            "5",
        ])
        .arg(&part);
    let result = crate::util::run_with_timeout(&mut command, Some(timeout_secs));
    let outcome = match result {
        Ok(out) if out.status.success() => {
            if std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0) == 0 {
                Err("ffmpeg wrote no thumbnail bytes".to_string())
            } else {
                // Replacing an older thumbnail is intended here (make-review
                // regenerates stale ones): rename over it atomically.
                publish_thumbnail(Path::new(source), input_sha, &part, output)
            }
        }
        Ok(out) => Err(format!(
            "ffmpeg thumbnail failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )),
        Err(err) => Err(err),
    };
    if outcome.is_err() {
        let _ = crate::join::remove_file_retry(&part);
    }
    outcome
}

/// C12: an index record id exactly as the scanner assigns it,
/// `^vid_\d{6,}$`.
pub fn is_index_video_id(id: &str) -> bool {
    id.strip_prefix("vid_")
        .is_some_and(|digits| digits.len() >= 6 && digits.bytes().all(|b| b.is_ascii_digit()))
}

pub fn resolve_video_source(case_dir: &Path, selector: &str) -> Result<PathBuf, String> {
    // C12: anything carrying the `vid_` prefix is an index id and is
    // resolved through the index ONLY — never as a (relative) path, so
    // `vid_x/../../f` cannot reach a file outside the index.
    let id_shaped = selector.starts_with("vid_");
    if id_shaped && !is_index_video_id(selector) {
        return Err(format!(
            "invalid video id {:?}: expected vid_ followed by at least 6 digits",
            selector.chars().take(64).collect::<String>()
        ));
    }
    let direct = PathBuf::from(selector);
    if !id_shaped && direct.is_file() {
        return canonicalize_display(&direct)
            .map_err(|err| format!("failed to canonicalize source path: {err}"));
    }

    if let Some(found) = resolve_through_records(case_dir, selector, id_shaped) {
        return found;
    }

    let index_path = case_dir.join("db/video_paths.tsv");
    let text = read_to_string(&index_path).map_err(|err| {
        format!(
            "failed to read {}: {err} (run scan-folder first)",
            index_path.display()
        )
    })?;

    let mut selected: Option<PathBuf> = None;
    for line in text.lines().skip(1) {
        let mut fields = line.split('\t');
        let (Some(id), Some(source), Some(relative)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if id_shaped && selector != id {
            continue;
        }
        let source = tsv_unescape(source);
        if selector != id && selector != source && selector != tsv_unescape(relative) {
            continue;
        }
        let path = PathBuf::from(source);
        if let Some(prior) = &selected {
            if crate::scan::source_key(prior) != crate::scan::source_key(&path) {
                return Err(conflicting_selector(selector));
            }
        } else {
            selected = Some(path);
        }
    }
    if let Some(path) = selected {
        crate::lazy_extract::ensure_materialized(case_dir, &path)?;
        if path.is_file() {
            return canonicalize_display(&path)
                .map_err(|err| format!("failed to canonicalize source path: {err}"));
        }
        return Err(format!(
            "indexed source file no longer exists: {}",
            path.display()
        ));
    }

    Err(format!(
        "video selector not found: {selector} (use an indexed id like vid_000001 or a source path)"
    ))
}

fn conflicting_selector(selector: &str) -> String {
    format!("ambiguous video selector {selector}: different indexed files; specify the full path")
}

/// R6-I10: [`resolve_video_source`] through `db/videos.jsonl`, which keeps
/// the lossless raw form of a non-Unicode name (`source_path_raw_hex`) —
/// the path index (`video_paths.tsv`) only has the lossy display string,
/// which names another (usually nonexistent) file. `None` when the records
/// cannot be read (the TSV fallback then applies) or name no such record.
/// A display/relative path shared by several records (non-Unicode twins)
/// is ambiguous — refused, never resolved to the first.
fn resolve_through_records(
    case_dir: &Path,
    selector: &str,
    id_shaped: bool,
) -> Option<Result<PathBuf, String>> {
    let text = read_to_string(&case_dir.join("db/videos.jsonl")).ok()?;
    let rows: Vec<serde_json::Value> = text
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .collect();
    let field = |row: &serde_json::Value, key: &str| {
        row.get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    };
    let mut by_id = rows
        .iter()
        .filter(|row| row["id"].as_str() == Some(selector));
    let found = match by_id.next() {
        Some(row) => {
            if by_id.any(|other| {
                crate::model::record_path_key(row) != crate::model::record_path_key(other)
            }) {
                return Some(Err(conflicting_selector(selector)));
            }
            row
        }
        None if id_shaped => return None,
        None => {
            let matches: Vec<&serde_json::Value> = rows
                .iter()
                .filter(|row| {
                    field(row, "source_path").as_deref() == Some(selector)
                        || field(row, "relative_path").as_deref() == Some(selector)
                })
                .collect();
            match matches.as_slice() {
                [] => return None,
                [row] => *row,
                _ => {
                    return Some(Err(format!(
                        "video selector {selector} names {} indexed files (names that differ only in non-Unicode characters) — use the record id (vid_…)",
                        matches.len()
                    )));
                }
            }
        }
    };
    let path = crate::model::record_os_path(found)?;
    // A live video indexed from an image listing is read out on first use.
    if let Err(err) = crate::lazy_extract::ensure_materialized(case_dir, &path) {
        return Some(Err(err));
    }
    Some(if path.is_file() {
        crate::model::canonicalize_lossless(&path)
            .map_err(|err| format!("failed to canonicalize source path: {err}"))
    } else {
        Err(format!(
            "indexed source file no longer exists: {}",
            path.display()
        ))
    })
}

#[allow(clippy::too_many_arguments)]
fn write_export_log(
    case_dir: &Path,
    selector: &str,
    source_path: &Path,
    output_path: &Path,
    options: &ExportOptions,
    source_index_sha256: Option<&str>,
    source_export_sha256: Option<&str>,
    codecs: &crate::ffmpeg_encoders::CodecChoice,
    ffmpeg_version: &str,
    clock: SourceClock,
    timing: &[String],
    video_end: Option<Option<f64>>,
    pictures: Option<PictureCheck>,
    proxies: Option<&OutdatedProxies>,
    source_warnings: &[String],
) -> Result<(), String> {
    let path = case_dir.join("artifacts/clips/export-log.jsonl");
    let exported_unix = now_unix()?;
    let output_sha256 = audit::digest_file(output_path)?;
    let args = ffmpeg_export_args(
        case_dir,
        source_path,
        output_path,
        options,
        clock,
        timing,
        None,
        codecs,
    );
    let source_hash_mismatch = match (source_index_sha256, source_export_sha256) {
        (Some(indexed), Some(live)) => Some(!indexed.eq_ignore_ascii_case(live)),
        _ => None,
    };
    let line = format!(
        "{{\"schema_version\":2,\"event\":\"export-video\",\"exported_unix\":{},\"selector\":\"{}\",\"source_path\":\"{}\",\"source_index_sha256\":{},\"source_sha256\":{},\"source_hash_mismatch\":{},\"output_path\":\"{}\",\"output_sha256\":\"{}\",\"format\":\"{}\",\"start_seconds\":{},\"duration_seconds\":{},\"source_start_seconds\":{},\"from_proxy\":{},\"range_end_checked\":{},\"missing_seconds\":{},\"missing_at_start_seconds\":{},\"source_pictures\":{},\"clip_pictures\":{},\"max_picture_time_error_seconds\":{},\"outdated_proxies\":{},\"source_warnings\":{},\"burn_in\":{},\"ffmpeg_version\":\"{}\",\"command\":\"ffmpeg\",\"command_args\":{}{}}}",
        exported_unix,
        json_escape(selector),
        json_escape(&source_path.to_string_lossy()),
        audit::optional_string(source_index_sha256),
        audit::optional_string(source_export_sha256),
        source_hash_mismatch
            .map(|flag| flag.to_string())
            .unwrap_or_else(|| "null".to_string()),
        json_escape(&output_path.to_string_lossy()),
        json_escape(&output_sha256),
        options.format.extension(),
        optional_f64(options.start_seconds),
        optional_f64(options.duration_seconds),
        optional_f64(clock.file_start),
        options.from_proxy,
        video_end.is_some(),
        optional_f64(video_end.flatten()),
        optional_f64(clock.before_picture(options)),
        optional_count(pictures.map(|check| check.source)),
        optional_count(pictures.map(|check| check.clip)),
        optional_f64(pictures.and_then(|check| check.max_time_error)),
        proxies.filter(|proxies| proxies.complete).map_or_else(
            || "null".to_string(),
            |proxies| audit::json_string_array(&proxies.names)
        ),
        audit::json_string_array(source_warnings),
        options
            .burn_in
            .as_ref()
            .map(|spec| format!("{{\"exhibit\":\"{}\"}}", json_escape(&spec.exhibit)))
            .unwrap_or_else(|| "null".to_string()),
        json_escape(ffmpeg_version),
        audit::json_string_array(&args),
        codecs.audit_fields()
    );
    audit::append_chained_jsonl(&path, &line)
}

fn optional_count(value: Option<usize>) -> String {
    value.map_or_else(|| "null".to_string(), |value| value.to_string())
}

fn optional_f64(value: Option<f64>) -> String {
    value
        .filter(|value| value.is_finite())
        .map(|value| format!("{value:.6}"))
        .unwrap_or_else(|| "null".to_string())
}

pub(crate) fn tsv_unescape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('n') => out.push('\n'),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

pub use crate::util::sanitize_filename;

#[cfg(test)]
mod tests {
    use super::{ExportFormat, ExportOptions, ffmpeg_export_args, sanitize_filename, tsv_unescape};
    use std::path::Path;

    /// R6-I10: an indexed non-Unicode name resolves to ITS file (the path
    /// index's lossy display string named another, nonexistent one), and a
    /// display path shared by twins is refused as ambiguous.
    #[test]
    fn resolves_non_unicode_records_losslessly() {
        let dir =
            std::env::temp_dir().join(format!("frametrace-i10-resolve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("db")).unwrap();
        let one = dir.join(crate::audit::test_non_unicode_twin("clip", 0));
        let two = dir.join(crate::audit::test_non_unicode_twin("clip", 1));
        if std::fs::write(&two, b"two").is_err() {
            eprintln!("filesystem refuses non-Unicode names; skipped");
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        std::fs::write(&one, b"one").unwrap();
        let display = two.to_string_lossy().to_string();
        let row = |id: &str, path: &Path| {
            serde_json::json!({"id": id, "source_path": path.to_string_lossy(),
                "relative_path": "clip", "source_path_raw_hex": crate::model::path_raw_hex(path)})
            .to_string()
        };
        std::fs::write(
            dir.join("db/videos.jsonl"),
            format!("{}\n{}\n", row("vid_000001", &one), row("vid_000002", &two)),
        )
        .unwrap();
        std::fs::write(
            dir.join("db/video_paths.tsv"),
            format!("id\tsource_path\trelative_path\nvid_000001\t{display}\tclip\nvid_000002\t{display}\tclip\n"),
        )
        .unwrap();
        let resolved = super::resolve_video_source(&dir, "vid_000002").unwrap();
        assert_eq!(std::fs::read(&resolved).unwrap(), b"two");
        let err = super::resolve_video_source(&dir, &display).unwrap_err();
        assert!(err.contains("2 indexed files"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn conflicting_index_selectors_do_not_choose_the_first_recording() {
        let dir = crate::util::unique_dir(&std::env::temp_dir().join("ft-conflicting-videos"));
        let db = dir.join("db");
        std::fs::create_dir(&db).unwrap();
        let mut jsonl = String::new();
        let mut tsv = String::from("id\tsource_path\trelative_path\n");
        for (id, name, relative) in [
            ("vid_000001", "first.mp4", "same.mp4"),
            ("vid_000002", "known.mp4", "known.mp4"),
            ("vid_000001", "last.mp4", "same.mp4"),
        ] {
            let file = dir.join(name);
            std::fs::write(&file, name).unwrap();
            let row = serde_json::json!({"id":id,"source_path":file,"relative_path":relative});
            jsonl.push_str(&format!("{row}\n"));
            tsv.push_str(&format!("{id}\t{}\t{relative}\n", file.display()));
        }
        std::fs::write(db.join("video_paths.tsv"), tsv).unwrap();
        std::fs::write(db.join("videos.jsonl"), jsonl).unwrap();
        let resolve = |s| super::resolve_video_source(&dir, s);
        let mut chosen = Vec::new();
        for format in ["jsonl", "tsv"] {
            if format == "tsv" {
                std::fs::remove_file(db.join("videos.jsonl")).unwrap();
            }
            assert_eq!(
                std::fs::read(resolve("vid_000002").unwrap()).unwrap(),
                b"known.mp4"
            );
            for selector in ["vid_000001", "same.mp4"] {
                if let Ok(file) = resolve(selector) {
                    chosen.push((format, selector, std::fs::read_to_string(file).unwrap()));
                }
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
        assert!(chosen.is_empty(), "{chosen:?}");
    }

    #[test]
    fn parses_export_formats() {
        assert_eq!(ExportFormat::parse("mp4").unwrap(), ExportFormat::Mp4);
        assert_eq!(ExportFormat::parse("AVI").unwrap(), ExportFormat::Avi);
        assert!(ExportFormat::parse("mkv").is_err());
    }

    #[test]
    fn sanitizes_clip_names() {
        assert_eq!(sanitize_filename("vid_000001"), "vid_000001");
        assert_eq!(sanitize_filename("a/b:c.mp4"), "a_b_c_mp4");
    }

    #[test]
    fn builds_export_command_args() {
        let options = ExportOptions {
            format: ExportFormat::Mp4,
            start_seconds: Some(1.0),
            duration_seconds: Some(2.0),
            from_proxy: false,
            output_path: None,
            timeout_secs: None,
            burn_in: None,
            hash_source: false,
        };
        let args = ffmpeg_export_args(
            Path::new("."),
            Path::new("in.mp4"),
            Path::new("out.mp4"),
            &options,
            super::SourceClock::default(),
            &[],
            None,
            &crate::ffmpeg_encoders::CodecChoice::legacy_h264(),
        );
        assert!(args.contains(&"-y".to_string()));
        assert!(!args.contains(&"-n".to_string()));
        assert!(args.contains(&"libx264".to_string()));
        assert_eq!(args.last().map(String::as_str), Some("out.mp4"));
    }

    /// Fix round 11 H5: the export log records the version the caller
    /// asked before encoding (from the binary that encoded), never a fresh
    /// query made after the clip was written.
    #[test]
    fn export_log_records_the_version_asked_before_encoding() {
        let case = std::env::temp_dir().join(format!("ft-export-ver-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&case);
        let clips = case.join("artifacts/clips");
        std::fs::create_dir_all(&clips).unwrap();
        let output = clips.join("clip.mp4");
        std::fs::write(&output, b"clip").unwrap();
        let options = ExportOptions {
            format: ExportFormat::Mp4,
            start_seconds: None,
            duration_seconds: None,
            from_proxy: false,
            output_path: None,
            timeout_secs: None,
            burn_in: None,
            hash_source: false,
        };
        super::write_export_log(
            &case,
            "vid-1",
            Path::new("in.mp4"),
            &output,
            &options,
            None,
            None,
            &crate::ffmpeg_encoders::CodecChoice::legacy_h264(),
            "ffmpeg version OLD-BUILD-before-install",
            super::SourceClock::default(),
            &[],
            None,
            None,
            None,
            &[],
        )
        .unwrap();
        let log = std::fs::read_to_string(clips.join("export-log.jsonl")).unwrap();
        let line: serde_json::Value = serde_json::from_str(log.lines().next().unwrap()).unwrap();
        assert_eq!(
            line["ffmpeg_version"], "ffmpeg version OLD-BUILD-before-install",
            "{line}"
        );
        let _ = std::fs::remove_dir_all(&case);
    }

    /// LGPL-like fake ffmpeg -> h264_mf + aac; full -> libx264 unchanged;
    /// no H.264 -> mpeg4 (still mp4). AVI uses MP2 when libmp3lame is absent.
    #[test]
    fn export_args_follow_detected_encoders() {
        use crate::ffmpeg_encoders::{self as enc, tests as fixtures};
        let dir = std::env::temp_dir().join(format!("ft-export-enc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut options = ExportOptions {
            format: ExportFormat::Mp4,
            start_seconds: None,
            duration_seconds: None,
            from_proxy: false,
            output_path: None,
            timeout_secs: None,
            burn_in: None,
            hash_source: false,
        };
        let args_for = |name: &str, listing: &str, options: &ExportOptions| {
            let encoders = enc::for_binary(&fixtures::fake_ffmpeg(&dir.join(name), listing));
            assert!(encoders.probed());
            let codecs = super::export_codecs(&encoders, options.format);
            ffmpeg_export_args(
                Path::new("."),
                Path::new("in.mp4"),
                Path::new("out.mp4"),
                options,
                super::SourceClock::default(),
                &[],
                None,
                &codecs,
            )
        };
        let lgpl = args_for("lgpl", fixtures::LGPL, &options);
        assert!(
            lgpl.windows(2).any(|w| w == ["-c:v", "h264_mf"]),
            "{lgpl:?}"
        );
        assert!(lgpl.windows(2).any(|w| w == ["-rate_control", "quality"]));
        assert!(!lgpl.contains(&"libx264".to_string()) && !lgpl.contains(&"-crf".to_string()));
        assert!(lgpl.windows(2).any(|w| w == ["-c:a", "aac"]));
        assert!(lgpl.windows(2).any(|w| w == ["-f", "mp4"]));
        let full = args_for("full", fixtures::FULL, &options);
        assert_eq!(
            full,
            ffmpeg_export_args(
                Path::new("."),
                Path::new("in.mp4"),
                Path::new("out.mp4"),
                &options,
                super::SourceClock::default(),
                &[],
                None,
                &enc::CodecChoice::legacy_h264(),
            )
        );
        assert!(full.windows(2).any(|w| w == ["-crf", "20"]));
        let bare = args_for("bare", fixtures::BARE, &options);
        assert!(bare.windows(2).any(|w| w == ["-c:v", "mpeg4"]), "{bare:?}");
        assert!(bare.windows(2).any(|w| w == ["-f", "mp4"]));

        options.format = ExportFormat::Avi;
        let avi = args_for("lgpl", fixtures::LGPL, &options);
        assert!(avi.windows(2).any(|w| w == ["-c:a", "mp2"]), "{avi:?}");
        let avi_full = args_for("full", fixtures::FULL, &options);
        assert!(avi_full.windows(2).any(|w| w == ["-c:a", "libmp3lame"]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unescapes_tsv_paths() {
        assert_eq!(tsv_unescape("a\\tb\\\\c"), "a\tb\\c");
    }

    /// C12: only the scanner's exact id form counts as an index id.
    #[test]
    fn index_video_id_table() {
        use super::is_index_video_id;
        for ok in ["vid_000001", "vid_123456", "vid_0000001234"] {
            assert!(is_index_video_id(ok), "{ok}");
        }
        for bad in [
            "vid_1",
            "vid_00001",
            "vid_x",
            "vid_000001/../x",
            "vid_x\\..\\..\\f.mp4",
            "vid_000001 ",
            "vid_",
            "VID_000001",
            "carve_000001",
            "vid_٠٠٠٠٠١",
        ] {
            assert!(!is_index_video_id(bad), "{bad}");
        }
    }

    /// C12: a `vid_`-prefixed selector is never resolved as a path — the
    /// traversal form used to reach any file (Windows resolves `..`
    /// lexically, so `vid_x` need not exist), and a well-formed id is
    /// looked up in the index only.
    #[test]
    fn vid_selectors_resolve_through_the_index_only() {
        use super::resolve_video_source;
        let dir = std::env::temp_dir().join(format!("ft-c12-resolve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("db")).unwrap();
        let target = dir.join("outside.mp4");
        std::fs::write(&target, b"x").unwrap();
        let cwd = std::env::current_dir().unwrap();
        let depth = cwd.components().count();
        let mut rel = String::from("vid_x");
        for _ in 0..depth {
            rel.push_str("/..");
        }
        let tail: std::path::PathBuf = target
            .components()
            .filter(|c| matches!(c, std::path::Component::Normal(_)))
            .collect();
        rel.push('/');
        rel.push_str(&tail.to_string_lossy().replace('\\', "/"));
        let err = resolve_video_source(&dir, &rel).unwrap_err();
        assert!(err.contains("invalid video id"), "{err}");
        // Well-formed id: index only.
        let indexed = dir.join("indexed.mp4");
        std::fs::write(&indexed, b"y").unwrap();
        std::fs::write(
            dir.join("db/video_paths.tsv"),
            format!(
                "id\tsource_path\trelative_path\nvid_000001\t{}\tindexed.mp4\n",
                indexed.display()
            ),
        )
        .unwrap();
        let resolved = resolve_video_source(&dir, "vid_000001").unwrap();
        assert!(resolved.ends_with("indexed.mp4"), "{resolved:?}");
        assert!(resolve_video_source(&dir, "vid_000002").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// C6: a frame grab that never finishes is killed at the bound and
    /// leaves neither the thumbnail nor its `.part` behind.
    #[test]
    fn review_thumbnail_grab_is_bounded() {
        use super::extract_review_thumbnail;
        let dir = std::env::temp_dir().join(format!("ft-c6-thumb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fake = if cfg!(windows) {
            let path = dir.join("hang.cmd");
            // Idle, not a CPU-pinning `goto` loop (parallel tests).
            std::fs::write(
                &path,
                "@echo off\r\n:spin\r\nping -n 2 127.0.0.1 >nul 2>&1\r\ngoto spin\r\n",
            )
            .unwrap();
            path
        } else {
            let path = dir.join("hang.sh");
            std::fs::write(
                &path,
                "#!/bin/sh\n[ \"$1\" = --warm ] && exit 0\nexec sleep 60\n",
            )
            .unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
                crate::test_support::warm_unix_script(&path);
            }
            path
        };
        let output = dir.join("vid_000001.jpg");
        let started = std::time::Instant::now();
        let result = extract_review_thumbnail(&fake, "in.mp4", &output, None, "5", 1);
        assert!(result.is_err());
        assert!(
            started.elapsed() < std::time::Duration::from_secs(30),
            "{:?}",
            started.elapsed()
        );
        assert!(!output.exists());
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.contains(".part"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A copy killed partway used to stay in the case for good, and every
    /// later burn-in failed on it.
    #[test]
    fn a_torn_staged_file_is_replaced() {
        let dir = std::env::temp_dir().join(format!("frametrace-stage-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (font, staged) = (dir.join("font.ttf"), dir.join("staged.ttf"));
        std::fs::write(&font, b"whole font").unwrap();
        std::fs::write(&staged, b"who").unwrap();
        super::stage_file(&font, &staged).unwrap();
        assert_eq!(std::fs::read(&staged).unwrap(), b"whole font");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2, "no leftovers");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The label file is named inside a filter option, where `'` and `%`
    /// of the clip's own name broke the export.
    #[test]
    fn burn_in_label_file_name_needs_no_escaping() {
        let name = |clip: &str| {
            let path = super::burn_in_label_path(&Path::new("clips").join(clip));
            assert_eq!(path.parent(), Some(Path::new("clips")));
            path.file_name().unwrap().to_str().unwrap().to_string()
        };
        // A backslash is part of a name only where it is not a separator.
        let odd = name(if cfg!(windows) {
            "50% '확인', a.mp4"
        } else {
            "50% '확인', a:b\\c.mp4"
        });
        assert!(
            odd.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
            "{odd}"
        );
        assert_ne!(name("가.mp4"), name("나.mp4"));
    }

    #[test]
    fn burn_in_filter_stamps_label_hash_and_timecode() {
        let spec = super::BurnInSpec {
            exhibit: "갑 제3호증".to_string(),
        };
        let filter = super::burn_in_filter(
            Path::new("."),
            Path::new("in.mp4"),
            &spec,
            Some("clip.burn-in.txt"),
            Some("0123456789abcdef"),
            5.0,
        );
        assert!(filter.contains("drawtext"));
        assert!(
            filter.contains("pts\\:hms\\:5.000"),
            "ms timecode: {filter}"
        );
        assert!(
            filter.contains("textfile='clip.burn-in.txt'"),
            "label rides a UTF-8 sidecar so non-ASCII argv never mangles it: {filter}"
        );
        // "할인율 50%" in the label: with text expansion on, drawtext meets a
        // stray `%` and draws nothing at all — no exhibit, case id or hash —
        // while ffmpeg still exits 0.
        assert!(
            filter.contains("textfile='clip.burn-in.txt':expansion=none"),
            "{filter}"
        );
        let info = super::burn_in_info_text(
            Path::new("."),
            Path::new("in.mp4"),
            &spec,
            Some("0123456789abcdef"),
        );
        assert!(info.contains("갑 제3호증"), "exhibit label: {info}");
        assert!(info.contains("sha256:01234567"), "hash prefix: {info}");
    }

    #[test]
    fn burn_in_prefers_fresh_digest_over_unhashed() {
        let spec = super::BurnInSpec {
            exhibit: String::new(),
        };
        let info = super::burn_in_info_text(
            Path::new("."),
            Path::new("in.mp4"),
            &spec,
            Some("feedface01234567"),
        );
        assert!(
            info.contains("sha256:feedface"),
            "export-time digest should label the clip: {info}"
        );
        assert!(!info.contains("unhashed"), "{info}");
    }

    #[test]
    fn drawtext_escapes_filter_graph_chars() {
        assert_eq!(
            super::escape_drawtext("a:b,c'd\\e%f"),
            "a\\:b\\,c\\'d\\\\e%%f"
        );
    }
}

pub(crate) fn media_path(path: &Path) -> Result<&str, String> {
    path.to_str().ok_or_else(|| {
        "non-Unicode media path cannot be represented losslessly for this tool".into()
    })
}

fn publish_thumbnail(
    source: &Path,
    input_sha: &str,
    part: &Path,
    output: &Path,
) -> Result<(), String> {
    let input_stamp = crate::media_receipt::stamp(source).unwrap_or_default();
    if audit::digest_file(source)? != input_sha {
        return Err("thumbnail source changed during extraction".into());
    }
    let output_sha = audit::digest_file(part)?;
    std::fs::rename(part, output).map_err(|e| format!("failed to publish thumbnail: {e}"))?;
    crate::util::write_text_atomic(
        &output.with_extension("jpg.sha256"),
        &format!(
            "{input_sha} {output_sha} {input_stamp} {} seek-v2 0:v:0",
            crate::media_receipt::stamp(output).unwrap_or_default()
        ),
    )
    .map_err(|e| e.to_string())
}

pub(crate) fn thumbnail_matches(source: &Path, output: &Path, indexed: Option<&str>) -> bool {
    check_thumbnail(source, output, indexed, None, &mut Default::default()) == Some(true)
}

/// Whether the receipt names the video track, for a picture that matches
/// its receipt and the source.
fn check_thumbnail(
    source: &Path,
    output: &Path,
    indexed: Option<&str>,
    format: Option<&str>,
    sources: &mut crate::media_receipt::ReviewSources,
) -> Option<bool> {
    let text = std::fs::read_to_string(output.with_extension("jpg.sha256")).ok()?;
    // Earlier MPEG-TS previews could show the next keyframe. Refresh once
    // when the original is available, keeping verified offline copies usable.
    if !text.ends_with(" seek-v2 0:v:0")
        && (format == Some("mpegts")
            || source.extension().is_some_and(|ext| {
                ["ts", "mts", "m2ts"]
                    .iter()
                    .any(|known| ext.eq_ignore_ascii_case(known))
            }))
        && source.is_file()
    {
        return None;
    }
    let mut parts = text.split(' ');
    let (input, sha) = (parts.next()?, parts.next()?);
    (sources.source_matches(source, indexed, input, parts.next())
        && crate::media_receipt::matches(output, sha, parts.next()))
    .then(|| text.ends_with(" 0:v:0"))
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ReviewThumbnail {
    Current,
    Stale,
    /// Made of this source by a version that let ffmpeg choose the video
    /// track, and the index does not tell how many the source has: it may
    /// show another camera.
    TrackUnknown,
}

pub(crate) fn review_thumbnail(
    row: &serde_json::Value,
    output: &Path,
    sources: &mut crate::media_receipt::ReviewSources,
) -> ReviewThumbnail {
    let Some(source) = crate::model::record_os_path(row) else {
        return ReviewThumbnail::Stale;
    };
    let tracks = video_tracks(&row["ffprobe"]);
    match check_thumbnail(
        &source,
        output,
        row["sha256"].as_str(),
        row["format_name"].as_str(),
        sources,
    ) {
        Some(true) => return ReviewThumbnail::Current,
        Some(false) => {}
        None if tracks.is_none_or(|count| count < 2)
            && matches!(output.with_extension("jpg.sha256").try_exists(), Ok(false))
            && output.is_file()
            && sources.legacy_source(
                &source,
                row["size_bytes"].as_u64(),
                row["modified_unix"].as_u64(),
                row["modified_nanos"]
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok()),
                output
                    .metadata()
                    .ok()
                    .and_then(|meta| crate::audit::modified_nanos(&meta))
                    .map(|ns| (ns / 1_000_000_000) as u64),
            ) => {}
        None => return ReviewThumbnail::Stale,
    }
    match tracks {
        Some(1) => ReviewThumbnail::Current,
        Some(2..) => ReviewThumbnail::Stale,
        _ => ReviewThumbnail::TrackUnknown,
    }
}

/// The number of video tracks in ffprobe's JSON.
fn video_tracks(probe: &serde_json::Value) -> Option<usize> {
    let streams = probe["streams"].as_array()?;
    Some(
        streams
            .iter()
            .filter(|stream| stream["codec_type"] == "video")
            .count(),
    )
}

/// Settles [`ReviewThumbnail::TrackUnknown`]: with one video track there
/// was nothing to choose.
pub(crate) fn has_one_video_track(source: &Path) -> bool {
    crate::ffprobe::probe(source)
        .raw_json
        .and_then(|json| serde_json::from_str(&json).ok())
        .and_then(|probe| video_tracks(&probe))
        == Some(1)
}

/// For pictures left out because their source is not there to ask.
pub(crate) fn withheld_thumbnails_note(count: usize) -> String {
    format!(
        "이전 판에서 만든 검토 사진 {count}장은 어느 카메라의 화면인지 원본 없이는 확인할 수 없어 표시하지 않습니다. 원본을 연결하고 리뷰를 다시 만드십시오."
    )
}

#[test]
fn old_pictures_need_a_known_single_track() {
    let root = crate::util::unique_dir(&std::env::temp_dir().join("ft-thumb-track"));
    let (source, picture) = (root.join("source"), root.join("image.jpg"));
    let part = root.join("part");
    std::fs::write(&source, "a").unwrap();
    std::fs::write(&part, "frame").unwrap();
    let hash = audit::digest_file(&source).unwrap();
    publish_thumbnail(&source, &hash, &part, &picture).unwrap();
    let state = |probe: serde_json::Value| {
        let row = serde_json::json!({"source_path": source, "sha256": hash, "ffprobe": probe});
        review_thumbnail(&row, &picture, &mut Default::default())
    };
    let streams = |count: usize| {
        let video = serde_json::json!({"codec_type": "video"});
        serde_json::json!({"streams": vec![video; count]})
    };
    assert_eq!(state(streams(2)), ReviewThumbnail::Current);
    assert_eq!(state(serde_json::Value::Null), ReviewThumbnail::Current);
    let receipt = picture.with_extension("jpg.sha256");
    let text = std::fs::read_to_string(&receipt).unwrap();
    std::fs::write(&receipt, text.strip_suffix(" 0:v:0").unwrap()).unwrap();
    assert_eq!(state(streams(1)), ReviewThumbnail::Current);
    assert_eq!(state(streams(2)), ReviewThumbnail::Stale);
    assert_eq!(
        state(serde_json::Value::Null),
        ReviewThumbnail::TrackUnknown
    );
    std::fs::remove_file(&source).unwrap();
    assert_eq!(
        state(serde_json::Value::Null),
        ReviewThumbnail::TrackUnknown
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn redo_thumbnail_receipt() {
    let root = std::env::temp_dir().join(format!("ft-receipt-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let src = root.join("source");
    let dst = root.join("image.jpg");
    let part = root.join("part");
    std::fs::write(&src, "a").unwrap();
    std::fs::write(&part, "frame").unwrap();
    let hash = audit::digest_file(&src).unwrap();
    publish_thumbnail(&src, &hash, &part, &dst).unwrap();
    assert!(thumbnail_matches(&src, &dst, Some(&hash)));
    std::fs::remove_file(&src).unwrap();
    assert!(thumbnail_matches(&src, &dst, None));
    assert!(!thumbnail_matches(&src, &dst, Some("different")));
    std::fs::write(&src, "b").unwrap();
    assert!(!thumbnail_matches(&src, &dst, None));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn old_ts_preview_is_refreshed_only_when_the_source_is_available() {
    let dir = crate::util::unique_dir(&std::env::temp_dir().join("ft-ts-preview"));
    let src = dir.join("camera.TS");
    let dst = dir.join("preview.jpg");
    let part = dir.join("part");
    std::fs::write(&src, "stream").unwrap();
    std::fs::write(&part, "image").unwrap();
    let hash = audit::digest_file(&src).unwrap();
    publish_thumbnail(&src, &hash, &part, &dst).unwrap();
    let row = serde_json::json!({"source_path":src,"sha256":hash,"format_name":"mpegts"});
    let state = || review_thumbnail(&row, &dst, &mut Default::default());
    assert_eq!(state(), ReviewThumbnail::Current);
    let receipt = dst.with_extension("jpg.sha256");
    let text = std::fs::read_to_string(&receipt).unwrap();
    std::fs::write(&receipt, text.replace(" seek-v2", "")).unwrap();
    assert_eq!(state(), ReviewThumbnail::Stale);
    assert!(!thumbnail_matches(&src, &dst, Some(&hash)));
    std::fs::remove_file(src).unwrap();
    assert_eq!(state(), ReviewThumbnail::Current);
    std::fs::remove_dir_all(dir).unwrap();
}
