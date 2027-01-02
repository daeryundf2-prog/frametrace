//! Integration tests that actually execute ffmpeg/ffprobe through the real
//! binary. Gated behind `FRAMETRACE_IT=1` so the default suite stays fast and
//! dependency-free:
//!
//! ```text
//! FRAMETRACE_IT=1 cargo test --test integration_tools -- --ignored
//! ```

mod common;
use common::IsolatedCommand;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn integration_enabled() -> bool {
    std::env::var("FRAMETRACE_IT").as_deref() == Ok("1")
}

fn ffmpeg_binary() -> Option<PathBuf> {
    find_tool("ffmpeg")
}

fn find_tool(name: &str) -> Option<PathBuf> {
    // tools/bin next to the test binary first, then PATH.
    for suffix in [name, &format!("{name}.exe")] {
        if let Ok(exe) = std::env::current_exe() {
            let candidate = exe.parent().unwrap().join("tools/bin").join(suffix);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    // `where` is Windows-only; use `which` on unix so the IT layer runs
    // outside Windows CI as well.
    let lookup = if cfg!(windows) { "where" } else { "which" };
    let output = Command::new(lookup).arg(name).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let first = String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()?
        .trim()
        .to_string();
    if first.is_empty() {
        None
    } else {
        Some(PathBuf::from(first))
    }
}

fn unique_dir(name: &str) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!("{name}_{}_{}", std::process::id(), stamp))
}

fn run_binary(exe: &Path, args: &[&str]) {
    let output = Command::new(exe)
        .args(args)
        .isolated()
        .output()
        .expect("run frametrace");
    assert!(
        output.status.success(),
        "command failed: {:?}\nstdout: {}\nstderr: {}",
        args,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn make_video(ffmpeg: &Path, path: &Path, color: &str, seconds: u32) {
    let output = Command::new(ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            &format!("color=c={color}:s=320x240:r=12:d={seconds}"),
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
        ])
        .arg(path)
        .output()
        .expect("run ffmpeg");
    assert!(
        output.status.success(),
        "ffmpeg failed for {path:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn read_file(path: &Path) -> String {
    String::from_utf8_lossy(&std::fs::read(path).expect("read file")).to_string()
}

fn thumbnail_case(name: &str, video: &Path, hashed: bool) -> PathBuf {
    let exe = Path::new(env!("CARGO_BIN_EXE_frametrace"));
    let case = unique_dir(name);
    run_binary(exe, &["init-case", &case.to_string_lossy()]);
    let mut args = vec![
        "scan-folder",
        case.to_str().unwrap(),
        video.parent().unwrap().to_str().unwrap(),
    ];
    if hashed {
        args.push("--hash");
    }
    run_binary(exe, &args);
    case
}

fn pixel(path: &Path) -> Vec<u8> {
    let frame = Command::new(ffmpeg_binary().unwrap())
        .args(["-v", "error", "-i"])
        .arg(path)
        .args([
            "-frames:v",
            "1",
            "-vf",
            "scale=1:1",
            "-pix_fmt",
            "rgb24",
            "-f",
            "rawvideo",
            "-",
        ])
        .output()
        .unwrap();
    assert!(
        frame.status.success() && frame.stdout.len() == 3,
        "{frame:?}"
    );
    frame.stdout
}

#[test]
#[ignore = "requires FRAMETRACE_IT=1 and ffmpeg/ffprobe on PATH"]
fn thumbnail_single_track_controls() {
    if !integration_enabled() {
        return;
    }
    let exe = Path::new(env!("CARGO_BIN_EXE_frametrace"));
    let dir = unique_dir("thumb-input");
    std::fs::create_dir(&dir).unwrap();
    let video = dir.join("clip.mp4");
    for (color, hashed) in [
        ("red", true),
        ("blue", false),
        ("green", true),
        ("white", false),
        ("yellow", true),
    ] {
        make_video(&ffmpeg_binary().unwrap(), &video, color, 1);
        let case = thumbnail_case("thumb-control", &video, hashed);
        let c = case.to_str().unwrap();
        let out = case.join("artifacts/thumbnails/test.jpg");
        run_binary(
            exe,
            &[
                "make-thumbnail",
                c,
                "vid_000001",
                "--time",
                "0.25",
                "--output",
                out.to_str().unwrap(),
            ],
        );
        run_binary(exe, &["make-review", c]);
        let a = pixel(&out);
        let b = pixel(&case.join("review/thumbs/vid_000001.jpg"));
        let input = pixel(&video);
        println!("control {color}: {a:?} {b:?}");
        for frame in [&a, &b] {
            assert!(frame.iter().zip(&input).all(|(x, y)| x.abs_diff(*y) < 8));
        }
        std::fs::remove_dir_all(case).unwrap();
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
#[ignore = "requires FRAMETRACE_IT=1 and ffmpeg/ffprobe on PATH"]
fn thumbnail_replaced_source_preserves_review() {
    if !integration_enabled() {
        return;
    }
    let exe = Path::new(env!("CARGO_BIN_EXE_frametrace"));
    let dir = unique_dir("thumb-switch");
    std::fs::create_dir(&dir).unwrap();
    let video = dir.join("clip.mp4");
    make_video(&ffmpeg_binary().unwrap(), &video, "red", 2);
    let case = thumbnail_case("thumb-case", &video, true);
    let c = case.to_str().unwrap();
    run_binary(exe, &["make-review", c]);
    run_binary(exe, &["make-thumbnail", c, "vid_000001"]);
    let jpg = case.join("review/thumbs/vid_000001.jpg");
    let receipt = jpg.with_extension("jpg.sha256");
    let original = std::fs::read(&jpg).unwrap();
    let stamp = read_file(&receipt);
    let log = case.join("artifacts/thumbnails/thumbnail-log.jsonl");
    let entry: serde_json::Value = serde_json::from_str(&read_file(&log)).unwrap();
    make_video(&ffmpeg_binary().unwrap(), &video, "blue", 2);
    let review = Command::new(exe)
        .args(["make-review", c])
        .isolated()
        .output()
        .unwrap();
    let single = Command::new(exe)
        .args(["make-thumbnail", c, "vid_000001"])
        .isolated()
        .output()
        .unwrap();
    println!(
        "replacement: pixel={:?}, single={}, measured={}",
        pixel(&jpg),
        single.status.success(),
        entry["source_sha256"]
    );
    let selection = case.join("selection.json");
    std::fs::write(
        &selection,
        r#"{"items":[{"selector":"vid_000001","action":"export"}]}"#,
    )
    .unwrap();
    for args in [
        vec!["export-video", c, "vid_000001", "--format", "mp4"],
        vec![
            "export-video",
            c,
            "vid_000001",
            "--format",
            "mp4",
            "--hash-source",
        ],
        vec!["export-batch", c, selection.to_str().unwrap()],
    ] {
        let out = Command::new(exe).args(args).isolated().output().unwrap();
        assert!(!out.status.success(), "{out:?}");
        assert!(
            [&out.stderr, &out.stdout]
                .iter()
                .any(|text| String::from_utf8_lossy(text).contains("SHA-256 mismatch")),
            "{out:?}"
        );
    }
    assert!(
        std::fs::read_dir(case.join("artifacts/clips"))
            .unwrap()
            .next()
            .is_none()
    );
    assert!(review.status.success());
    assert!(String::from_utf8_lossy(&review.stderr).contains("rescan"));
    assert!(!single.status.success() && String::from_utf8_lossy(&single.stderr).contains("rescan"));
    assert!(std::fs::read(&jpg).unwrap() == original);
    assert_eq!(read_file(&receipt), stamp);
    assert!(!read_file(&case.join("review/data-bundle.js")).contains("thumbs/vid_000001.jpg"));
    assert!(entry["source_sha256"].is_string());
    assert_eq!(entry["source_sha256"], entry["source_index_sha256"]);
    assert_eq!(read_file(&log).lines().count(), 1);
    std::fs::remove_dir_all(case).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
#[ignore = "requires FRAMETRACE_IT=1 and ffmpeg/ffprobe on PATH"]
fn thumbnail_tracks_match_export() {
    if !integration_enabled() {
        return;
    }
    let exe = Path::new(env!("CARGO_BIN_EXE_frametrace"));
    let dir = unique_dir("thumb-tracks");
    std::fs::create_dir(&dir).unwrap();
    for (ext, disposition) in [("mkv", "0"), ("mp4", "default")] {
        let video = dir.join(format!("clip.{ext}"));
        assert!(
            Command::new(ffmpeg_binary().unwrap())
                .args([
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "color=red:s=160x120:r=5:d=2",
                    "-f",
                    "lavfi",
                    "-i",
                    "color=blue:s=320x240:r=5:d=2",
                    "-map",
                    "0:v",
                    "-map",
                    "1:v",
                    "-c:v",
                    "libx264",
                    "-disposition:v:0",
                    "0",
                    "-disposition:v:1",
                    disposition
                ])
                .arg(&video)
                .status()
                .unwrap()
                .success()
        );
        let case = thumbnail_case("thumb-tracks-case", &video, true);
        let c = case.to_str().unwrap();
        let photo = case.join("artifacts/thumbnails/photo.jpg");
        let clip = case.join("artifacts/clips/out.mp4");
        let jpg = case.join("review/thumbs/vid_000001.jpg");
        run_binary(
            exe,
            &[
                "make-thumbnail",
                c,
                "vid_000001",
                "--output",
                photo.to_str().unwrap(),
            ],
        );
        run_binary(
            exe,
            &[
                "export-video",
                c,
                "vid_000001",
                "--format",
                "mp4",
                "--output",
                clip.to_str().unwrap(),
            ],
        );
        run_binary(exe, &["make-review", c]);
        let frames = [pixel(&photo), pixel(&jpg), pixel(&clip)];
        println!("{ext} tracks: {frames:?}");
        assert!(frames.iter().all(|p| p[0] > 240 && p[2] < 10));
        // Old automatic selection could choose the larger, second track.
        assert!(
            Command::new(ffmpeg_binary().unwrap())
                .args(["-y", "-v", "error", "-i"])
                .arg(&video)
                .args(["-map", "0:v:1", "-frames:v", "1", "-update", "1"])
                .arg(&jpg)
                .status()
                .unwrap()
                .success()
        );
        let receipt = jpg.with_extension("jpg.sha256");
        std::fs::write(
            &receipt,
            format!(
                "{} {}",
                frametrace::audit::digest_file(&video).unwrap(),
                frametrace::audit::digest_file(&jpg).unwrap()
            ),
        )
        .unwrap();
        run_binary(exe, &["make-review", c]);
        assert!(pixel(&jpg)[0] > 240);
        assert!(read_file(&receipt).contains("0:v:0"));
        std::fs::remove_dir_all(case).unwrap();
        std::fs::remove_file(video).unwrap();
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// An older version did not record which track it had shown, and a scan
/// without ffprobe does not tell how many there are.
#[test]
#[ignore = "requires FRAMETRACE_IT=1 and ffmpeg/ffprobe on PATH"]
fn old_review_picture_of_an_unprobed_source() {
    if !integration_enabled() {
        return;
    }
    let exe = Path::new(env!("CARGO_BIN_EXE_frametrace"));
    let ffmpeg = ffmpeg_binary().unwrap();
    let dir = unique_dir("thumb-unprobed");
    std::fs::create_dir(&dir).unwrap();
    make_video(&ffmpeg, &dir.join("one.mp4"), "blue", 1);
    let two = dir.join("two.mp4");
    let ffmpeg_ok = |args: &[&str], output: &Path| {
        let mut command = Command::new(&ffmpeg);
        command.args(["-y", "-v", "error"]).args(args).arg(output);
        assert!(command.status().unwrap().success());
    };
    ffmpeg_ok(
        &[
            "-f",
            "lavfi",
            "-i",
            "color=red:s=160x120:d=1",
            "-f",
            "lavfi",
            "-i",
            "color=blue:s=320x240:d=1",
            "-map",
            "0:v",
            "-map",
            "1:v",
            "-pix_fmt",
            "yuv420p",
        ],
        &two,
    );
    let case = unique_dir("thumb-unprobed-case");
    let c = case.to_str().unwrap();
    run_binary(exe, &["init-case", c]);
    run_binary(
        exe,
        &[
            "scan-folder",
            c,
            dir.to_str().unwrap(),
            "--hash",
            "--no-ffprobe",
        ],
    );
    run_binary(exe, &["make-review", c]);
    let picture = |id: &str| case.join("review/thumbs").join(format!("{id}.jpg"));
    let (one_jpg, two_jpg) = (picture("vid_000001"), picture("vid_000002"));
    ffmpeg_ok(
        &[
            "-i",
            two.to_str().unwrap(),
            "-map",
            "0:v:1",
            "-frames:v",
            "1",
            "-update",
            "1",
        ],
        &two_jpg,
    );
    for (video, jpg) in [(dir.join("one.mp4"), &one_jpg), (two, &two_jpg)] {
        let digest = |path: &Path| frametrace::audit::digest_file(path).unwrap();
        std::fs::write(
            jpg.with_extension("jpg.sha256"),
            format!("{} {}", digest(&video), digest(jpg)),
        )
        .unwrap();
    }
    let kept = || {
        (
            std::fs::read(&one_jpg).unwrap(),
            read_file(&one_jpg.with_extension("jpg.sha256")),
        )
    };
    let before = kept();
    let review = Command::new(exe)
        .args(["make-review", c])
        .isolated()
        .output()
        .unwrap();
    let out = String::from_utf8_lossy(&review.stdout);
    assert!(out.contains("thumbnails: 1 created, 1 cached"), "{out}");
    assert!(pixel(&two_jpg)[0] > 240, "the first track, as in a clip");
    assert!(kept() == before, "one track: nothing to choose");
    std::fs::remove_dir_all(case).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
#[ignore = "requires FRAMETRACE_IT=1 and ffmpeg/ffprobe on PATH"]
fn thumbnail_time_matches_clip_with_positive_pts() {
    if !integration_enabled() {
        return;
    }
    let exe = Path::new(env!("CARGO_BIN_EXE_frametrace"));
    let dir = unique_dir("thumb-pts");
    std::fs::create_dir(&dir).unwrap();
    let video = dir.join("clip.mp4");
    assert!(
        Command::new(ffmpeg_binary().unwrap())
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=red:s=160x120:r=5:d=2",
                "-f",
                "lavfi",
                "-i",
                "color=blue:s=160x120:r=5:d=2",
                "-filter_complex",
                "[0:v][1:v]concat=n=2:v=1:a=0,setpts=PTS+1/TB",
                "-c:v",
                "libx264",
                "-fps_mode",
                "passthrough"
            ])
            .arg(&video)
            .status()
            .unwrap()
            .success()
    );
    let case = thumbnail_case("thumb-clock", &video, true);
    let c = case.to_str().unwrap();
    let clip = case.join("artifacts/clips/out.mp4");
    run_binary(
        exe,
        &[
            "export-video",
            c,
            "vid_000001",
            "--format",
            "mp4",
            "--start",
            "2",
            "--duration",
            "0.2",
            "--output",
            clip.to_str().unwrap(),
        ],
    );
    let photo = |name: &str, args: &[&str]| {
        let out = case.join("artifacts/thumbnails").join(name);
        let mut cmd = vec![
            "make-thumbnail",
            c,
            "vid_000001",
            "--output",
            out.to_str().unwrap(),
        ];
        cmd.extend_from_slice(args);
        run_binary(exe, &cmd);
        pixel(&out)
    };
    let frame = photo("player.jpg", &["--time", "2"]);
    let first = pixel(&clip);
    println!("positive PTS: JPEG {frame:?} clip {first:?}");
    assert!(first[0] > 240 && frame[0] > 240);
    assert!(photo("relative.jpg", &["--relative-time", "2"])[2] > 240);
    assert!(photo("default.jpg", &[])[0] > 240);
    let log = case.join("artifacts/thumbnails/thumbnail-log.jsonl");
    let selection = case.join("selection.json");
    std::fs::write(&selection, r#"{"items":[{"selector":"vid_000001","kind":"video","action":"thumbnail","time_seconds":2}]}"#).unwrap();
    run_binary(exe, &["export-batch", c, selection.to_str().unwrap()]);
    let rows: Vec<serde_json::Value> = read_file(&log)
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(rows[0]["time_basis"], "playback");
    assert_eq!(rows[0]["requested_seconds"], 2.0);
    assert_eq!(rows[0]["relative_seconds"], 1.0);
    assert_eq!(rows[1]["time_basis"], "relative");
    assert_eq!(rows[3]["time_basis"], "relative");
    assert!(pixel(Path::new(rows[3]["output_path"].as_str().unwrap()))[2] > 240);
    std::fs::remove_dir_all(case).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

fn export_case(name: &str) -> (PathBuf, PathBuf) {
    let case = unique_dir(name);
    run_binary(
        Path::new(env!("CARGO_BIN_EXE_frametrace")),
        &["init-case", &case.to_string_lossy()],
    );
    let source = case.join("source.mp4");
    make_video(
        &ffmpeg_binary().expect("ffmpeg on PATH"),
        &source,
        "blue",
        1,
    );
    (case, source)
}

#[test]
#[ignore = "requires FRAMETRACE_IT=1 and ffmpeg/ffprobe on PATH"]
fn video_id_is_not_shadowed_by_a_local_file_during_validation_or_batch_export() {
    if !integration_enabled() {
        return;
    }
    let exe = Path::new(env!("CARGO_BIN_EXE_frametrace"));
    let dir = unique_dir("id-shadow");
    let input = dir.join("input");
    std::fs::create_dir_all(&input).unwrap();
    let video = input.join("record.mp4");
    let ffmpeg = ffmpeg_binary().unwrap();
    make_video(&ffmpeg, &video, "red", 2);
    let case = thumbnail_case("id-shadow-case", &video, true);
    let id = "vid_000001";
    let other = dir.join("other.mp4");
    make_video(&ffmpeg, &other, "blue", 1);
    std::fs::rename(other, dir.join(id)).unwrap();
    let run = |command: &str, selector: &str| {
        Command::new(exe)
            .current_dir(&dir)
            .arg(command)
            .arg(&case)
            .arg(selector)
            .isolated()
            .output()
            .unwrap()
    };
    for selector in [id, "./vid_000001"] {
        let output = run("validate-artifact", selector);
        assert!(output.status.success(), "{output:?}");
    }
    let log = case.join("evidence/logs/validation-log.jsonl");
    let durations: Vec<_> = read_file(&log)
        .lines()
        .map(|line| {
            serde_json::from_str::<serde_json::Value>(line).unwrap()["duration_seconds"]
                .as_f64()
                .unwrap()
        })
        .collect();
    std::fs::remove_file(video).unwrap();
    std::fs::write(
        dir.join("items.json"),
        r#"{"items":[{"selector":"vid_000001","action":"export"}]}"#,
    )
    .unwrap();
    let validation = run("validate-artifact", id);
    let batch = run("export-batch", "items.json");
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(case).unwrap();
    assert_eq!(
        (
            durations,
            validation.status.success(),
            batch.status.success()
        ),
        (vec![2.0, 1.0], false, false)
    );
}

#[test]
#[ignore = "requires FRAMETRACE_IT=1 and ffmpeg on PATH"]
fn export_batch_proxy_is_reusable_by_record_id() {
    if !integration_enabled() {
        return;
    }
    let (case, source) = export_case("ft_it_batch_proxy");
    let folder = case.join("input");
    std::fs::create_dir(&folder).unwrap();
    std::fs::rename(source, folder.join("clip.mp4")).unwrap();
    let exe = Path::new(env!("CARGO_BIN_EXE_frametrace"));
    let case_path = case.to_string_lossy();
    run_binary(exe, &["scan-folder", &case_path, &folder.to_string_lossy()]);
    let selection = case.join("selection.json");
    std::fs::write(
        &selection,
        r#"{"items":[{"selector":"vid_000001","kind":"video","action":"proxy"}]}"#,
    )
    .unwrap();
    // A failed first attempt must not leave an empty cache hit ahead of
    // the retry. Isolate both the executable's tools folder and PATH.
    let isolated_exe = case.join(exe.file_name().unwrap());
    std::fs::copy(exe, &isolated_exe).unwrap();
    let failed = Command::new(&isolated_exe)
        .arg("export-batch")
        .arg(&case)
        .arg(&selection)
        .isolated()
        .env("PATH", &folder)
        .output()
        .unwrap();
    assert!(!failed.status.success());
    assert!(frametrace::artifacts::find_existing_proxy(&case, "vid_000001").is_none());
    run_binary(
        exe,
        &["export-batch", &case_path, &selection.to_string_lossy()],
    );
    let proxy = frametrace::artifacts::find_existing_proxy(&case, "vid_000001")
        .expect("the proxy created by export-batch must be found without re-encoding");
    assert!(proxy.metadata().unwrap().len() > 0);
    std::fs::remove_dir_all(case).unwrap();
}

#[test]
#[ignore = "requires FRAMETRACE_IT=1 and ffmpeg/ffprobe on PATH"]
fn full_lifecycle_with_real_ffmpeg() {
    if !integration_enabled() {
        eprintln!("FRAMETRACE_IT=1 not set; skipping");
        return;
    }
    let Some(ffmpeg) = ffmpeg_binary() else {
        panic!(
            "FRAMETRACE_IT=1 is set but ffmpeg was not found on PATH (T2: a requested integration run must not pass by skipping)"
        );
    };

    let source_dir = unique_dir("ft_it_src");
    std::fs::create_dir_all(&source_dir).unwrap();
    let case_dir = unique_dir("ft_it_case");
    let exe = env!("CARGO_BIN_EXE_frametrace");
    let exe = Path::new(exe);

    // Fixtures: three healthy clips with dashcam-style names + one truncated.
    make_video(
        &ffmpeg,
        &source_dir.join("FRONT_20260820_060000_F.mp4"),
        "blue",
        2,
    );
    make_video(
        &ffmpeg,
        &source_dir.join("REAR_20260820_060000_R.mp4"),
        "red",
        2,
    );
    make_video(
        &ffmpeg,
        &source_dir.join("EVENT_20260821_120000.mp4"),
        "green",
        3,
    );
    let healthy = std::fs::read(source_dir.join("FRONT_20260820_060000_F.mp4")).unwrap();
    std::fs::write(
        source_dir.join("truncated_20260822_090000.mp4"),
        &healthy[..64],
    )
    .unwrap();

    let case_text = case_dir.to_string_lossy().to_string();
    let source_text = source_dir.to_string_lossy().to_string();
    run_binary(exe, &["init-case", &case_text, "--title", "IT lifecycle"]);
    run_binary(exe, &["scan-folder", &case_text, &source_text, "--hash"]);

    let selection_path = case_dir.join("selection-all.json");
    std::fs::write(
        &selection_path,
        r#"{"schema_version":1,"items":[
            {"selector":"vid_000001","kind":"video","action":"validate"},
            {"selector":"vid_000002","kind":"video","action":"validate"},
            {"selector":"vid_000003","kind":"video","action":"validate"},
            {"selector":"vid_000004","kind":"video","action":"validate"}]}"#,
    )
    .unwrap();
    run_binary(
        exe,
        &[
            "validate-batch",
            &case_text,
            &selection_path.to_string_lossy(),
        ],
    );
    run_binary(exe, &["make-review", &case_text]);
    run_binary(exe, &["make-report", &case_text]);
    run_binary(exe, &["package-case", &case_text]);
    run_binary(
        exe,
        &[
            "verify-audit",
            &case_dir
                .join("artifacts/logs/batch-log.jsonl")
                .to_string_lossy(),
        ],
    );

    // Validation mix: three confirmed clips, one failed truncation.
    let validation_log = read_file(&case_dir.join("evidence/logs/validation-log.jsonl"));
    let confirmed = validation_log
        .matches("ffprobe-video-stream-confirmed")
        .count();
    let failed = validation_log.matches("validation-failed").count();
    assert_eq!(confirmed, 3, "validation log: {validation_log}");
    assert_eq!(failed, 1, "validation log: {validation_log}");

    // Review: externalized thumbnails on disk (healthy clips only) and no
    // inline data URLs in the data bundle.
    let viewer = read_file(&case_dir.join("review/evidence-viewer.html"));
    assert!(viewer.contains("__FRAMETRACE_DATA__"));
    let bundle = read_file(&case_dir.join("review/data-bundle.js"));
    assert!(bundle.contains("thumbs/vid_000001.jpg"));
    assert!(!bundle.contains("data:image/jpeg"));
    let thumbs_dir = case_dir.join("review/thumbs");
    let thumb_count = std::fs::read_dir(&thumbs_dir)
        .unwrap()
        .filter(|entry| {
            entry
                .as_ref()
                .unwrap()
                .path()
                .extension()
                .map(|ext| ext == "jpg")
                .unwrap_or(false)
        })
        .count();
    assert_eq!(thumb_count, 3, "expected three thumbnails");

    // Report: technique + chain sections rendered with the case contents.
    let report = read_file(&case_dir.join("reports/case-report.html"));
    assert!(report.contains("발견 및 분석 기법"));
    assert!(report.contains("처리 체인"));
    assert!(report.contains("vid_000001"));
    assert!(report.contains("scan-folder (스캔·색인)"));

    // Package: checksummed manifest present.
    let reports = std::fs::read_dir(case_dir.join("reports")).unwrap();
    let package = reports
        .flatten()
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().starts_with("package_"))
                .unwrap_or(false)
        })
        .expect("package directory");
    assert!(package.join("package-manifest.json").exists());

    let _ = std::fs::remove_dir_all(&source_dir);
    let _ = std::fs::remove_dir_all(&case_dir);
}

/// Builds a synthetic DAV container matching FFmpeg `dhav.c` around a real
/// H.264 elementary stream produced by ffmpeg.
fn build_dav_fixture(h264: &[u8]) -> Vec<u8> {
    let header_len = 24u32;
    let frame_length = header_len + h264.len() as u32 + 8;
    let mut bytes = Vec::with_capacity(frame_length as usize);
    bytes.extend_from_slice(b"DHAV");
    bytes.push(0xFD); // video I-frame
    bytes.push(0); // subtype
    bytes.push(1); // channel
    bytes.push(0); // frame_subnumber
    bytes.extend_from_slice(&1u32.to_le_bytes()); // frame_number
    bytes.extend_from_slice(&frame_length.to_le_bytes());
    bytes.extend_from_slice(&0u32.to_le_bytes()); // date
    bytes.extend_from_slice(&0u16.to_le_bytes()); // timestamp
    bytes.push(0); // ext_length
    bytes.push(0); // checksum
    // Minimal video ext so FFmpeg can pick codec/size (type 0x81 + 0x80).
    // Keep ext_length=0 for the FrameTrace walker path; FFmpeg still demuxes
    // Annex-B payloads when native demux succeeds on this skeleton.
    bytes.extend_from_slice(h264);
    bytes.extend_from_slice(b"dhav");
    bytes.extend_from_slice(&frame_length.to_le_bytes());
    bytes
}

#[test]
#[ignore = "requires FRAMETRACE_IT=1 and ffmpeg/ffprobe on PATH"]
fn dav_export_remuxes_real_h264_and_validates() {
    if !integration_enabled() {
        eprintln!("FRAMETRACE_IT=1 not set; skipping");
        return;
    }
    let Some(ffmpeg) = ffmpeg_binary() else {
        panic!(
            "FRAMETRACE_IT=1 is set but ffmpeg was not found on PATH (T2: a requested integration run must not pass by skipping)"
        );
    };
    let work = unique_dir("ft_it_dav");
    std::fs::create_dir_all(&work).unwrap();
    let case_dir = work.join("case");
    let exe = Path::new(env!("CARGO_BIN_EXE_frametrace"));

    // 1. Real Annex-B H.264 elementary stream from ffmpeg.
    let es = work.join("raw.h264");
    let output = Command::new(&ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=s=320x240:r=12:d=2",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-f",
            "h264",
        ])
        .arg(&es)
        .output()
        .expect("run ffmpeg");
    assert!(output.status.success(), "ffmpeg es failed");

    // 2. Wrap it into a DAV container and run the real export-dav command.
    let dav_path = work.join("camera_20260830_120000.dav");
    std::fs::write(&dav_path, build_dav_fixture(&std::fs::read(&es).unwrap())).unwrap();
    let case_text = case_dir.to_string_lossy().to_string();
    run_binary(exe, &["init-case", &case_text, "--title", "IT dav"]);
    run_binary(
        exe,
        &[
            "export-dav",
            &case_text,
            &dav_path.to_string_lossy(),
            "--timeout",
            "60",
        ],
    );

    // 3. The remuxed MP4 is registered in the export log and passes ffprobe.
    let export_log = read_file(&case_dir.join("artifacts/clips/export-log.jsonl"));
    assert!(export_log.contains("export-dav"), "{export_log}");
    let mp4 = case_dir.join("artifacts/clips/camera_20260830_120000.mp4");
    assert!(mp4.exists(), "remuxed mp4 missing");
    run_binary(
        exe,
        &["validate-artifact", &case_text, &mp4.to_string_lossy()],
    );
    let validation_log = read_file(&case_dir.join("evidence/logs/validation-log.jsonl"));
    assert!(
        validation_log.contains("ffprobe-video-stream-confirmed"),
        "{validation_log}"
    );

    let _ = std::fs::remove_dir_all(&work);
}

#[test]
#[ignore = "requires FRAMETRACE_IT=1 and ffmpeg/ffprobe on PATH"]
fn hik_export_strips_imkh_and_validates() {
    if !integration_enabled() {
        eprintln!("FRAMETRACE_IT=1 not set; skipping");
        return;
    }
    let Some(ffmpeg) = ffmpeg_binary() else {
        panic!(
            "FRAMETRACE_IT=1 is set but ffmpeg was not found on PATH (T2: a requested integration run must not pass by skipping)"
        );
    };
    let work = unique_dir("ft_it_hik");
    std::fs::create_dir_all(&work).unwrap();
    let case_dir = work.join("case");
    let exe = Path::new(env!("CARGO_BIN_EXE_frametrace"));

    // MPEG program stream payload that FFmpeg can remux after the IMKH header.
    let mpg = work.join("raw.mpg");
    let output = Command::new(&ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=s=160x90:r=5:d=1",
            "-c:v",
            "mpeg2video",
            "-f",
            "mpeg",
        ])
        .arg(&mpg)
        .output()
        .expect("run ffmpeg mpeg");
    assert!(output.status.success(), "ffmpeg mpeg failed");

    let mut imkh = vec![0u8; 40];
    imkh[0..4].copy_from_slice(b"IMKH");
    imkh.extend_from_slice(&std::fs::read(&mpg).unwrap());
    let hik_path = work.join("nvr_export_cam01.mpg");
    std::fs::write(&hik_path, &imkh).unwrap();

    let case_text = case_dir.to_string_lossy().to_string();
    run_binary(exe, &["init-case", &case_text, "--title", "IT hik"]);
    run_binary(
        exe,
        &[
            "export-hik",
            &case_text,
            &hik_path.to_string_lossy(),
            "--timeout",
            "60",
        ],
    );
    let export_log = read_file(&case_dir.join("artifacts/clips/export-log.jsonl"));
    assert!(export_log.contains("export-hik"), "{export_log}");
    let mp4 = case_dir.join("artifacts/clips/nvr_export_cam01.mp4");
    assert!(mp4.exists(), "remuxed mp4 missing");
    run_binary(
        exe,
        &["validate-artifact", &case_text, &mp4.to_string_lossy()],
    );
    let validation_log = read_file(&case_dir.join("evidence/logs/validation-log.jsonl"));
    assert!(
        validation_log.contains("ffprobe-video-stream-confirmed"),
        "{validation_log}"
    );

    let _ = std::fs::remove_dir_all(&work);
}

fn ewf_tool(name: &str) -> Option<PathBuf> {
    find_tool(name)
}

/// Real libewf round trip: acquire a raw image to E01 with ewfacquire, then
/// run the real import-e01 (ewfverify -> ewfexport -> raw -> SHA-256 chain).
/// With FRAMETRACE_IT=1 it FAILS when the tools are missing (it only skips when
/// FRAMETRACE_IT is unset); exclude it explicitly with `--skip e01_import` on
/// machines without libewf.
#[test]
#[ignore = "requires FRAMETRACE_IT=1 and libewf (ewfacquire/ewfinfo/ewfverify/ewfexport) on PATH"]
fn e01_import_roundtrip_with_real_libewf() {
    if !integration_enabled() {
        eprintln!("FRAMETRACE_IT=1 not set; skipping");
        return;
    }
    let (Some(ewfacquire), Some(_ewfinfo), Some(_ewfverify), Some(_ewfexport)) = (
        ewf_tool("ewfacquire"),
        ewf_tool("ewfinfo"),
        ewf_tool("ewfverify"),
        ewf_tool("ewfexport"),
    ) else {
        panic!(
            "FRAMETRACE_IT=1 is set but libewf tools (ewfacquire/ewfinfo/ewfverify/ewfexport) were not found on PATH (T2: a requested integration run must not pass by skipping)"
        );
    };

    let work = unique_dir("ft_it_e01");
    std::fs::create_dir_all(&work).unwrap();
    let case_dir = work.join("case");
    let exe = Path::new(env!("CARGO_BIN_EXE_frametrace"));

    // Raw "image" whose payload embeds a known marker; content does not need
    // a filesystem for the import path under test.
    let raw = work.join("source.raw");
    let mut payload = vec![0u8; 512 * 1024];
    payload[0..4].copy_from_slice(b"FTST");
    std::fs::write(&raw, &payload).unwrap();

    let e01 = work.join("acquired.E01");
    let acquire = Command::new(&ewfacquire)
        .args([
            "-u",
            "-C",
            "FT-CASE",
            "-D",
            "integration test image",
            "-e",
            "EV-1",
            "-E",
            "examiner",
            "-m",
            "fixed",
            "-S",
            "8MiB",
            "-t",
        ])
        .arg(e01.with_extension(""))
        .arg(&raw)
        .output()
        .expect("run ewfacquire");
    assert!(
        acquire.status.success(),
        "ewfacquire failed: {}",
        String::from_utf8_lossy(&acquire.stderr)
    );
    let e01_file = std::fs::read_dir(&work)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().map(|ext| ext == "E01").unwrap_or(false))
        .expect("ewfacquire produced no E01");

    let case_text = case_dir.to_string_lossy().to_string();
    run_binary(exe, &["init-case", &case_text, "--title", "IT e01"]);
    run_binary(
        exe,
        &[
            "import-e01",
            &case_text,
            &e01_file.to_string_lossy(),
            "--hash-e01",
        ],
    );

    // Import artifacts: verified E01 log, exported raw, matching hashes.
    let tsk_audit = read_file(&case_dir.join("evidence/logs/e01-audit.jsonl"));
    assert!(tsk_audit.contains("import-e01"), "{tsk_audit}");
    assert!(tsk_audit.contains("\"verified\":true"), "{tsk_audit}");
    let images = case_dir.join("evidence/images");
    let raw_out = std::fs::read_dir(&images)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().map(|ext| ext == "raw").unwrap_or(false))
        .expect("no exported raw image");
    let imported = std::fs::read(&raw_out).unwrap();
    assert_eq!(&imported[0..4], b"FTST", "exported raw payload mismatch");
    assert_eq!(imported.len(), payload.len());

    let _ = std::fs::remove_dir_all(&work);
}
