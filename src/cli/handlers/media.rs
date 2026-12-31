use super::*;
use crate::artifacts::{self, ProxyOptions, ThumbnailOptions};
use crate::audit;
use crate::case_db;
use crate::telemetry;
use crate::tool_policy::require_case_output_path;
use crate::transcode;
use crate::util::{json_escape, print_result_warning};
use crate::validation::{self, ValidationOptions};
use crate::video_export::{self, ExportOptions};
use std::path::{Path, PathBuf};

pub fn export_dav(
    case_dir: &Path,
    dav_file: &Path,
    output: Option<PathBuf>,
    timeout_secs: Option<u64>,
) -> Result<(), String> {
    ensure_case(case_dir)?;
    let job = case_db::start_job(case_dir, "export-dav", dav_file, None, "{}")?;
    let result = export_dav_inner(case_dir, dav_file, output, timeout_secs);
    if let Err(err) = &result {
        // Early failures (bad output path, unparseable DAV, remux, digest)
        // must fail the job row too — otherwise `running` leaks forever.
        let _ = case_db::fail_job(case_dir, &job.job_id, err);
    }
    result?;
    case_db::complete_job(case_dir, &job.job_id, 1, "export-dav completed")?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn export_dav_inner(
    case_dir: &Path,
    dav_file: &Path,
    output: Option<PathBuf>,
    timeout_secs: Option<u64>,
) -> Result<(), String> {
    export_dav_with(
        case_dir,
        dav_file,
        output,
        &|dav, mp4, channel, fallback| {
            crate::dav::remux_with_fallback(dav, mp4, channel, fallback, timeout_secs)
        },
    )
}

/// The DAV remux step `export_dav_with` runs (ffmpeg in production,
/// injected by tests): source, output, split channel and fallback channel.
type DavRemux<'a> =
    &'a dyn Fn(&Path, &Path, Option<u16>, Option<u16>) -> Result<&'static str, String>;

/// `x.mp4` → `x-ch1.mp4`.
fn channel_output_path(path: &Path, channel: u16) -> PathBuf {
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_string())
        .unwrap_or_else(|| "dav".to_string());
    let name = match path.extension() {
        Some(ext) => format!("{stem}-ch{channel}.{}", ext.to_string_lossy()),
        None => format!("{stem}-ch{channel}"),
    };
    path.with_file_name(name)
}

/// [`export_dav_inner`] with the remux step made explicit.
fn export_dav_with(
    case_dir: &Path,
    dav_file: &Path,
    output: Option<PathBuf>,
    remux: DavRemux<'_>,
) -> Result<(), String> {
    // Type gate: ffmpeg can remux an ordinary MP4 with `-c copy`, so success
    // alone never proved DAV input. Require DAV/DAHUA magic up front so
    // non-DAV files are rejected as "not a DAV container" instead of being
    // silently counted as DAV exports.
    {
        let mut head = [0u8; 5];
        let mut f = std::fs::File::open(dav_file)
            .map_err(|err| format!("failed to open DAV {}: {err}", dav_file.display()))?;
        let read = std::io::Read::read(&mut f, &mut head)
            .map_err(|err| format!("failed to read DAV header: {err}"))?;
        if !crate::dav::is_dav_header(&head[..read]) {
            return Err(format!(
                "not a DAV container (missing DHAV/DAHUA magic): {}",
                dav_file.display()
            ));
        }
    }

    let stem = dav_file
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("dav");

    // E10/R5-P4: the frame count is a side measurement. A frame walk that
    // fails is recorded as a warning with null counts (never as 0) — it
    // must not stop ffmpeg's own demuxer from exporting the recording.
    let (seen, frame_count_error) = crate::dav::inspect_channels(dav_file)
        .unwrap_or_else(|err| (Default::default(), Some(err)));
    if let Some(err) = &frame_count_error {
        eprintln!(
            "warning: DAV frame count could not be verified ({err}); the export continues and the log records the counts as unknown"
        );
    }

    // Hunt 1228 P1-1: FFmpeg's dhav demuxer has one video stream, so a
    // recording of several cameras would come out as one video alternating
    // them. Each channel becomes its own MP4 through the ES path instead.
    // Of a damaged recording, the frames before the damage.
    let split: Vec<(u16, u64)> = if seen.video_frames_by_channel.len() > 1 {
        seen.video_frames_by_channel
            .iter()
            .map(|(channel, count)| (*channel, *count))
            .collect()
    } else {
        Vec::new()
    };
    let fallback = if split.is_empty() && frame_count_error.is_some() {
        seen.first_video_channel
    } else {
        None
    };
    let summary = frame_count_error.is_none().then_some(seen);
    let targets: Vec<(Option<u16>, PathBuf)> = if split.is_empty() {
        let path = output.unwrap_or_else(|| {
            crate::util::unique_available_path(
                &case_dir.join("artifacts/clips").join(format!("{stem}.mp4")),
            )
        });
        vec![(None, path)]
    } else {
        split
            .iter()
            .map(|(channel, _)| {
                let path = match &output {
                    Some(path) => channel_output_path(path, *channel),
                    None => crate::util::unique_available_path(
                        &case_dir
                            .join("artifacts/clips")
                            .join(format!("{stem}-ch{channel}.mp4")),
                    ),
                };
                (Some(*channel), path)
            })
            .collect()
    };
    for (_, path) in &targets {
        require_case_output_path(case_dir, path, "DAV export")?;
        if path.exists() {
            return Err(format!(
                "output already exists: {} (choose a new --output path)",
                path.display()
            ));
        }
    }
    if !split.is_empty() {
        print_result_warning(&format!(
            "이 DAV 파일에는 카메라 {}대가 섞여 있어 채널마다 MP4를 따로 만듭니다 ({}) — ffmpeg의 dhav 디먹서는 채널을 한 영상에 섞으므로 쓰지 않았고, 소리는 담기지 않습니다",
            split.len(),
            split
                .iter()
                .map(|(channel, count)| format!("channel {channel}: {count} frames"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
        if let Some(err) = &frame_count_error {
            print_result_warning(&format!(
                "녹화가 손상되어 손상 지점 앞의 프레임만 담았습니다 ({err})"
            ));
        }
    }

    // Every output is made before any is logged: a channel that fails
    // removes what this export already wrote.
    let mut made: Vec<(Option<u16>, PathBuf, &'static str, String)> = Vec::new();
    for (channel, path) in targets {
        let produced = remux(dav_file, &path, channel, fallback)
            .inspect_err(|_| {
                let _ = std::fs::remove_file(&path);
            })
            .and_then(|method| Ok((method, audit::digest_file(&path)?)));
        match produced {
            Ok((method, sha256)) => {
                let exported = if method == "es-extract-remux" {
                    channel.or(fallback)
                } else {
                    channel
                };
                if fallback.is_some() && exported.is_some() {
                    print_result_warning(
                        "녹화가 손상되어 손상 지점 앞의 영상만 담았습니다. 소리는 포함되지 않습니다.",
                    );
                }
                made.push((exported, path, method, sha256));
            }
            Err(err) => {
                let _ = std::fs::remove_file(&path);
                for (_, done, _, _) in &made {
                    let _ = std::fs::remove_file(done);
                }
                return Err(match channel {
                    Some(channel) => format!("channel {channel}: {err}"),
                    None => err,
                });
            }
        }
    }

    println!("dav remux complete");
    for (split_channel, requested_raw, method, output_sha256) in made {
        log_dav_export(
            case_dir,
            dav_file,
            stem,
            summary.as_ref(),
            frame_count_error.as_deref(),
            split_channel,
            &requested_raw,
            method,
            &output_sha256,
        )?;
    }
    println!("note: keep the original DAV; field validation still requires real recorder samples.");
    Ok(())
}

fn decoded_frames(output: &Path) -> Option<u64> {
    let binary = crate::tool_policy::resolve_tool_binary("ffprobe", &["ffprobe"]).ok()?;
    let mut probe = std::process::Command::new(binary);
    probe
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-count_frames",
            "-show_entries",
            "stream=nb_read_frames",
            "-of",
            "default=nw=1:nk=1",
        ])
        .arg(output);
    let result = crate::util::run_with_timeout(&mut probe, Some(600)).ok()?;
    if !result.status.success() || !result.stderr.is_empty() {
        return None;
    }
    std::str::from_utf8(&result.stdout)
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// Logs (and prints) one MP4 of an export-dav run. `split_channel`: the
/// file holds this channel alone, up to any reported damage.
#[allow(clippy::too_many_arguments)]
fn log_dav_export(
    case_dir: &Path,
    dav_file: &Path,
    stem: &str,
    summary: Option<&crate::dav::DavFrameSummary>,
    frame_count_error: Option<&str>,
    split_channel: Option<u16>,
    requested_raw: &Path,
    method: &'static str,
    output_sha256: &str,
) -> Result<(), String> {
    let validation = if method == "ffmpeg-dhav-demux" {
        "ffmpeg-native-demux"
    } else {
        "es-extract-remux-candidate"
    };
    let channel = split_channel.or_else(|| summary.and_then(|s| s.first_video_channel));

    let exported_video_frames =
        decoded_frames(requested_raw).map_or_else(|| "null".into(), |count| count.to_string());
    let count_note = if exported_video_frames == "null" {
        "output frame count not verified"
    } else {
        "decoded video frames in the first output video stream"
    };
    let channel_note = match (split_channel, method, summary) {
        (Some(_), _, None) => "observed channel up to damage, audio not carried",
        (Some(_), _, _) => {
            "one MP4 per DHAV channel, only this channel exported, audio not carried"
        }
        (None, "ffmpeg-dhav-demux", None) => "input channels unverified, stream selected by ffmpeg",
        (None, "ffmpeg-dhav-demux", Some(_)) => "single video channel exported by ffmpeg",
        _ => "only the first video channel exported, audio not carried",
    };
    let exported_note = format!("{channel_note}. {count_note}");
    let null = || "null".to_string();
    // The ES path has no time table: say which rate its frames got, on
    // what basis, and which recorded time the clip does not hold.
    let es_timing = if method == "ffmpeg-dhav-demux" {
        None
    } else {
        Some(crate::dav::es_timing(dav_file, channel)?)
    };
    let seconds = |value: Option<f64>| value.map_or_else(null, |value| format!("{value:.3}"));
    let es_frame_rate = es_timing.as_ref().map_or_else(null, |timing| {
        format!(
            "{{\"fps\":{:.3},\"basis\":\"{}\",\"clip_seconds\":{:.3},\"recorded_seconds\":{},\"missing_seconds\":{},\"clock_jumps\":{},\"largest_jump_seconds\":{}}}",
            timing.fps,
            if timing.estimated {
                "estimated — usual interval of the DHAV frame counters, applied to every frame; not a measured rate"
            } else {
                "assumed — the frame counters give no rate; playback speed not verified"
            },
            timing.clip_seconds,
            seconds(timing.recorded_seconds),
            seconds(timing.missing_seconds()),
            timing.clock_jumps,
            timing.largest_jump_seconds,
        )
    });
    let frame_count_error = frame_count_error
        .map(|err| format!("\"{}\"", json_escape(err)))
        .unwrap_or_else(null);
    let line = format!(
        "{{\"schema_version\":1,\"event\":\"export-dav\",\"selector\":\"{}\",\"source_path\":\"{}\",\"format\":\"mp4\",\"output_path\":\"{}\",\"output_sha256\":\"{}\",\"remux_method\":\"{}\",\"video_frames\":{},\"video_frames_by_channel\":{},\"audio_frames\":{},\"channel\":{},\"exported_video_frames\":{},\"exported_frames_note\":\"{}\",\"frame_count_error\":{},\"es_frame_rate\":{},\"container_validation\":\"{}\"}}",
        json_escape(stem),
        json_escape(&dav_file.to_string_lossy()),
        json_escape(&requested_raw.to_string_lossy()),
        json_escape(output_sha256),
        json_escape(method),
        summary
            .map(|s| s.video_frames().to_string())
            .unwrap_or_else(null),
        summary.map(|s| s.channels_json()).unwrap_or_else(null),
        summary
            .map(|s| s.audio_frames.to_string())
            .unwrap_or_else(null),
        channel.map(|value| value.to_string()).unwrap_or_else(null),
        exported_video_frames,
        json_escape(&exported_note),
        frame_count_error,
        es_frame_rate,
        json_escape(validation),
    );
    audit::append_chained_jsonl(&case_dir.join("artifacts/clips/export-log.jsonl"), &line)?;

    println!(
        "method: {method} · video frames: {} · channel: {}",
        exported_video_frames,
        channel
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".to_string())
    );
    if let Some(timing) = &es_timing {
        println!(
            "frame rate: {:.3} fps ({}) — 모든 프레임에 같은 간격을 매겼으며 원본의 시각이 아닙니다",
            timing.fps,
            if timing.estimated { "추정" } else { "가정" }
        );
        if timing.clock_jumps > 0 {
            print_result_warning(&format!(
                "프레임에 적힌 날짜가 {}번(가장 크게 {}초) 프레임 카운터와 맞지 않게 건너뜁니다 — 시계가 고쳐졌거나 녹화가 끊긴 것이며 둘을 구분할 수 없어, 이 시간은 녹화 시간에 넣지 않았습니다 (export-log es_frame_rate)",
                timing.clock_jumps, timing.largest_jump_seconds
            ));
        }
        if let Some(missing) = timing.missing_seconds() {
            print_result_warning(&format!(
                "녹화 시간보다 {missing:.1}초 짧습니다 — 녹화가 멈췄거나 프레임레이트가 바뀐 구간이 있어 실제보다 빠르게 재생될 수 있습니다 (export-log es_frame_rate)"
            ));
        }
    }
    println!("output: {}", requested_raw.display());
    println!("output sha256: {output_sha256}");
    Ok(())
}

/// Remuxes a Hikvision IMKH-prefixed export to MP4 (strip 40-byte header).
pub fn export_hik(
    case_dir: &Path,
    hik_file: &Path,
    output: Option<PathBuf>,
    timeout_secs: Option<u64>,
) -> Result<(), String> {
    ensure_case(case_dir)?;
    let job = case_db::start_job(case_dir, "export-hik", hik_file, None, "{}")?;
    let result = export_hik_inner(case_dir, hik_file, output, timeout_secs);
    if let Err(err) = &result {
        // Early failures must fail the job row too — otherwise `running`
        // leaks forever and the jobs table misstates what happened.
        let _ = case_db::fail_job(case_dir, &job.job_id, err);
    }
    result?;
    case_db::complete_job(case_dir, &job.job_id, 1, "export-hik completed")?;
    Ok(())
}

fn export_hik_inner(
    case_dir: &Path,
    hik_file: &Path,
    output: Option<PathBuf>,
    timeout_secs: Option<u64>,
) -> Result<(), String> {
    let stem = hik_file
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("hik");
    let requested_raw = output.unwrap_or_else(|| {
        crate::util::unique_available_path(
            &case_dir.join("artifacts/clips").join(format!("{stem}.mp4")),
        )
    });
    require_case_output_path(case_dir, &requested_raw, "Hikvision export")?;
    if requested_raw.exists() {
        return Err(format!(
            "output already exists: {} (choose a new --output path)",
            requested_raw.display()
        ));
    }

    let method = crate::hikvision::remux_imkh_to_mp4(hik_file, &requested_raw, timeout_secs)
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&requested_raw);
        })?;
    let output_sha256 = audit::digest_file(&requested_raw)?;
    let line = format!(
        "{{\"schema_version\":1,\"event\":\"export-hik\",\"selector\":\"{}\",\"source_path\":\"{}\",\"format\":\"mp4\",\"output_path\":\"{}\",\"output_sha256\":\"{}\",\"remux_method\":\"{}\",\"container_validation\":\"imkh-header-stripped-candidate\"}}",
        json_escape(stem),
        json_escape(&hik_file.to_string_lossy()),
        json_escape(&requested_raw.to_string_lossy()),
        json_escape(&output_sha256),
        json_escape(method),
    );
    audit::append_chained_jsonl(&case_dir.join("artifacts/clips/export-log.jsonl"), &line)?;

    println!("hikvision remux complete");
    println!("method: {method}");
    println!("output: {}", requested_raw.display());
    println!("output sha256: {output_sha256}");
    println!("note: keep the original export; HDD FS recovery is out of scope without a corpus.");
    Ok(())
}

pub fn export_video(case_dir: &Path, selector: &str, options: ExportOptions) -> Result<(), String> {
    ensure_case(case_dir)?;
    let result = video_export::export_video(case_dir, selector, &options)?;
    println!("video exported");
    println!("source: {}", result.source_path.display());
    println!("output: {}", result.output_path.display());
    println!("format: {}", result.format.extension());
    for warning in result.warnings() {
        print_result_warning(&warning);
    }
    Ok(())
}

pub fn transcode_queue(case_dir: &Path, only: Option<&str>, force: bool) -> Result<(), String> {
    ensure_case(case_dir)?;
    let ids: Option<Vec<String>> = only.map(|s| {
        s.split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    });
    let summary = transcode::run_queue(case_dir, ids.as_deref(), force)?;
    println!(
        "queue done: {} candidates · {} proxied · {} cached · {} failed",
        summary.total, summary.proxied, summary.skipped_existing, summary.failed
    );
    Ok(())
}

pub fn extract_telemetry(case_dir: &Path, selector: &str) -> Result<(), String> {
    ensure_case(case_dir)?;
    let (artifact, report) = telemetry::extract_telemetry(case_dir, selector)?;
    if report.unparsed_streams.is_empty() {
        println!("telemetry extracted");
    } else {
        eprintln!(
            "warning: telemetry incomplete: {}",
            report.unparsed_streams.join(" · ")
        );
    }
    println!("source: {}", report.source_path);
    println!("points: {}", report.point_count);
    println!("lane: {}", report.source);
    if let (Some(a), Some(b)) = (report.first_ts_unix, report.last_ts_unix) {
        println!("range: {} .. {}", a as i64, b as i64);
    }
    if let Some(s) = report.max_speed_kmh {
        println!("max speed: {:.1} km/h", s);
    }
    for s in &report.unparsed_streams {
        println!("unparsed: {s}");
    }
    println!("artifact: {}", artifact.display());
    Ok(())
}

pub fn make_proxy(case_dir: &Path, selector: &str, options: ProxyOptions) -> Result<(), String> {
    ensure_case(case_dir)?;
    let result = artifacts::generate_proxy(case_dir, selector, &options)?;
    println!("proxy generated");
    println!("source: {}", result.source_path.display());
    println!("output: {}", result.output_path.display());
    Ok(())
}

pub fn make_thumbnail(
    case_dir: &Path,
    selector: &str,
    options: ThumbnailOptions,
) -> Result<(), String> {
    ensure_case(case_dir)?;
    let result = artifacts::generate_thumbnail(case_dir, selector, &options)?;
    println!("thumbnail generated");
    println!("video stream: 0:v:0");
    println!("source: {}", result.source_path.display());
    println!("output: {}", result.output_path.display());
    Ok(())
}

pub fn validate_artifact(
    case_dir: &Path,
    selector: &str,
    options: ValidationOptions,
) -> Result<(), String> {
    ensure_case(case_dir)?;
    let job = case_db::start_job(
        case_dir,
        "validate-artifact",
        Path::new(selector),
        Some(1),
        &validation_options_json(&options),
    )?;
    let result = match validation::validate_artifact(case_dir, selector, &options) {
        Ok(result) => result,
        Err(err) => {
            let _ = case_db::fail_job(case_dir, &job.job_id, &err);
            return Err(err);
        }
    };
    case_db::complete_job(case_dir, &job.job_id, 1, "validate-artifact completed")?;
    println!("artifact validated");
    println!("job: {} ({})", job.job_id, job.job_type);
    println!("selector: {}", result.selector);
    println!("target: {}", result.target_path.display());
    println!("sha256: {}", result.target_sha256);
    println!("status: {}", result.validation_status);
    println!("note: {}", result.validation_note);
    if let Some(codec) = result.probe.video_codec {
        println!("video codec: {codec}");
    }
    if let Some(duration) = result.probe.duration_seconds {
        println!("duration seconds: {duration:.3}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::export_dav_with;
    use std::path::Path;
    use std::process::Command;

    /// Access units of an Annex-B stream written with `aud=1`.
    fn access_units(data: &[u8]) -> Vec<Vec<u8>> {
        let mut marks = Vec::new();
        let mut i = 0;
        while i + 4 <= data.len() {
            if &data[i..i + 4] == b"\x00\x00\x01\x09" {
                marks.push(if i > 0 && data[i - 1] == 0 { i - 1 } else { i });
                i += 4;
            } else {
                i += 1;
            }
        }
        marks.push(data.len());
        marks
            .windows(2)
            .filter(|w| w[1] > w[0])
            .map(|w| data[w[0]..w[1]].to_vec())
            .collect()
    }

    /// A DHAV video frame with the 0x80/0x81 extensions FFmpeg's demuxer
    /// reads (size, H.264 at 25 fps).
    fn dhav_frame(channel: u8, number: u32, date: u32, ts: u16, payload: &[u8]) -> Vec<u8> {
        let ext = [0x80u8, 0, 8, 8, 0x81, 0, 0x02, 25];
        let length = (24 + ext.len() + payload.len() + 8) as u32;
        let mut out = Vec::with_capacity(length as usize);
        out.extend_from_slice(b"DHAV");
        out.extend_from_slice(&[0xFD, 0, channel, 0]);
        out.extend_from_slice(&number.to_le_bytes());
        out.extend_from_slice(&length.to_le_bytes());
        out.extend_from_slice(&date.to_le_bytes());
        out.extend_from_slice(&ts.to_le_bytes());
        out.push(ext.len() as u8);
        out.push(0);
        out.extend_from_slice(&ext);
        out.extend_from_slice(payload);
        out.extend_from_slice(b"dhav");
        out.extend_from_slice(&length.to_le_bytes());
        out
    }

    /// Ten intra-coded 64x64 frames of one colour, or `None` when this
    /// ffmpeg cannot encode H.264.
    fn solid_h264(dir: &Path, color: &str) -> Option<Vec<Vec<u8>>> {
        let out = dir.join(format!("{color}.h264"));
        let status = Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg(format!("color={color}:s=64x64:r=25:d=0.4"))
            .args([
                "-c:v",
                "libx264",
                "-g",
                "1",
                "-bf",
                "0",
                "-x264-params",
                "aud=1",
            ])
            .args(["-pix_fmt", "yuv420p", "-f", "h264"])
            .arg(&out)
            .status()
            .ok()?;
        status
            .success()
            .then(|| access_units(&std::fs::read(&out).unwrap()))
    }

    /// `R`/`B` per decoded picture of `mp4`.
    fn picture_colors(mp4: &Path) -> String {
        let pixels = Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(mp4)
            .args(["-vf", "scale=1:1,format=rgb24", "-f", "rawvideo", "-"])
            .output()
            .unwrap()
            .stdout;
        pixels
            .chunks(3)
            .map(|p| if p[0] > p[2] { 'R' } else { 'B' })
            .collect()
    }

    /// Hunt 1228 P1-1: a two-camera DAV (channel 0 red, channel 1 blue,
    /// interleaved) went through FFmpeg's dhav demuxer as ONE stream of 20
    /// pictures alternating the cameras. It is now exported as one MP4 per
    /// channel, each logged with its own frame count; a proxy or clip made
    /// straight from the DAV is refused with the channels named.
    #[test]
    fn two_camera_dav_is_exported_one_mp4_per_channel_never_mixed() {
        if crate::tool_policy::resolve_tool_binary("ffmpeg", &["ffmpeg"]).is_err() {
            eprintln!("skipping: ffmpeg not on PATH");
            return;
        }
        let case = std::env::temp_dir().join(format!("ft-hunt-dav2ch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&case);
        std::fs::create_dir_all(case.join("artifacts/clips")).unwrap();
        let (Some(red), Some(blue)) = (solid_h264(&case, "red"), solid_h264(&case, "blue")) else {
            eprintln!("skipping: this ffmpeg has no libx264");
            let _ = std::fs::remove_dir_all(&case);
            return;
        };
        let date = (26u32 << 26) | (12 << 22) | (1 << 17) | (10 << 12);
        let mut dav = Vec::new();
        let mut number = 0;
        for i in 0..red.len().min(blue.len()) {
            for (channel, stream) in [(0u8, &red), (1u8, &blue)] {
                dav.extend(dhav_frame(
                    channel,
                    number,
                    date,
                    (i * 40) as u16,
                    &stream[i],
                ));
                number += 1;
            }
        }
        let dav_path = case.join("two-cams.dav");
        std::fs::write(&dav_path, &dav).unwrap();

        super::export_dav_inner(&case, &dav_path, None, Some(60)).unwrap();
        let ch0 = case.join("artifacts/clips/two-cams-ch0.mp4");
        let ch1 = case.join("artifacts/clips/two-cams-ch1.mp4");
        assert!(!case.join("artifacts/clips/two-cams.mp4").exists());
        assert_eq!(picture_colors(&ch0), "R".repeat(10));
        assert_eq!(picture_colors(&ch1), "B".repeat(10));
        let log = std::fs::read_to_string(case.join("artifacts/clips/export-log.jsonl")).unwrap();
        let entries: Vec<serde_json::Value> = log
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(entries.len(), 2, "{log}");
        for (entry, channel) in entries.iter().zip([0, 1]) {
            assert_eq!(entry["channel"], channel, "{entry}");
            assert_eq!(entry["exported_video_frames"], 10, "{entry}");
            let note = entry["exported_frames_note"].as_str().unwrap();
            assert!(note.contains("only this channel") && note.contains("audio not carried"));
            assert_eq!(entry["remux_method"], "es-extract-remux", "{entry}");
            assert_eq!(entry["video_frames_by_channel"]["0"], 10, "{entry}");
            assert_eq!(entry["video_frames_by_channel"]["1"], 10, "{entry}");
        }

        let selector = dav_path.to_string_lossy().to_string();
        let err = crate::artifacts::generate_proxy(
            &case,
            &selector,
            &crate::artifacts::ProxyOptions::default(),
        )
        .unwrap_err();
        assert!(
            err.contains("channel 0: 10 frames, channel 1: 10 frames"),
            "{err}"
        );
        let options = crate::video_export::ExportOptions {
            format: crate::video_export::ExportFormat::Mp4,
            start_seconds: None,
            duration_seconds: None,
            from_proxy: false,
            output_path: None,
            timeout_secs: Some(60),
            burn_in: None,
            hash_source: false,
        };
        let err = crate::video_export::export_video(&case, &selector, &options).unwrap_err();
        assert!(
            err.contains("channel 0: 10 frames, channel 1: 10 frames"),
            "{err}"
        );
        let _ = std::fs::remove_dir_all(&case);
    }

    #[test]
    fn partial_header_preserves_the_observed_channel_and_its_timing() {
        let case = crate::util::unique_dir(&std::env::temp_dir().join("dav-prefix"));
        std::fs::create_dir_all(case.join("artifacts/clips")).unwrap();
        let dav = case.join("cut.dav");
        let out = case.join("artifacts/clips/cut.mp4");
        let mut bytes = Vec::new();
        for i in 0..4 {
            bytes.extend(dhav_frame(7, i, 0, i as u16 * 100, b"frame"));
        }
        bytes.extend_from_slice(b"DHA");
        std::fs::write(&dav, bytes).unwrap();
        export_dav_with(&case, &dav, Some(out), &|input, path, split, fallback| {
            assert_eq!((split, fallback), (None, Some(7)));
            let (_, count, channel) = crate::dav::extract_video_es(input, path, fallback)?;
            assert_eq!((count, channel), (4, Some(7)));
            Ok("es-extract-remux")
        })
        .unwrap();
        let log =
            crate::audit::read_lane_rows(&case.join("artifacts/clips/export-log.jsonl")).unwrap();
        let row = &log.usable().next_back().unwrap().value;
        assert_eq!(row["channel"], 7);
        assert_eq!(row["es_frame_rate"]["fps"], 10.0);
        assert!(row["video_frames"].is_null());
        assert!(row["frame_count_error"].is_string());
        std::fs::remove_dir_all(case).unwrap();
    }

    /// R5-P4: a DAV whose frames cannot all be walked is still exported by
    /// ffmpeg's demuxer; the counts are logged as unknown (null) with the
    /// reason — never as 0, and never as a refused export.
    #[test]
    fn dav_export_continues_when_the_frame_count_fails() {
        let case = std::env::temp_dir().join(format!("ft-r5-p4-dav-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&case);
        std::fs::create_dir_all(case.join("artifacts/clips")).unwrap();
        let dav = case.join("broken.dav");
        let mut bytes = b"DHAV\xFD".to_vec();
        bytes.extend_from_slice(&[0u8; 40]);
        std::fs::write(&dav, &bytes).unwrap();
        assert!(
            crate::dav::summarize_frames(&dav).is_err(),
            "fixture must break the walk"
        );
        let remux = |_: &Path,
                     mp4: &Path,
                     _: Option<u16>,
                     _: Option<u16>|
         -> Result<&'static str, String> {
            std::fs::write(mp4, b"mp4 bytes").map_err(|e| e.to_string())?;
            Ok("ffmpeg-dhav-demux")
        };
        let out = case.join("artifacts/clips/broken.mp4");
        export_dav_with(&case, &dav, Some(out.clone()), &remux).expect("export proceeds");
        assert_eq!(std::fs::read(&out).unwrap(), b"mp4 bytes");
        let log = std::fs::read_to_string(case.join("artifacts/clips/export-log.jsonl")).unwrap();
        let entry: serde_json::Value = serde_json::from_str(log.lines().next().unwrap()).unwrap();
        assert_eq!(entry["event"], "export-dav");
        assert!(entry["video_frames"].is_null(), "{entry}");
        assert!(entry["audio_frames"].is_null(), "{entry}");
        assert!(entry["video_frames_by_channel"].is_null(), "{entry}");
        assert!(
            entry["frame_count_error"]
                .as_str()
                .is_some_and(|e| !e.is_empty()),
            "{entry}"
        );
        let _ = std::fs::remove_dir_all(&case);
    }
}

#[test]
fn redo_unknown_export_count() {
    let case = std::env::temp_dir().join(format!("ft-dav-{}", std::process::id()));
    std::fs::create_dir_all(case.join("artifacts/clips")).unwrap();
    let out = case.join("clip.mp4");
    std::fs::write(&out, b"bad").unwrap();
    let summary = crate::dav::DavFrameSummary {
        video_frames_by_channel: [(0, 15)].into(),
        audio_frames: 0,
        first_video_channel: Some(0),
    };
    log_dav_export(
        &case,
        &case.join("a.dav"),
        "clip",
        Some(&summary),
        None,
        None,
        &out,
        "ffmpeg-dhav-demux",
        "abc",
    )
    .unwrap();
    let log = audit::read_lane_rows(&case.join("artifacts/clips/export-log.jsonl")).unwrap();
    let row = &log.usable().next_back().unwrap().value;
    assert!(row["exported_video_frames"].is_null());
    std::fs::remove_dir_all(case).unwrap();
}
