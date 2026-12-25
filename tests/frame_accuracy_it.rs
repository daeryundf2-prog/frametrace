//! Frame-exactness checks against synthetic footage: which frames a derived
//! file holds, compared by decoded-picture hash with the source.
//!
//! ```text
//! FRAMETRACE_IT=1 cargo test --test frame_accuracy_it -- --ignored
//! ```

mod common;
use common::IsolatedCommand;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Case {
    root: PathBuf,
    dir: PathBuf,
}

impl Case {
    fn new(name: &str) -> Self {
        assert_eq!(
            std::env::var("FRAMETRACE_IT").as_deref(),
            Ok("1"),
            "set FRAMETRACE_IT=1 (needs ffmpeg/ffprobe on PATH)"
        );
        let root = std::env::temp_dir().join(format!("ft_frames_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let dir = root.join("case");
        let case = Self { root, dir };
        let out = case.run(&["init-case"], &["--title", "frames"]);
        assert!(out.status.success(), "{out:?}");
        case
    }

    /// `frametrace <command> <case dir> <args>`.
    fn run(&self, command: &[&str], args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_frametrace"))
            .args(command)
            .arg(&self.dir)
            .args(args)
            .isolated()
            .output()
            .unwrap()
    }

    /// 29.97 fps footage whose every frame differs, encoded with `codec`.
    fn footage(&self, name: &str, codec: &[&str]) -> PathBuf {
        let path = self.root.join(name);
        let status = Command::new("ffmpeg")
            .args(["-y", "-v", "error", "-f", "lavfi", "-i"])
            .arg("testsrc2=s=320x240:r=30000/1001:d=3")
            .args(codec)
            .args(["-pix_fmt", "yuv420p"])
            .arg(&path)
            .status()
            .unwrap();
        assert!(status.success());
        path
    }
}

impl Drop for Case {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// The decoded pictures of `video` in display order.
fn pictures(video: &Path) -> Vec<String> {
    let out = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(video)
        .args(["-map", "0:v:0", "-f", "framemd5", "-"])
        .output()
        .unwrap();
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .filter(|line| !line.starts_with('#'))
        .map(|line| line.rsplit(',').next().unwrap().trim().to_string())
        .collect()
}

fn files_under(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
        .unwrap_or_default()
}

/// A rebuilt H.264/H.265 stream has no time table: footage with B-frames
/// used to lose its first pictures and come out short.
#[test]
#[ignore = "requires FRAMETRACE_IT=1 and ffmpeg/ffprobe on PATH"]
fn repaired_b_frame_video_keeps_every_picture_in_order() {
    let case = Case::new("repair");
    for (name, codec) in [
        ("avc.mp4", ["-c:v", "libx264", "-bf", "3"]),
        (
            "hevc.mp4",
            ["-c:v", "libx265", "-x265-params", "log-level=none"],
        ),
        ("no_b.mp4", ["-c:v", "libx264", "-bf", "0"]),
    ] {
        let source = case.footage(name, &codec);
        let expected = pictures(&source);
        assert_eq!(expected.len(), 90);
        let out = case.run(&["repair-video"], &[source.to_str().unwrap()]);
        assert!(out.status.success(), "{out:?}");
        let stem = name.strip_suffix(".mp4").unwrap();
        let repaired = case
            .dir
            .join("artifacts/Recovery/Repaired")
            .join(format!("{stem}_repaired.mp4"));
        assert!(
            pictures(&repaired) == expected,
            "{name}: {} of 90 pictures, or out of order",
            pictures(&repaired).len()
        );
    }
}

/// The viewer hands IN over in whole milliseconds: frame 2 of 29.97 fps
/// footage (0.066733 s) arrives as 0.067 and must still be the first frame.
#[test]
#[ignore = "requires FRAMETRACE_IT=1 and ffmpeg/ffprobe on PATH"]
fn clip_starts_on_the_marked_frame_despite_millisecond_rounding() {
    let case = Case::new("clip_in");
    let source = case.footage("a.mp4", &["-c:v", "libx264"]);
    let output = case.dir.join("artifacts/clips/clip.mp4");
    let out = case.run(
        &["export-video"],
        &[
            source.to_str().unwrap(),
            "--format",
            "mp4",
            "--start",
            "0.067",
            "--duration",
            "0.334",
            "--output",
            output.to_str().unwrap(),
        ],
    );
    assert!(out.status.success(), "{out:?}");
    // Frames 2 (0.0667) to 12 (0.4004) lie in the range.
    assert_eq!(pictures(&output).len(), 11);
}

/// A range past the end used to publish and log a clip without any frame.
#[test]
#[ignore = "requires FRAMETRACE_IT=1 and ffmpeg/ffprobe on PATH"]
fn a_range_past_the_end_is_refused_not_delivered_empty() {
    let case = Case::new("clip_eof");
    let source = case.footage("a.mp4", &["-c:v", "libx264"]);
    for format in ["mp4", "avi"] {
        let out = case.run(
            &["export-video"],
            &[
                source.to_str().unwrap(),
                "--start",
                "10",
                "--duration",
                "2",
                "--format",
                format,
            ],
        );
        assert!(!out.status.success(), "{format}: {out:?}");
    }
    assert_eq!(files_under(&case.dir.join("artifacts/clips")).len(), 0);
}

/// A case folder handed over with `artifacts/clips` (…) linked elsewhere
/// must not make a default-named output land outside the case.
#[cfg(unix)]
#[test]
#[ignore = "requires FRAMETRACE_IT=1 and ffmpeg/ffprobe on PATH"]
fn default_outputs_never_follow_a_link_out_of_the_case() {
    let case = Case::new("links");
    let source = case.footage("a.mp4", &["-c:v", "libx264"]);
    let source = source.to_str().unwrap();
    for (command, folder, extra) in [
        ("export-video", "artifacts/clips", &["--format", "mp4"][..]),
        ("make-proxy", "artifacts/proxies", &[]),
        ("make-thumbnail", "artifacts/thumbnails", &[]),
        ("extract-telemetry", "artifacts/telemetry", &[]),
        ("repair-video", "artifacts/Recovery", &[]),
        ("validate-artifact", "evidence/logs", &[]),
    ] {
        let outside = case.root.join(format!("outside-{command}"));
        std::fs::create_dir(&outside).unwrap();
        let inside = case.dir.join(folder);
        let _ = std::fs::remove_dir_all(&inside);
        std::os::unix::fs::symlink(&outside, &inside).unwrap();
        let out = case.run(&[command], &[&[source], extra].concat());
        assert_eq!(files_under(&outside), Vec::<PathBuf>::new(), "{command}");
        assert!(!out.status.success(), "{command}: {out:?}");
        std::fs::remove_file(&inside).unwrap();
        std::fs::create_dir(&inside).unwrap();
    }
}

/// The DAV fallback: a stream without times, with B-frames, at 15 fps.
#[test]
#[ignore = "requires FRAMETRACE_IT=1 and ffmpeg/ffprobe on PATH"]
fn elementary_stream_remux_keeps_pictures_and_speed() {
    let case = Case::new("es");
    let source = case.footage("a.h264", &["-c:v", "libx264", "-bf", "3"]);
    let reference = case.footage("a.mp4", &["-c:v", "libx264", "-bf", "3"]);
    let output = case.root.join("out.mp4");
    frametrace::dav::remux_es_to_mp4(&source, &output, 15.0, Some(60)).unwrap();
    assert!(pictures(&output) == pictures(&reference));
    let probe = frametrace::ffprobe::probe(&output);
    assert_eq!(probe.fps, Some(15.0));
    assert!((probe.duration_seconds.unwrap() - 6.0).abs() < 0.01);
}

/// A cut-off file still announces its full length: the clip of a range it
/// no longer holds is delivered, but its log and output say what is missing.
#[test]
#[ignore = "requires FRAMETRACE_IT=1 and ffmpeg/ffprobe on PATH"]
fn a_clip_shorter_than_its_range_says_so() {
    let case = Case::new("clip_cut");
    let whole = case.footage("a.mp4", &["-c:v", "libx264", "-movflags", "+faststart"]);
    let cut = case.root.join("cut.mp4");
    let bytes = std::fs::read(&whole).unwrap();
    std::fs::write(&cut, &bytes[..bytes.len() / 2]).unwrap();
    for (source, short) in [(&whole, false), (&cut, true)] {
        let out = case.run(
            &["export-video"],
            &[
                source.to_str().unwrap(),
                "--format",
                "mp4",
                "--start",
                "0",
                "--duration",
                "3",
            ],
        );
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).contains("warning: "),
            short,
            "{out:?}"
        );
        let log =
            std::fs::read_to_string(case.dir.join("artifacts/clips/export-log.jsonl")).unwrap();
        let entry: serde_json::Value = serde_json::from_str(log.lines().last().unwrap()).unwrap();
        assert_eq!(entry["missing_seconds"].is_number(), short, "{entry}");
    }
}
