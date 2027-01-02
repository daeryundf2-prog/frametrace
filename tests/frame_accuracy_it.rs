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
        .args(["-map", "0:v:0", "-fps_mode", "passthrough"])
        .args(["-f", "framemd5", "-"])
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

#[test]
#[ignore = "requires FRAMETRACE_IT=1 and ffmpeg/ffprobe on PATH"]
fn repair_preserves_an_existing_candidate_with_the_same_stem() {
    let case = Case::new("repair_candidate");
    let source = case.footage("sample.mp4", &["-c:v", "libx264", "-threads", "2"]);
    let dir = case.dir.join("artifacts/Recovery/Repaired");
    std::fs::create_dir_all(&dir).unwrap();
    let prior = dir.join("sample_repaired.best.part");
    std::fs::write(&prior, b"previous candidate").unwrap();
    let out = case.run(&["repair-video"], &[source.to_str().unwrap()]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(std::fs::read(prior).unwrap(), b"previous candidate");
    assert_eq!(
        pictures(&dir.join("sample_repaired.mp4")),
        pictures(&source)
    );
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

/// The SPS of an Annex-B NAL unit with its VUI `bitstream_restriction`
/// taken out, as encoders that do not state their reorder depth write it.
fn without_reorder_depth(sps: &[u8]) -> Vec<u8> {
    let mut raw: Vec<u8> = Vec::new();
    for &byte in sps {
        if !(byte == 3 && raw.ends_with(&[0, 0])) {
            raw.push(byte);
        }
    }
    let bits: Vec<bool> = raw
        .iter()
        .flat_map(|byte| (0..8).rev().map(move |bit| byte >> bit & 1 == 1))
        .collect();
    let stop = bits.iter().rposition(|bit| *bit).unwrap();
    // x264: flag 1, vectors-over-boundaries 1, two zero ue(v), then the two
    // vector lengths, reorder depth and buffer size, ending at the stop bit.
    let ends_at_stop = |start: usize| {
        let mut at = start + 4;
        for _ in 0..4 {
            let zeros = bits[at..stop].iter().take_while(|bit| !**bit).count();
            at += 2 * zeros + 1;
            if at > stop {
                return false;
            }
        }
        at == stop && bits[start..start + 4].iter().all(|bit| *bit)
    };
    let flag = (0..stop - 8).rev().find(|at| ends_at_stop(*at)).unwrap();
    let mut kept = bits[..flag].to_vec();
    kept.extend([false, true]);
    kept.resize(kept.len().next_multiple_of(8), false);
    let mut out: Vec<u8> = Vec::new();
    for byte in kept.chunks(8) {
        let byte = byte.iter().fold(0, |acc, bit| acc << 1 | u8::from(*bit));
        if byte <= 3 && out.ends_with(&[0, 0]) {
            out.push(3);
        }
        out.push(byte);
    }
    out
}

/// Review P1-1: VideoToolbox and others leave the reorder depth out of the
/// SPS; ffprobe then guesses "no reordering" from times in decoding order.
#[test]
#[ignore = "requires FRAMETRACE_IT=1 and ffmpeg/ffprobe on PATH"]
fn unstated_reorder_depth_still_keeps_the_picture_order() {
    let case = Case::new("es_depth");
    let stream = case.footage("a.h264", &["-c:v", "libx264", "-bf", "3"]);
    let reference = case.footage("a.mp4", &["-c:v", "libx264", "-bf", "3"]);
    let bytes = std::fs::read(&stream).unwrap();
    let mut starts: Vec<usize> = (0..bytes.len() - 3)
        .filter(|at| bytes[*at..].starts_with(&[0, 0, 1]))
        .map(|at| at + 3)
        .collect();
    starts.push(bytes.len() + 3);
    let mut edited = Vec::new();
    for pair in starts.windows(2) {
        let nal = &bytes[pair[0]..pair[1] - 3];
        edited.extend_from_slice(&[0, 0, 0, 1]);
        if nal[0] & 31 == 7 {
            let end = nal.iter().rposition(|byte| *byte != 0).unwrap() + 1;
            edited.extend(without_reorder_depth(&nal[..end]));
        } else {
            edited.extend_from_slice(nal);
        }
    }
    let stream = case.root.join("no_depth.h264");
    std::fs::write(&stream, edited).unwrap();
    let output = case.root.join("out.mp4");
    frametrace::dav::remux_es_to_mp4(&stream, &output, 30000.0 / 1001.0, Some(60)).unwrap();
    let (got, want) = (pictures(&output), pictures(&reference));
    assert!(got == want, "{} of {} pictures", got.len(), want.len());
}

impl Case {
    /// ffmpeg with `args`, writing `name`.
    fn make(&self, name: &str, args: &[&str]) -> PathBuf {
        let path = self.root.join(name);
        let status = Command::new("ffmpeg")
            .args(["-y", "-v", "error"])
            .args(args)
            .arg(&path)
            .status()
            .unwrap();
        assert!(status.success());
        path
    }

    /// Exports `[start, start + duration)`; the output path, stdout and the
    /// export-log entry.
    fn clip(
        &self,
        source: &Path,
        name: &str,
        range: [&str; 2],
        extra: &[&str],
    ) -> (PathBuf, String, serde_json::Value) {
        let output = self.dir.join("artifacts/clips").join(name);
        let args = [
            &[
                source.to_str().unwrap(),
                "--format",
                "mp4",
                "--start",
                range[0],
                "--duration",
                range[1],
                "--output",
                output.to_str().unwrap(),
            ],
            extra,
        ]
        .concat();
        let out = self.run(&["export-video"], &args);
        assert!(out.status.success(), "{out:?}");
        let log =
            std::fs::read_to_string(self.dir.join("artifacts/clips/export-log.jsonl")).unwrap();
        let entry = serde_json::from_str(log.lines().last().unwrap()).unwrap();
        (output, String::from_utf8(out.stdout).unwrap(), entry)
    }
}

/// Review P2-3: a picture that stands for seconds is not missing footage;
/// footage that ends while the sound goes on is.
#[test]
#[ignore = "requires FRAMETRACE_IT=1 and ffmpeg/ffprobe on PATH"]
fn only_absent_footage_is_called_missing() {
    let case = Case::new("clip_gap");
    // Pictures at 0, 0.1 … 1.0, then 3, 5 and 7 s.
    let sparse = case.make(
        "sparse.mp4",
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=160x120:r=10:d=8",
            "-vf",
            "select='lte(n,10)+eq(n,30)+eq(n,50)+eq(n,70)'",
            "-fps_mode",
            "vfr",
            "-c:v",
            "libx264",
        ],
    );
    let (_, said, entry) = case.clip(&sparse, "sparse.mp4", ["0.4", "6.4"], &[]);
    assert!(!said.contains("warning: "), "{said}");
    assert!(entry["missing_seconds"].is_null(), "{entry}");

    let sound_only_end = case.make(
        "short_video.mp4",
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=160x120:r=10:d=2",
            "-f",
            "lavfi",
            "-i",
            "sine=d=6",
            "-c:v",
            "libx264",
            "-c:a",
            "aac",
        ],
    );
    let (_, said, entry) = case.clip(&sound_only_end, "short.mp4", ["0", "6"], &[]);
    assert!(said.contains("warning: "), "{said}");
    let missing = entry["missing_seconds"].as_f64().unwrap();
    assert!((missing - 4.0).abs() < 0.2, "{entry}");
}

/// A file whose first picture is at 5 s: the player shows 5 s there, so a
/// range marked in the player must cut the same pictures. The review proxy
/// of such a file begins at 0.
#[test]
#[ignore = "requires FRAMETRACE_IT=1 and ffmpeg/ffprobe on PATH"]
fn a_range_follows_the_players_clock() {
    let case = Case::new("clip_clock");
    let input = [
        "-f",
        "lavfi",
        "-i",
        "testsrc2=s=160x120:r=25:d=6",
        "-c:v",
        "libx264",
        "-g",
        "25",
    ];
    let plain = case.make("plain.mp4", &input);
    let late = case.make(
        "late.mp4",
        &[&input[..], &["-output_ts_offset", "5"]].concat(),
    );
    let fragments = [
        "-output_ts_offset",
        "5",
        "-movflags",
        "+frag_keyframe+empty_moov+delay_moov+frag_discont",
    ];
    let fragmented = case.make("fragments.mp4", &[&input[..], &fragments].concat());
    let (want, _, _) = case.clip(&plain, "want.mp4", ["2", "1"], &[]);
    let want = pictures(&want);
    assert_eq!(want.len(), 25);
    for (source, name) in [(&late, "late.mp4"), (&fragmented, "fragments.mp4")] {
        let (got, _, entry) = case.clip(source, name, ["7", "1"], &[]);
        assert!(pictures(&got) == want, "{name}: {entry}");
        assert_eq!(entry["source_start_seconds"], 5.0, "{entry}");
    }
    let (got, _, _) = case.clip(&late, "proxy.mp4", ["2", "1"], &["--from-proxy"]);
    assert!(pictures(&got) == want);
}

/// `%` is a counter in ffmpeg's image names: the picture went elsewhere.
#[test]
#[ignore = "requires FRAMETRACE_IT=1 and ffmpeg/ffprobe on PATH"]
fn a_thumbnail_keeps_the_name_it_was_given() {
    let case = Case::new("thumb_name");
    let source = case.footage("a.mp4", &["-c:v", "libx264"]);
    let output = case.dir.join("artifacts/thumbnails/50%d '확인'.jpg");
    let out = case.run(
        &["make-thumbnail"],
        &[
            source.to_str().unwrap(),
            "--output",
            output.to_str().unwrap(),
        ],
    );
    assert!(out.status.success(), "{out:?}");
    assert!(output.is_file());
}

/// Review P2-5: folders that are only read may live elsewhere.
#[cfg(unix)]
#[test]
#[ignore = "requires FRAMETRACE_IT=1 and ffmpeg/ffprobe on PATH"]
fn linked_folders_that_are_only_read_do_not_block_the_case() {
    let case = Case::new("read_links");
    let outside = case.root.join("originals");
    std::fs::create_dir(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, case.dir.join("evidence/originals")).unwrap();
    std::os::unix::fs::symlink(&outside, case.dir.join("photos")).unwrap();
    let out = case.run(&["inspect"], &[]);
    assert!(out.status.success(), "{out:?}");
}

/// Review 2 P3: a range beginning before the footage comes out shorter;
/// it used to do so without a word.
#[test]
#[ignore = "requires FRAMETRACE_IT=1 and ffmpeg/ffprobe on PATH"]
fn a_range_beginning_before_the_footage_says_so() {
    let case = Case::new("clip_front");
    let late = case.make(
        "late.mp4",
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=160x120:r=25:d=6",
            "-c:v",
            "libx264",
            "-output_ts_offset",
            "5",
        ],
    );
    let (clip, said, entry) = case.clip(&late, "front.mp4", ["4", "3"], &[]);
    assert_eq!(pictures(&clip).len(), 50);
    assert!(said.contains("warning: "), "{said}");
    assert_eq!(entry["missing_at_start_seconds"], 1.0, "{entry}");
    let (_, said, entry) = case.clip(&late, "inside.mp4", ["6", "1"], &[]);
    assert!(!said.contains("warning: "), "{said}");
    assert!(entry["missing_at_start_seconds"].is_null(), "{entry}");
}

/// Review 2 P2-3: whether a range was marked on the original or on its
/// review proxy stays with it in the case.
#[test]
#[ignore = "requires FRAMETRACE_IT=1 and ffmpeg/ffprobe on PATH"]
fn a_range_keeps_its_clock_in_the_case() {
    let case = Case::new("range_clock");
    let marks = case.root.join("marks.json");
    let entry = |id: &str, range: &str| {
        format!(r#"{{"id":"{id}","status":"important","marked_unix":7,"range":{range}}}"#)
    };
    let body = [
        entry("vid_000001", r#"{"in":1.5,"out":2.5,"clock":"proxy"}"#),
        entry("vid_000002", r#"{"in":1.5,"out":2.5,"clock":"source"}"#),
        entry("vid_000003", r#"{"in":1.5,"out":2.5}"#),
    ]
    .join(",");
    std::fs::write(
        &marks,
        format!(r#"{{"schema_version":1,"marks":[{body}]}}"#),
    )
    .unwrap();
    let out = case.run(&["import-marks"], &[marks.to_str().unwrap()]);
    assert!(out.status.success(), "{out:?}");
    let exported = case.dir.join("exported.json");
    let out = case.run(&["export-marks"], &["--output", exported.to_str().unwrap()]);
    assert!(out.status.success(), "{out:?}");
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&exported).unwrap()).unwrap();
    let ranges: Vec<_> = json["marks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|mark| mark["range"].clone())
        .collect();
    assert_eq!(
        ranges,
        [
            serde_json::json!({"in": 1.5, "out": 2.5, "clock": "proxy"}),
            serde_json::json!({"in": 1.5, "out": 2.5, "clock": "source"}),
            serde_json::json!({"in": 1.5, "out": 2.5}),
        ]
    );
}

/// The time of every picture of `video`, in display order, in seconds.
fn picture_times(video: &Path) -> Vec<f64> {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0"])
        .args(["-show_entries", "frame=pts_time", "-of", "csv=p=0"])
        .arg(video)
        .output()
        .unwrap();
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .filter_map(|line| line.trim_end_matches(',').parse().ok())
        .collect()
}

/// Which picture of `source` each picture of the re-encoded `clip` shows:
/// the nearest one by pixel difference.
fn shown_pictures(source: &Path, clip: &Path) -> Vec<usize> {
    const SIZE: usize = 32 * 24;
    let decode = |video: &Path| -> Vec<u8> {
        let out = Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(video)
            .args(["-map", "0:v:0", "-fps_mode", "passthrough"])
            .args([
                "-vf",
                "scale=32:24:flags=area,format=gray",
                "-f",
                "rawvideo",
                "-",
            ])
            .output()
            .unwrap();
        out.stdout
    };
    let (source, clip) = (decode(source), decode(clip));
    clip.as_chunks::<SIZE>()
        .0
        .iter()
        .map(|picture| {
            let distance = |other: &[u8]| -> u64 {
                picture
                    .iter()
                    .zip(other)
                    .map(|(a, b)| u64::from(a.abs_diff(*b)))
                    .sum()
            };
            source
                .as_chunks::<SIZE>()
                .0
                .iter()
                .enumerate()
                .min_by_key(|(_, other)| distance(&other[..]))
                .unwrap()
                .0
        })
        .collect()
}

impl Case {
    /// Footage whose picture N is shown at `times` (a filter expression in
    /// milliseconds); every picture is unlike the others.
    fn uneven(&self, name: &str, times: &str, more: &[&str]) -> PathBuf {
        let filter = format!("settb=1/1000,setpts='{times}'");
        let mut args = vec![
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=160x120:r=30:d=4",
            "-vf",
            &filter,
            "-fps_mode",
            "passthrough",
            "-enc_time_base",
            "1/1000",
            "-c:v",
            "libx264",
            "-crf",
            "10",
            "-pix_fmt",
            "yuv420p",
        ];
        args.extend(more);
        self.make(name, &args)
    }
}

/// `clip` holds exactly the pictures `expected` of `source`, at their own
/// times (`shift` = the clip's 0 in source time).
fn assert_same_pictures(source: &Path, clip: &Path, expected: Vec<usize>, shift: f64) {
    let shown = shown_pictures(source, clip);
    assert_eq!(shown, expected, "{}", clip.display());
    let (from, to) = (picture_times(source), picture_times(clip));
    assert_eq!(to.len(), expected.len());
    // IN is given in milliseconds and cut half a millisecond early; older
    // ffmpeg versions begin the clip with its first picture instead.
    let begins = to[0] + shift - from[expected[0]];
    assert!(begins.abs() < 0.0011, "begins {begins:+.6} s off");
    for (at, picture) in to.iter().zip(expected) {
        let error = at + shift - from[picture] - begins;
        assert!(
            error.abs() < 0.0002,
            "picture {picture} of {}: {error:+.6} s off",
            clip.display()
        );
    }
}

/// Phone and dashcam footage has uneven intervals. ffmpeg's defaults put it
/// on an even grid: pictures moved, and by version doubled or dropped.
#[test]
#[ignore = "requires FRAMETRACE_IT=1 and ffmpeg/ffprobe on PATH"]
fn uneven_footage_keeps_every_picture_and_its_time() {
    let case = Case::new("vfr");
    for (name, times, more) in [
        // Jitter, B-frames, millisecond times.
        ("jitter.mkv", "N*33+7*mod(N,4)", &[][..]),
        // Pairs 3 ms apart: closer than the average interval.
        ("pairs.mkv", "N*33-30*mod(N,2)", &[]),
        // 10 fps, then 30 fps, then seconds between pictures; 90 kHz.
        (
            "sparse.mp4",
            "if(lt(N,20),N*100,if(lt(N,110),2000+(N-20)*33,5000+(N-110)*900))",
            &["-video_track_timescale", "90000"],
        ),
    ] {
        let source = case.uneven(name, times, more);
        let times = picture_times(&source);
        let count = times.len();
        assert_eq!(count, 120);
        let text = source.to_str().unwrap();

        let whole = case.dir.join(format!("artifacts/clips/{name}.whole.mp4"));
        let out = case.run(
            &["export-video"],
            &[text, "--format", "mp4", "--output", whole.to_str().unwrap()],
        );
        assert!(out.status.success(), "{out:?}");
        assert_same_pictures(&source, &whole, (0..count).collect(), 0.0);

        let proxy = case.dir.join(format!("artifacts/proxies/{name}.proxy.mp4"));
        let out = case.run(
            &["make-proxy"],
            &[text, "--output", proxy.to_str().unwrap()],
        );
        assert!(out.status.success(), "{out:?}");
        assert_same_pictures(&source, &proxy, (0..count).collect(), 0.0);

        // IN on picture 37 of the file and of its proxy, OUT in picture 80.
        let duration = format!("{:.3}", times[80] + 0.001 - times[37]);
        for (start, extra, clip) in [
            (times[37], &[][..], "source"),
            (picture_times(&proxy)[37], &["--from-proxy"], "proxy"),
        ] {
            let start = format!("{start:.3}");
            let (clip, said, entry) = case.clip(
                &source,
                &format!("{name}.{clip}.mp4"),
                [&start, &duration],
                extra,
            );
            let shift = start.parse::<f64>().unwrap() - 0.0005;
            assert_same_pictures(&source, &clip, (37..=80).collect(), shift);
            assert!(!said.contains("warning: "), "{said}");
            assert_eq!(entry["clip_pictures"], 44, "{entry}");
        }
    }
}

/// AVI has one fixed interval: it cannot carry uneven times, and says so.
#[test]
#[ignore = "requires FRAMETRACE_IT=1 and ffmpeg/ffprobe on PATH"]
fn an_avi_that_moves_pictures_says_so() {
    let case = Case::new("vfr_avi");
    let uneven = case.uneven("pairs.mkv", "N*33-30*mod(N,2)", &[]);
    let even = case.footage("even.mp4", &["-c:v", "libx264"]);
    // The MP3 encoder's delay used to move every picture but the first.
    let sound = case.footage(
        "sound.mp4",
        &[
            "-f", "lavfi", "-i", "sine=d=3", "-c:v", "libx264", "-c:a", "aac",
        ],
    );
    for (source, warned) in [(&uneven, true), (&even, false), (&sound, false)] {
        let out = case.run(
            &["export-video"],
            &[source.to_str().unwrap(), "--format", "avi"],
        );
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).contains("warning: "),
            warned,
            "{out:?}"
        );
    }
}

/// Where the file's times begin decides which pictures a range means: when
/// ffprobe cannot tell, the range is refused, not cut as if it were 0.
#[cfg(unix)]
#[test]
#[ignore = "requires FRAMETRACE_IT=1 and ffmpeg/ffprobe on PATH"]
fn a_range_is_refused_when_the_files_clock_is_unknown() {
    use std::os::unix::fs::PermissionsExt;
    let case = Case::new("no_probe");
    let source = case.footage("a.mp4", &["-c:v", "libx264", "-output_ts_offset", "5"]);
    let bin = case.root.join("bin");
    std::fs::create_dir(&bin).unwrap();
    let broken = bin.join("ffprobe");
    std::fs::write(&broken, "#!/bin/sh\nexit 1\n").unwrap();
    std::fs::set_permissions(&broken, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let export = |range: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_frametrace"))
            .arg("export-video")
            .arg(&case.dir)
            .args([source.to_str().unwrap(), "--format", "mp4"])
            .args(range)
            .isolated()
            .env("PATH", &path)
            .output()
            .unwrap()
    };
    let out = export(&["--start", "1", "--duration", "1"]);
    assert!(!out.status.success(), "{out:?}");
    assert_eq!(files_under(&case.dir.join("artifacts/clips")).len(), 0);
    // The whole file needs no clock; what is unknown is not logged as 0.
    let out = export(&[]);
    assert!(out.status.success(), "{out:?}");
    let log = std::fs::read_to_string(case.dir.join("artifacts/clips/export-log.jsonl")).unwrap();
    let entry: serde_json::Value = serde_json::from_str(log.lines().last().unwrap()).unwrap();
    for unknown in [
        "source_start_seconds",
        "source_pictures",
        "clip_pictures",
        "max_picture_time_error_seconds",
    ] {
        assert!(entry[unknown].is_null(), "{unknown}: {entry}");
    }
}

/// Exports six pictures from the middle of picture `first - 1` on, OUT
/// `past` seconds into the last one. The clip must be right and be called so.
fn six_pictures(case: &Case, source: &Path, at: &[f64], first: usize, past: f64) {
    let base = if source.extension().is_some_and(|ext| ext == "mp4") {
        0.0
    } else {
        at[0]
    };
    let start = (at[first] - base - 0.002).max(0.0);
    let duration = at[first + 5] - base + past - start;
    let name = source.file_name().unwrap().to_string_lossy();
    let (clip, said, entry) = case.clip(
        source,
        &format!("{name}.{first}.{past}.mp4"),
        [&format!("{start:.4}"), &format!("{duration:.4}")],
        &[],
    );
    assert_eq!(
        shown_pictures(source, &clip),
        (first..first + 6).collect::<Vec<_>>(),
        "{name}: IN on {first}, OUT {past} s into the last picture"
    );
    assert!(!said.contains("warning: "), "{name}, IN on {first}: {said}");
    assert_eq!(entry["source_pictures"], 6, "{name}, IN on {first}");
}

/// ffprobe asked to start reading where the file starts skips its first
/// pictures: right clips were reported as differing from the source.
#[test]
#[ignore = "requires FRAMETRACE_IT=1 and ffmpeg/ffprobe on PATH"]
fn a_right_clip_near_the_start_of_the_file_is_not_called_wrong() {
    let case = Case::new("clip_start");
    let whole = case.footage("whole.mp4", &["-c:v", "libx264", "-g", "15"]);
    let whole = whole.to_str().unwrap();
    for (name, args) in [
        // Cut without re-encoding: an edit list hides the first pictures.
        ("cut.mp4", &["-ss", "0.7", "-i", whole, "-c", "copy"][..]),
        ("cut.ts", &["-i", whole, "-c", "copy"]),
    ] {
        let source = case.make(name, args);
        let at = picture_times(&source);
        for first in [0, 1, 3, 10, 28, 50] {
            six_pictures(&case, &source, &at, first, 0.015);
        }
    }
}

/// AVI counts time in whole pictures: OUT was rounded to one of them, often
/// losing the picture it lies in.
#[test]
#[ignore = "requires FRAMETRACE_IT=1 and ffmpeg/ffprobe on PATH"]
fn a_clip_of_an_avi_keeps_the_picture_out_is_in() {
    let case = Case::new("avi_out");
    for (name, rate) in [("ntsc.avi", "30000/1001"), ("slow.avi", "15")] {
        let input = format!("testsrc2=s=320x240:r={rate}:d=3");
        let source = case.make(
            name,
            &["-f", "lavfi", "-i", &input, "-c:v", "mpeg4", "-q:v", "2"],
        );
        let at = picture_times(&source);
        for first in [0, 1, 2, 7, 20, 33] {
            six_pictures(&case, &source, &at, first, 0.002);
            six_pictures(&case, &source, &at, first, 0.016);
        }
    }
}

/// Proxies made before uneven footage kept its times show other pictures at
/// a given time than the source. A saved range does not tell which proxy it
/// was marked on: it says so also after the proxy is made again.
#[test]
#[ignore = "requires FRAMETRACE_IT=1 and ffmpeg/ffprobe on PATH"]
fn a_range_marked_on_an_old_proxy_of_uneven_footage_says_so() {
    let case = Case::new("old_proxy");
    let elsewhere = Case::new("old_proxy_name");
    for (name, times, outdated) in [
        ("uneven.mkv", "N*33-30*mod(N,2)", true),
        ("even.mkv", "N*1000/30", false),
    ] {
        let source = case.uneven(name, times, &[]);
        let text = source.to_str().unwrap();
        // The name the proxy gets.
        let before = files_under(&elsewhere.dir.join("artifacts/proxies"));
        assert!(elsewhere.run(&["make-proxy"], &[text]).status.success());
        let named = files_under(&elsewhere.dir.join("artifacts/proxies"))
            .into_iter()
            .find(|path| path.extension().is_some_and(|ext| ext == "mp4") && !before.contains(path))
            .unwrap();
        let proxies = case.dir.join("artifacts/proxies");
        std::fs::create_dir_all(&proxies).unwrap();
        let old = Command::new("ffmpeg")
            .args(["-v", "error", "-i", text, "-c:v", "libx264"])
            .arg(proxies.join(named.file_name().unwrap()))
            .status()
            .unwrap();
        assert!(old.success());

        let old = named.file_name().unwrap().to_str().unwrap();
        let expected = if outdated {
            serde_json::json!([old])
        } else {
            serde_json::json!([])
        };
        let export = |clip: &str, extra: &[&str]| {
            let (_, said, entry) = case.clip(&source, clip, ["1.000", "1.000"], extra);
            (said, entry["outdated_proxies"].clone())
        };
        let (said, logged) = export(&format!("{name}.old.mp4"), &["--from-proxy"]);
        assert_eq!(said.contains("make-proxy"), outdated, "{said}");
        assert_eq!(logged, expected, "{name}");

        assert!(case.run(&["make-proxy"], &[text]).status.success());
        let (said, logged) = export(&format!("{name}.new.mp4"), &["--from-proxy"]);
        assert!(
            !said.contains("make-proxy"),
            "nothing to make again: {said}"
        );
        assert_eq!(said.contains(old), outdated, "{said}");
        assert_eq!(logged, expected, "{name}");

        // Marked on the source itself: no proxy matters.
        let (said, logged) = export(&format!("{name}.source.mp4"), &[]);
        assert!(!said.contains("warning: "), "{said}");
        assert!(logged.is_null(), "{logged}");
    }
}

/// An old proxy that cannot be read is not logged as a good one; what is
/// known of the others is still said.
#[test]
#[ignore = "requires FRAMETRACE_IT=1 and ffmpeg/ffprobe on PATH"]
fn an_unreadable_old_proxy_is_not_logged_as_good() {
    let case = Case::new("unread_proxy");
    let source = case.uneven("uneven.mkv", "N*33-30*mod(N,2)", &[]);
    let text = source.to_str().unwrap();
    let proxies = case.dir.join("artifacts/proxies");
    std::fs::create_dir_all(&proxies).unwrap();
    let named = |time: u32| {
        let selector = frametrace::util::sanitize_filename(text);
        proxies.join(format!("{selector}_proxy_{time}.mp4"))
    };
    std::fs::write(named(1), b"not a video").unwrap();
    let export = |clip: &str| {
        let (_, said, entry) = case.clip(&source, clip, ["1.000", "1.000"], &["--from-proxy"]);
        assert!(entry["outdated_proxies"].is_null(), "{entry}");
        said.contains("make-proxy")
    };
    assert!(!export("unread.mp4"));
    let old = Command::new("ffmpeg")
        .args(["-v", "error", "-i", text, "-c:v", "libx264"])
        .arg(named(2))
        .status()
        .unwrap();
    assert!(old.success());
    assert!(export("both.mp4"), "the readable one is outdated");
}

/// A proxy cut short (a copy that stopped part way) still opens: ffprobe
/// lists the pictures before the cut and exits 0. Its missing pictures of
/// the range must name it, not log it as good.
#[test]
#[ignore = "requires FRAMETRACE_IT=1 and ffmpeg/ffprobe on PATH"]
fn a_cut_short_old_proxy_is_not_logged_as_good() {
    let case = Case::new("cut_proxy");
    let elsewhere = Case::new("cut_proxy_made");
    let source = case.uneven("uneven.mkv", "N*33-30*mod(N,2)", &[]);
    let text = source.to_str().unwrap();
    // A proxy that keeps the source's times, but without its log entry here,
    // so the export measures it.
    assert!(elsewhere.run(&["make-proxy"], &[text]).status.success());
    let made = files_under(&elsewhere.dir.join("artifacts/proxies"))
        .into_iter()
        .find(|path| path.extension().is_some_and(|ext| ext == "mp4"))
        .unwrap();
    let name = made.file_name().unwrap().to_str().unwrap();
    let proxy = case.dir.join("artifacts/proxies").join(name);
    std::fs::create_dir_all(proxy.parent().unwrap()).unwrap();
    std::fs::copy(&made, &proxy).unwrap();
    let export = |clip: &str| {
        let (_, said, entry) = case.clip(&source, clip, ["1.000", "1.000"], &["--from-proxy"]);
        (said, entry["outdated_proxies"].clone())
    };
    let (said, logged) = export("whole.mp4");
    assert_eq!(logged, serde_json::json!([]), "{said}");

    // Its index comes first (faststart), so the cut keeps it readable; the
    // range (1-2 s of 4 s) lies past the cut (about 0.5 s in).
    let bytes = std::fs::read(&proxy).unwrap();
    std::fs::write(&proxy, &bytes[..bytes.len() / 6]).unwrap();
    let probe = Command::new("ffprobe")
        .args(["-v", "quiet", "-show_packets"])
        .arg(&proxy)
        .output()
        .unwrap();
    assert!(probe.status.success(), "the cut proxy must still open");
    let (said, logged) = export("cut.mp4");
    assert_eq!(logged, serde_json::json!([name]), "{said}");
    assert!(said.contains("make-proxy"), "{said}");
}

#[test]
#[ignore = "requires FRAMETRACE_IT=1 and ffmpeg/ffprobe on PATH"]
fn repair_does_not_interleave_two_cameras_as_one_recording() {
    let case = Case::new("two_cameras");
    let source = case.make(
        "both.mp4",
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=160x120:r=25:d=2",
            "-f",
            "lavfi",
            "-i",
            "testsrc=s=160x120:r=25:d=2",
            "-map",
            "0:v",
            "-map",
            "1:v",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
        ],
    );
    let out = case.run(&["repair-video"], &[source.to_str().unwrap()]);
    assert!(!out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("트랙"),
        "{out:?}"
    );
    // A recovered file may contain another complete movie after its first mdat.
    let single = case.make(
        "first.mp4",
        &[
            "-i",
            source.to_str().unwrap(),
            "-map",
            "0:v:0",
            "-c",
            "copy",
        ],
    );
    let joined = case.root.join("joined.mp4");
    std::fs::write(
        &joined,
        [
            std::fs::read(single).unwrap(),
            std::fs::read(source).unwrap(),
        ]
        .concat(),
    )
    .unwrap();
    let out = case.run(&["repair-video"], &[joined.to_str().unwrap()]);
    assert!(!out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("트랙"),
        "{out:?}"
    );
    assert!(files_under(&case.dir.join("artifacts/Recovery/Repaired")).is_empty());
}

#[test]
#[ignore = "requires FRAMETRACE_IT=1 and ffmpeg/ffprobe on PATH"]
fn out_one_microsecond_into_a_picture_keeps_it() {
    let case = Case::new("micro_out");
    for (rate, boundary, inside, count) in [
        ("25", "0.040000", "0.040001", 2),
        ("30000/1001", "0.066733", "0.066734", 3),
    ] {
        let input = format!("testsrc2=s=160x120:r={rate}:d=1");
        let video = case.make(
            &format!("v{count}.mp4"),
            &["-f", "lavfi", "-i", &input, "-c:v", "libx264"],
        );
        for (end, n) in [(boundary, count - 1), (inside, count)] {
            let (clip, said, log) = case.clip(&video, &format!("{end}.mp4"), ["0", end], &[]);
            assert_eq!(pictures(&clip).len(), n, "{said}");
            assert_eq!(log["source_pictures"], n);
            assert_eq!(log["clip_pictures"], n);
        }
    }
}

#[test]
#[ignore = "requires FRAMETRACE_IT=1 and ffmpeg/ffprobe on PATH"]
fn a_time_before_the_first_picture_does_not_get_a_later_thumbnail() {
    let case = Case::new("first_picture");
    for sound in [false, true] {
        let mut input = vec!["-f", "lavfi", "-i", "testsrc2=s=160x120:r=25:d=2"];
        if sound {
            input.extend(["-f", "lavfi", "-i", "sine=d=5", "-c:a", "aac"]);
        }
        input.extend([
            "-vf",
            "setpts=PTS+3/TB",
            "-fps_mode",
            "passthrough",
            "-c:v",
            "libx264",
        ]);
        let source = case.make(&format!("late-{sound}.mp4"), &input);
        let thumb = |time| {
            case.run(
                &["make-thumbnail"],
                &[source.to_str().unwrap(), "--time", time],
            )
        };
        let early = thumb("1");
        assert!(!early.status.success(), "{early:?}");
        assert!(String::from_utf8_lossy(&early.stderr).contains("첫 영상 프레임"));
        assert!(thumb("3").status.success());
        let (_, said, log) = case.clip(&source, &format!("part-{sound}.mp4"), ["1", "3"], &[]);
        assert!(said.contains("warning: "), "{said}");
        assert_eq!(log["missing_at_start_seconds"], 2.0);
        assert_eq!(log["clip_pictures"], 25);
    }
}

#[test]
#[ignore = "requires FRAMETRACE_IT=1 and ffmpeg/ffprobe on PATH"]
fn clips_and_proxies_disclose_partial_sources_even_when_every_readable_picture_matches() {
    let case = Case::new("partial_sources");
    let whole = case.footage(
        "whole.mp4",
        &["-c:v", "libx264", "-bf", "0", "-movflags", "+faststart"],
    );
    let both = case.make(
        "both.mp4",
        &[
            "-i",
            whole.to_str().unwrap(),
            "-map",
            "0:v",
            "-map",
            "0:v",
            "-c",
            "copy",
        ],
    );
    let packets = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "packet=pos",
            "-of",
            "csv=p=0",
        ])
        .arg(&whole)
        .output()
        .unwrap();
    let end = String::from_utf8(packets.stdout)
        .unwrap()
        .lines()
        .nth(45)
        .unwrap()
        .parse::<usize>()
        .unwrap();
    let half = case.root.join("half.mp4");
    std::fs::write(&half, &std::fs::read(&whole).unwrap()[..end]).unwrap();
    for (input, why) in [(half, "잘렸"), (both, "0:v:0")] {
        let text = input.to_str().unwrap();
        for (cmd, args, log) in [
            ("make-proxy", vec![text], "proxies/proxy-log.jsonl"),
            (
                "export-video",
                vec![text, "--format", "mp4"],
                "clips/export-log.jsonl",
            ),
        ] {
            let out = case.run(&[cmd], &args);
            assert!(out.status.success(), "{out:?}");
            assert!(
                String::from_utf8_lossy(&out.stdout).contains(why),
                "{out:?}"
            );
            let log = std::fs::read_to_string(case.dir.join("artifacts").join(log)).unwrap();
            let row: serde_json::Value = serde_json::from_str(log.lines().last().unwrap()).unwrap();
            assert!(row["source_warnings"][0].as_str().unwrap().contains(why));
        }
    }
}

#[test]
#[ignore = "requires FRAMETRACE_IT=1 and ffmpeg/ffprobe on PATH"]
fn repair_keeps_the_source_tracks_display_rotation() {
    let case = Case::new("repair_rotation");
    let source = case.footage(
        "portrait.mp4",
        &["-c:v", "libx264", "-movflags", "+faststart"],
    );
    // A quarter turn in the version 0 track header.
    let mut data = std::fs::read(&source).unwrap();
    let start = data.windows(4).position(|w| w == b"tkhd").unwrap() + 4;
    assert_eq!(data[start], 0);
    let turn = [0i32, -65536, 0, 65536, 0, 0, 0, 0, 1 << 30].map(i32::to_be_bytes);
    data[start + 40..start + 76].copy_from_slice(turn.as_flattened());
    std::fs::write(&source, &data).unwrap();
    let out = case.run(&["repair-video"], &[source.to_str().unwrap()]);
    assert!(out.status.success(), "{out:?}");
    let repaired = case
        .dir
        .join("artifacts/Recovery/Repaired/portrait_repaired.mp4");
    let expected = pictures(&source);
    assert_eq!(expected.len(), 90);
    assert_eq!(pictures(&repaired), expected);
    assert!(std::fs::read(&source).unwrap() == data);
}

#[test]
#[ignore = "requires FRAMETRACE_IT=1 and ffmpeg/ffprobe on PATH"]
fn ts_out_is_relative_to_the_stream_start_before_rounding() {
    let case = Case::new("ts_out");
    let source = case.footage("offset.ts", &["-c:v", "libx264", "-bf", "2"]);
    for (end, count) in [("0.066733", 2), ("0.066734", 3)] {
        let (clip, said, log) = case.clip(&source, &format!("{end}.mp4"), ["0", end], &[]);
        assert_eq!(pictures(&clip).len(), count, "{said}");
        assert_eq!(log["source_pictures"], count, "{said}");
        assert_eq!(log["clip_pictures"], count, "{said}");
        assert!(!said.contains("warning: "), "{said}");
    }
}

#[test]
#[ignore = "requires FRAMETRACE_IT=1 and ffmpeg/ffprobe on PATH"]
fn attached_cover_is_not_a_second_camera() {
    let case = Case::new("cover");
    let video = case.footage("one.mp4", &["-c:v", "libx264"]);
    let still = case.make(
        "cover.jpg",
        &["-i", video.to_str().unwrap(), "-frames:v", "1"],
    );
    let source = case.make(
        "covered.mp4",
        &[
            "-i",
            video.to_str().unwrap(),
            "-i",
            still.to_str().unwrap(),
            "-map",
            "0:v",
            "-map",
            "1:v",
            "-c",
            "copy",
            "-disposition:v:1",
            "attached_pic",
        ],
    );
    let (_, said, log) = case.clip(&source, "one-out.mp4", ["0", "1"], &[]);
    assert_eq!(log["source_warnings"], serde_json::json!([]), "{said}");
    assert_eq!(log["clip_pictures"], 30);
    let out = case.run(&["make-proxy"], &[source.to_str().unwrap()]);
    assert!(out.status.success(), "{out:?}");
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("0:v:0"),
        "{out:?}"
    );
}

#[test]
#[ignore = "requires FRAMETRACE_IT=1 and ffmpeg/ffprobe on PATH"]
fn ts_thumbnail_decodes_the_marked_picture_before_the_next_keyframe() {
    let case = Case::new("ts_photo");
    for interval in ["25", "250"] {
        let source = case.make(
            &format!("camera-{interval}.ts"),
            &[
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=160x120:r=25:d=4",
                "-c:v",
                "libx264",
                "-g",
                interval,
            ],
        );
        let src = source.to_str().unwrap();
        let reference = case.make(
            "reference.jpg",
            &[
                "-i",
                src,
                "-vf",
                r"select=eq(n\,8)",
                "-frames:v",
                "1",
                "-q:v",
                "3",
                "-update",
                "1",
            ],
        );
        for option in ["--time", "--relative-time"] {
            let photo = case.dir.join(format!("{interval}{option}.jpg"));
            let out = case.run(
                &["make-thumbnail"],
                &[src, option, "0.32", "--output", photo.to_str().unwrap()],
            );
            assert!(out.status.success(), "{out:?}");
            assert!(
                std::fs::read(photo).unwrap() == std::fs::read(&reference).unwrap(),
                "{interval} {option}"
            );
        }
    }
}

#[test]
#[ignore = "requires FRAMETRACE_IT=1 and ffmpeg/ffprobe on PATH"]
fn repair_discloses_unknown_camera_count_when_the_movie_header_is_lost() {
    let case = Case::new("unknown_tracks");
    let source = case.footage(
        "cameras.mp4",
        &[
            "-map",
            "0:v",
            "-map",
            "0:v",
            "-c:v",
            "libx264",
            "-x264-params",
            "repeat-headers=1",
            "-g",
            "1",
        ],
    );
    let bytes = std::fs::read(&source).unwrap();
    let end = bytes.windows(4).rposition(|p| p == b"moov").unwrap() - 4;
    std::fs::write(&source, &bytes[..end]).unwrap();
    for _ in 0..2 {
        let out = case.run(&["repair-video"], &[source.to_str().unwrap()]);
        assert!(out.status.success(), "{out:?}");
        let said = String::from_utf8(out.stdout).unwrap();
        assert_eq!(said.matches("여러 카메라").count(), 1, "{said}");
    }
    let log = std::fs::read_to_string(case.dir.join("evidence/logs/tsk-audit.jsonl")).unwrap();
    assert_eq!(log.matches("여러 카메라").count(), 1);
}
