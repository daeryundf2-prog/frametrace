#[test]
fn hash_with_restat_records_error_instead_of_aborting() {
    let dir = std::env::temp_dir().join(format!(
        "frametrace-scan-hash-restat-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("a.mp4");
    std::fs::write(&path, b"abc").unwrap();
    let metadata = std::fs::metadata(&path).unwrap();

    let (sha, status, warning) = super::hash_with_restat(&path, &metadata);
    assert_eq!(status, "complete");
    assert_eq!(
        sha.as_deref(),
        Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
    );
    assert!(warning.is_none());

    // Grown after the "before" stat: the digest is not trusted.
    std::fs::write(&path, b"abcd").unwrap();
    let (sha, status, warning) = super::hash_with_restat(&path, &metadata);
    assert_eq!(status, "changed-during-hash");
    assert!(sha.is_none());
    assert!(warning.is_some());

    // Unreadable (vanished) file: recorded as an error, no panic/abort.
    std::fs::remove_file(&path).unwrap();
    let (sha, status, warning) = super::hash_with_restat(&path, &metadata);
    assert_eq!(status, "error");
    assert!(sha.is_none());
    assert!(warning.unwrap().contains("hash_status=error"));
    let _ = std::fs::remove_dir_all(&dir);
}

use super::{
    ResumeMode, RunCheckpoint, check_video_candidate, collect_video_candidates, excluded_case_dirs,
    merge_existing_with_scan, scan_fingerprint, set_json_field,
};
use crate::model::{ProbeSummary, ScanOptions, ScanResult, SourceProfile, VideoRecord};
use std::fs;
use std::path::{Path, PathBuf};

#[test]
fn set_json_field_appends_without_reordering_existing_keys() {
    // The JSONL contract is byte-stable for already-indexed evidence:
    // stale markers must not rewrite the whole object.
    let line = r#"{"z_last":1,"a_first":"x"}"#;
    let updated = set_json_field(line, "index_status", "\"stale\"");
    let expected = r#"{"z_last":1,"a_first":"x","index_status":"stale"}"#;
    assert_eq!(updated, expected);
}

#[test]
fn set_json_field_replaces_existing_scalar_in_place() {
    let line = r#"{"id":"vid_1","stale_since_unix":5,"ext":"mp4"}"#;
    let updated = set_json_field(line, "stale_since_unix", "9");
    assert_eq!(
        updated,
        r#"{"id":"vid_1","stale_since_unix":9,"ext":"mp4"}"#
    );
}

/// A nested key (e.g. an ffprobe metadata tag) sharing the stale
/// marker's name must never be touched: only depth-1 members match.
/// Evidence files can carry tags named `index_status` planted via
/// `ffmpeg -metadata`, so this is an adversarial-input guard.
#[test]
fn set_json_field_ignores_nested_keys_with_the_same_name() {
    let line = r#"{"id":"vid_1","ffprobe":{"index_status":"attacker tag","streams":[]},"index_status":null,"ext":"mp4"}"#;
    let updated = set_json_field(line, "index_status", "\"stale\"");
    assert!(
        updated.contains(r#""ffprobe":{"index_status":"attacker tag""#),
        "nested tag must stay byte-identical: {updated}"
    );
    assert!(updated.contains(r#""index_status":"stale""#), "{updated}");
}

#[test]
fn set_json_field_appends_when_top_level_key_missing() {
    let line = r#"{"id":"vid_1","ffprobe":{"index_status":"nested decoy"}}"#;
    let updated = set_json_field(line, "stale_since_unix", "7");
    assert!(updated.ends_with(r#","stale_since_unix":7}"#), "{updated}");
    assert!(updated.contains(r#""ffprobe":{"index_status":"nested decoy"}"#));
}

#[test]
fn recognizes_common_video_extensions() {
    assert!(check_video_candidate(&PathBuf::from("a.MP4")).unwrap_or(false));
    assert!(check_video_candidate(&PathBuf::from("camera.dav")).unwrap_or(false));
    assert!(check_video_candidate(&PathBuf::from("export.g64x")).unwrap_or(false));
    assert!(check_video_candidate(&PathBuf::from("phone.glv")).unwrap_or(false));
    assert!(!check_video_candidate(&PathBuf::from("notes.txt")).unwrap_or(false));
}

#[test]
fn recognizes_mp4_magic_without_extension() {
    let path = std::env::temp_dir().join(format!(
        "forensic-video-workstation-test-{}",
        std::process::id()
    ));
    fs::write(&path, b"\0\0\0\x18ftypmp42").unwrap();
    assert!(check_video_candidate(&path).unwrap_or(false));
    let _ = fs::remove_file(path);
}

#[test]
fn rejects_files_that_mention_ftyp_in_text() {
    let path = std::env::temp_dir().join(format!(
        "frametrace-false-magic-test-{}.jsonl",
        std::process::id()
    ));
    fs::write(
        &path,
        r#"{"signature":"mp4-ftyp","note":"audit text mentioning ftyp boxes"}"#,
    )
    .unwrap();
    assert!(!check_video_candidate(&path).unwrap_or(false));
    let _ = fs::remove_file(path);
}

#[test]
fn rejects_scanning_the_case_directory_as_source() {
    let root = std::env::temp_dir().join(format!(
        "frametrace-case-source-reject-test-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let canonical = root.canonicalize().unwrap();
    let err = excluded_case_dirs(&canonical, &canonical).unwrap_err();
    assert!(err.contains("source directory cannot be the FrameTrace case directory"));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn collect_candidates_skips_excluded_case_output_tree() {
    let root = std::env::temp_dir().join(format!(
        "frametrace-scan-exclusion-test-{}",
        std::process::id()
    ));
    let source_dir = root.join("source");
    let case_dir = source_dir.join("case");
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(source_dir.join("camera")).unwrap();
    fs::create_dir_all(case_dir.join("artifacts/clips")).unwrap();
    fs::write(source_dir.join("camera/real.mp4"), b"not actually media").unwrap();
    fs::write(
        case_dir.join("artifacts/clips/derived.mp4"),
        b"not actually media",
    )
    .unwrap();

    let collection =
        collect_video_candidates(&source_dir, None, std::slice::from_ref(&case_dir)).unwrap();
    let names = collection
        .files
        .iter()
        .map(|path| path.file_name().unwrap().to_string_lossy().to_string())
        .collect::<Vec<_>>();
    assert_eq!(names, vec!["real.mp4"]);
    assert!(
        collection
            .warnings
            .iter()
            .any(|warning| warning.contains("skipped FrameTrace case output directory"))
    );

    let _ = fs::remove_dir_all(root);
}

/// A case directory nested inside the source is excluded through the SAME
/// canonical form `scan_folder` uses for the source (`canonicalize_display`,
/// no `\\?\` prefix). With a plain `canonicalize()` the comparison was
/// always false on Windows and the case's own clips were indexed as
/// evidence. Runs on every platform; the prefix mismatch only exists on
/// Windows, where this test failed before the fix.
#[test]
fn nested_case_dir_is_excluded_using_the_source_canonical_form() {
    let root = std::env::temp_dir().join(format!(
        "frametrace-nested-case-canonical-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    let source_dir = root.join("source");
    let case_dir = source_dir.join("case");
    fs::create_dir_all(source_dir.join("camera")).unwrap();
    fs::create_dir_all(case_dir.join("db")).unwrap();
    fs::create_dir_all(case_dir.join("artifacts/clips")).unwrap();
    fs::write(source_dir.join("camera/real.mp4"), b"\0\0\0\x18ftypmp42one").unwrap();
    fs::write(
        case_dir.join("artifacts/clips/derived.mp4"),
        b"\0\0\0\x18ftypmp42two",
    )
    .unwrap();

    // Exactly what scan_folder does: source canonicalized for display,
    // case dir handed over as given (possibly relative/un-normalized).
    let canonical_source = crate::util::canonicalize_display(&source_dir).unwrap();
    let excluded = excluded_case_dirs(&case_dir, &canonical_source).unwrap();
    assert_eq!(
        excluded.len(),
        1,
        "nested case dir must be excluded: {excluded:?}"
    );
    assert!(
        !excluded[0].to_string_lossy().starts_with(r"\\?\"),
        "exclusion must use the display form: {:?}",
        excluded[0]
    );
    let collection = collect_video_candidates(&canonical_source, None, &excluded).unwrap();
    let names: Vec<String> = collection
        .files
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
        .collect();
    assert_eq!(names, vec!["real.mp4"]);
    assert_eq!(
        collection
            .warnings
            .iter()
            .filter(|w| w.contains("skipped FrameTrace case output directory"))
            .count(),
        1,
        "{:?}",
        collection.warnings
    );

    // End to end through scan_folder as well.
    let options = ScanOptions {
        use_ffprobe: false,
        ..ScanOptions::default()
    };
    let result =
        super::scan_folder(&case_dir, &source_dir, &options, ResumeMode::Auto, None).unwrap();
    assert_eq!(result.video_count, 1, "{:?}", result.warnings);
    let index = fs::read_to_string(case_dir.join("db/videos.jsonl")).unwrap();
    assert!(index.contains("real.mp4"));
    assert!(
        !index.contains("derived.mp4"),
        "case output re-indexed: {index}"
    );
    let _ = fs::remove_dir_all(root);
}

/// Links are not followed, and that is reported instead of silently
/// dropping whatever sits behind them (Windows junctions show up as
/// symlinks). The junction is made with `mklink /J`, which needs no
/// privilege; the unix variant is a plain directory symlink.
#[test]
fn symlinked_directory_is_skipped_with_a_warning() {
    let root =
        std::env::temp_dir().join(format!("frametrace-scan-junction-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let source_dir = root.join("source");
    let target = root.join("elsewhere");
    fs::create_dir_all(&source_dir).unwrap();
    fs::create_dir_all(&target).unwrap();
    fs::write(target.join("behind.mp4"), b"\0\0\0\x18ftypmp42x").unwrap();
    fs::write(source_dir.join("direct.mp4"), b"\0\0\0\x18ftypmp42y").unwrap();
    let link = source_dir.join("linked");
    #[cfg(windows)]
    {
        let status = crate::util::hide_console(&mut std::process::Command::new("cmd"))
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&target)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("run mklink");
        assert!(status.success(), "mklink /J failed: {status}");
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(&target, &link).unwrap();
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink(),
        "fixture link is not reported as a symlink"
    );

    let collection = collect_video_candidates(&source_dir, None, &[]).unwrap();
    let names: Vec<String> = collection
        .files
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
        .collect();
    assert_eq!(names, vec!["direct.mp4"], "link must not be followed");
    assert!(
        collection
            .warnings
            .iter()
            .any(|w| w.contains("junction") && w.contains("linked")),
        "{:?}",
        collection.warnings
    );
    // Remove the link itself first so the cleanup never recurses into
    // the target through it.
    let _ = fs::remove_dir(&link);
    let _ = fs::remove_file(&link);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn deserializes_published_jsonl_records_through_serde() {
    let line = r#"{"id":"vid_000001","source_path":"C:\\Evidence\\a\tb.mp4","relative_path":"a\tb.mp4","extension":"mp4","size_bytes":1,"modified_unix":null,"sha256":null,"hash_status":"skipped","confidence":"extension-candidate","source_profile":{"lane":"generic-video","vendor":"Generic media","parser":"generic_media","confidence":"medium","recommended_action":"Use ffprobe/FFmpeg first; preserve original and export derived clips only when requested.","evidence":["extension"]},"duration_seconds":12.5,"format_name":"mov,mp4,m4a","video_codec":"h264","audio_codec":null,"width":1920,"height":1080,"ffprobe_ok":true,"ffprobe_error":null,"ffprobe":null}"#;
    let record: VideoRecord = serde_json::from_str(line).unwrap();
    assert_eq!(record.id, "vid_000001");
    assert_eq!(record.source_path, PathBuf::from("C:\\Evidence\\a\tb.mp4"));
    assert!(record.probe.ok);
    assert_eq!(record.probe.width, Some(1920));
    assert_eq!(record.probe.duration_seconds, Some(12.5));

    // Round-trip keeps the published contract parseable.
    let reparsed: VideoRecord = serde_json::from_str(&record.to_json()).unwrap();
    assert_eq!(reparsed.id, record.id);
    assert_eq!(reparsed.probe.width, record.probe.width);
}

/// An indexed file that still exists but whose metadata cannot be read
/// (here: a self-referential symlink, ELOOP) must be carried forward
/// unchanged, not marked stale; a genuinely missing one is still stale.
#[cfg(unix)]
#[test]
fn metadata_error_carries_record_forward_instead_of_stale() {
    let case_dir = std::env::temp_dir().join(format!(
        "frametrace-metadata-error-merge-test-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&case_dir);
    fs::create_dir_all(case_dir.join("db")).unwrap();
    let looped = case_dir.join("loop.mp4");
    std::os::unix::fs::symlink(&looped, &looped).unwrap();
    assert!(fs::metadata(&looped).is_err());
    assert_eq!(
        super::source_presence(&looped),
        super::SourcePresence::MetadataError
    );
    let unreadable = VideoRecord {
        id: "vid_000001".to_string(),
        source_path: looped.clone(),
        relative_path: "loop.mp4".to_string(),
        extension: "mp4".to_string(),
        size_bytes: 1,
        modified_unix: None,
        modified_nanos: None,
        sha256: None,
        hash_status: "skipped".to_string(),
        probe: ProbeSummary::skipped(),
        confidence: "extension-candidate".to_string(),
        source_profile: SourceProfile::generic_media("test"),
    };
    let gone = VideoRecord {
        id: "vid_000002".to_string(),
        source_path: case_dir.join("gone.mp4"),
        ..unreadable.clone()
    };
    let original_line = unreadable.to_json();
    fs::write(
        case_dir.join("db/videos.jsonl"),
        format!("{}\n{}\n", original_line, gone.to_json()),
    )
    .unwrap();
    let result = ScanResult {
        source_path: case_dir.clone(),
        scanned_unix: 5,
        video_count: 0,
        total_bytes: 0,
        unchanged_files: 0,
        resumed_from_checkpoint: 0,
        warnings: Vec::new(),
        options: ScanOptions::default(),
        records: Vec::new(),
    };
    let merged = merge_existing_with_scan(&case_dir, &result).unwrap();
    assert_eq!(merged.len(), 2, "{merged:?}");
    assert_eq!(merged[0].json_line, original_line.trim());
    assert!(!merged[0].json_line.contains("stale"));
    assert!(merged[1].json_line.contains(r#""index_status":"stale""#));
    let _ = fs::remove_dir_all(case_dir);
}

/// A file that vanished while indexed under BOTH the legacy `\\?\` and
/// clean spellings must converge to one stale record, not two.
#[test]
fn stale_marking_dedupes_legacy_and_clean_spellings() {
    let case_dir = std::env::temp_dir().join(format!(
        "frametrace-stale-dedupe-test-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&case_dir);
    fs::create_dir_all(case_dir.join("db")).unwrap();

    let legacy = VideoRecord {
        id: "vid_000001".to_string(),
        source_path: PathBuf::from(r"\\?\C:\gone\one.mp4"),
        relative_path: "one.mp4".to_string(),
        extension: "mp4".to_string(),
        size_bytes: 1,
        modified_unix: None,
        modified_nanos: None,
        sha256: None,
        hash_status: "skipped".to_string(),
        probe: ProbeSummary::skipped(),
        confidence: "extension-candidate".to_string(),
        source_profile: SourceProfile::generic_media("test"),
    };
    let clean = VideoRecord {
        id: "vid_000002".to_string(),
        source_path: PathBuf::from(r"C:\gone\one.mp4"),
        ..legacy.clone()
    };
    fs::write(
        case_dir.join("db/videos.jsonl"),
        format!("{}\n{}\n", legacy.to_json(), clean.to_json()),
    )
    .unwrap();

    let result = ScanResult {
        source_path: PathBuf::from(r"C:\elsewhere"),
        scanned_unix: 5,
        video_count: 0,
        total_bytes: 0,
        unchanged_files: 0,
        resumed_from_checkpoint: 0,
        warnings: Vec::new(),
        options: ScanOptions::default(),
        records: Vec::new(),
    };

    let merged = merge_existing_with_scan(&case_dir, &result).unwrap();
    assert_eq!(
        merged.len(),
        1,
        "duplicate spellings must converge: {merged:?}"
    );
    assert!(merged[0].json_line.contains(r#""index_status":"stale""#));
    let _ = fs::remove_dir_all(case_dir);
}

/// One id under two spellings of a path used to lose the second row, and
/// its mark was then shown on the first recording.
#[test]
fn one_id_with_two_contents_stops_the_scan() {
    let (case_dir, source_dir) = incremental_fixture("one-id-two-contents");
    let row = |path: &str, sha: Option<&str>, modified| {
        VideoRecord {
            id: "vid_000001".into(),
            source_path: path.into(),
            relative_path: "a.mp4".into(),
            extension: "mp4".into(),
            size_bytes: 4,
            modified_unix: Some(modified),
            modified_nanos: None,
            sha256: sha.map(str::to_string),
            hash_status: "complete".into(),
            probe: ProbeSummary::skipped(),
            confidence: "extension-candidate".into(),
            source_profile: SourceProfile::generic_media("test"),
        }
        .to_json()
    };
    let (plain, extended) = (r"C:\cam\a.mp4", r"\\?\C:\cam\a.mp4");
    let scan = || {
        super::scan_folder(
            &case_dir,
            &source_dir,
            &Default::default(),
            ResumeMode::Auto,
            None,
        )
    };
    let index = case_dir.join("db/videos.jsonl");
    let red = row(plain, Some("aa"), 1);
    for other in [
        row(extended, Some("bb"), 1),
        row(extended, None, 1),
        row(plain, Some("bb"), 1),
    ] {
        let before = format!("{red}\n{other}\n");
        fs::write(&index, &before).unwrap();
        let err = scan().unwrap_err();
        assert!(err.contains("conflicting scan id vid_000001"), "{err}");
        assert_eq!(fs::read_to_string(&index).unwrap(), before);
    }
    fs::write(&index, format!("{red}\n{}\n", row(extended, Some("AA"), 2))).unwrap();
    scan().unwrap();
    assert_eq!(fs::read_to_string(&index).unwrap().lines().count(), 1);
    fs::remove_dir_all(case_dir.parent().unwrap()).unwrap();
}

#[test]
fn merges_scan_records_without_dropping_existing_case_index() {
    let case_dir =
        std::env::temp_dir().join(format!("frametrace-merge-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&case_dir);
    fs::create_dir_all(case_dir.join("db")).unwrap();

    let first = VideoRecord {
        id: "vid_000001".to_string(),
        source_path: PathBuf::from("/evidence/one.mp4"),
        relative_path: "one.mp4".to_string(),
        extension: "mp4".to_string(),
        size_bytes: 1,
        modified_unix: None,
        modified_nanos: None,
        sha256: None,
        hash_status: "skipped".to_string(),
        probe: ProbeSummary::skipped(),
        confidence: "extension-candidate".to_string(),
        source_profile: SourceProfile::generic_media("test"),
    };
    let second = VideoRecord {
        id: "vid_000002".to_string(),
        source_path: PathBuf::from("/evidence/two.mp4"),
        relative_path: "two.mp4".to_string(),
        extension: "mp4".to_string(),
        size_bytes: 2,
        modified_unix: None,
        modified_nanos: None,
        sha256: None,
        hash_status: "skipped".to_string(),
        probe: ProbeSummary::skipped(),
        confidence: "extension-candidate".to_string(),
        source_profile: SourceProfile::generic_media("test"),
    };
    fs::write(
        case_dir.join("db/videos.jsonl"),
        format!("{}\n{}\n", first.to_json(), second.to_json()),
    )
    .unwrap();

    let rescanned_second = VideoRecord {
        sha256: Some("abc".to_string()),
        hash_status: "complete".to_string(),
        ..second
    };
    let result = ScanResult {
        source_path: PathBuf::from("/evidence"),
        scanned_unix: 1,
        video_count: 1,
        total_bytes: 2,
        unchanged_files: 0,
        resumed_from_checkpoint: 0,
        warnings: Vec::new(),
        options: ScanOptions::default(),
        records: vec![rescanned_second],
    };

    let merged = merge_existing_with_scan(&case_dir, &result).unwrap();
    assert_eq!(merged.len(), 2);
    assert!(merged[0].json_line.contains("\"id\":\"vid_000001\""));
    assert!(merged[0].json_line.contains("\"index_status\":\"stale\""));
    assert!(merged[0].json_line.contains("\"stale_since_unix\":1"));
    assert!(merged[1].json_line.contains("\"id\":\"vid_000002\""));
    assert!(merged[1].json_line.contains("\"sha256\":\"abc\""));

    let _ = fs::remove_dir_all(case_dir);
}

#[test]
fn upgrades_legacy_extended_prefix_paths_without_duplicating_ids() {
    let case_dir = std::env::temp_dir().join(format!(
        "frametrace-legacy-path-test-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&case_dir);
    fs::create_dir_all(case_dir.join("db")).unwrap();

    let legacy = VideoRecord {
        id: "vid_000001".to_string(),
        source_path: PathBuf::from(r"\\?\C:\evidence\one.mp4"),
        relative_path: "one.mp4".to_string(),
        extension: "mp4".to_string(),
        size_bytes: 1,
        modified_unix: None,
        modified_nanos: None,
        sha256: None,
        hash_status: "skipped".to_string(),
        probe: ProbeSummary::skipped(),
        confidence: "extension-candidate".to_string(),
        source_profile: SourceProfile::generic_media("test"),
    };
    fs::write(
        case_dir.join("db/videos.jsonl"),
        format!("{}\n", legacy.to_json()),
    )
    .unwrap();

    let rescanned = VideoRecord {
        source_path: PathBuf::from(r"C:\evidence\one.mp4"),
        sha256: Some("abc".to_string()),
        hash_status: "complete".to_string(),
        ..legacy
    };
    let result = ScanResult {
        source_path: PathBuf::from(r"C:\evidence"),
        scanned_unix: 2,
        video_count: 1,
        total_bytes: 1,
        unchanged_files: 0,
        resumed_from_checkpoint: 0,
        warnings: Vec::new(),
        options: ScanOptions::default(),
        records: vec![rescanned],
    };

    let merged = merge_existing_with_scan(&case_dir, &result).unwrap();
    assert_eq!(merged.len(), 1, "same file must not duplicate records");
    assert!(merged[0].json_line.contains("\"id\":\"vid_000001\""));
    assert!(merged[0].json_line.contains(r"C:\\evidence\\one.mp4"));
    assert!(!merged[0].json_line.contains("index_status"));

    let _ = fs::remove_dir_all(case_dir);
}

fn incremental_fixture(name: &str) -> (PathBuf, PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "frametrace-incremental-{name}-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    let case_dir = root.join("case");
    let source_dir = root.join("source");
    fs::create_dir_all(case_dir.join("db")).unwrap();
    fs::create_dir_all(&source_dir).unwrap();
    (case_dir, source_dir)
}

#[test]
fn client_summary_recovers_an_empty_or_missing_index_from_sqlite() {
    let (case, source) = incremental_fixture("summary-sqlite");
    let kept = source.join("20260304_100500.mp4");
    let lost = source.join("20260304_100600.mp4");
    fs::write(&kept, b"kept").unwrap();
    fs::write(&lost, b"lost").unwrap();
    let options = ScanOptions {
        use_ffprobe: false,
        ..Default::default()
    };
    super::scan_folder(&case, &source, &options, ResumeMode::Auto, None).unwrap();
    fs::remove_file(lost).unwrap();
    super::scan_folder(&case, &source, &options, ResumeMode::Auto, None).unwrap();

    let moment = crate::client_summary::Moment::parse("2026-03-04 10:05", 0, 2).unwrap();
    let report = || crate::client_summary::render(&case, &moment).unwrap();
    let full = report();
    assert!(full.contains("1개가 남아 있습니다"));
    assert!(full.contains("이전 색인 1개는 잔존 집계에서 제외"));
    let index = case.join("db/videos.jsonl");
    fs::write(&index, "").unwrap();
    let empty = report();
    assert_eq!(fs::read(&index).unwrap(), b"");
    fs::write(&index, " \n\t").unwrap();
    assert_eq!(report(), empty);
    fs::write(&index, "{").unwrap();
    assert!(crate::client_summary::render(&case, &moment).is_err());
    fs::remove_file(&index).unwrap();
    let missing = crate::client_summary::render(&case, &moment);
    assert!(!index.exists());
    fs::remove_dir_all(case.parent().unwrap()).unwrap();
    assert!(empty.contains("1개가 남아 있습니다"), "{empty}");
    for html in [empty, missing.unwrap()] {
        assert!(html.contains("이전 색인 1개는 잔존 집계에서 제외"));
        assert!(html.contains("케이스 DB"));
        assert_eq!(html.split("<tbody>").nth(1), full.split("<tbody>").nth(1));
    }
}

#[test]
fn missing_since_survives_other_scans_until_rediscovery() {
    let (case, source) = incremental_fixture("first-missing");
    let other = case.parent().unwrap().join("other");
    fs::create_dir(&other).unwrap();
    let file = source.join("a.mp4");
    let options = ScanOptions {
        use_ffprobe: false,
        ..Default::default()
    };
    let mut empty = super::scan_folder(&case, &other, &options, ResumeMode::Auto, None).unwrap();
    let detached = case.parent().unwrap().join("detached.mp4");
    fs::write(&detached, b"clip").unwrap();
    for first in [100, 200] {
        fs::rename(&detached, &file).unwrap();
        super::scan_folder(&case, &source, &options, ResumeMode::Auto, None).unwrap();
        let index = case.join("db/videos.jsonl");
        assert!(
            !fs::read_to_string(&index)
                .unwrap()
                .contains("stale_since_unix")
        );
        fs::rename(&file, &detached).unwrap();
        for at in [first, first + 1] {
            empty.scanned_unix = at;
            super::write_scan_outputs(&case, &empty).unwrap();
        }
        let row: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(index).unwrap()).unwrap();
        assert_eq!(row["stale_since_unix"], first);
        assert_eq!(row["id"], "vid_000001");
        let stored = crate::case_db::load_video_record_lines(&case).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&stored[0]).unwrap(),
            row
        );
        let path = case.join("db/timeline.jsonl");
        crate::timeline::generate_timeline(&case, &path).unwrap();
        let events: Vec<serde_json::Value> = fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .filter(|e: &serde_json::Value| e["kind"] == "file-marked-stale")
            .collect();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["ts_unix"], first);
    }
    fs::remove_dir_all(case.parent().unwrap()).unwrap();
}

fn read_jsonl_ids_with_hash(case_dir: &std::path::Path) -> Vec<(String, bool)> {
    let text = fs::read_to_string(case_dir.join("db/videos.jsonl")).unwrap();
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let value: serde_json::Value = serde_json::from_str(line).unwrap();
            (
                value["id"].as_str().unwrap().to_string(),
                value["sha256"].is_string(),
            )
        })
        .collect()
}

/// Unchanged files (same size+mtime) are reused verbatim: no re-hash,
/// no re-probe, and the stored JSONL line survives byte-identical.
#[test]
fn incremental_rescan_skips_unchanged_files() {
    let (case_dir, source_dir) = incremental_fixture("skip");
    fs::write(source_dir.join("a.mp4"), b"\0\0\0\x18ftypmp42one").unwrap();
    fs::write(source_dir.join("b.mp4"), b"\0\0\0\x18ftypmp42two").unwrap();
    let options = ScanOptions {
        hash_files: false,
        use_ffprobe: false,
        ..ScanOptions::default()
    };
    let first =
        super::scan_folder(&case_dir, &source_dir, &options, ResumeMode::Auto, None).unwrap();
    assert_eq!(first.video_count, 2);
    let before = fs::read_to_string(case_dir.join("db/videos.jsonl")).unwrap();

    let rescan = super::scan_folder(
        &case_dir,
        &source_dir,
        &ScanOptions {
            incremental: true,
            ..options.clone()
        },
        ResumeMode::Auto,
        None,
    )
    .unwrap();
    assert_eq!(rescan.video_count, 0, "nothing was re-processed");
    assert_eq!(rescan.unchanged_files, 2);
    let after = fs::read_to_string(case_dir.join("db/videos.jsonl")).unwrap();
    assert_eq!(before, after, "unchanged records must stay verbatim");

    // ...but --hash against never-hashed records must NOT skip them.
    let hashed = super::scan_folder(
        &case_dir,
        &source_dir,
        &ScanOptions {
            hash_files: true,
            incremental: true,
            ..ScanOptions::default()
        },
        ResumeMode::Auto,
        None,
    )
    .unwrap();
    assert_eq!(hashed.video_count, 2);
    assert_eq!(hashed.unchanged_files, 0);
    let rows = read_jsonl_ids_with_hash(&case_dir);
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|(_, hashed)| *hashed));

    let _ = fs::remove_dir_all(case_dir.parent().unwrap());
}

/// A file whose size changed is re-indexed; one that disappeared is
/// marked stale; a brand-new file is indexed with a fresh id.
#[test]
fn incremental_rescan_reindexes_changed_and_marks_deleted_stale() {
    let (case_dir, source_dir) = incremental_fixture("change");
    fs::write(source_dir.join("keep.mp4"), b"\0\0\0\x18ftypmp42keep").unwrap();
    fs::write(source_dir.join("change.mp4"), b"\0\0\0\x18ftypmp42v1").unwrap();
    fs::write(source_dir.join("gone.mp4"), b"\0\0\0\x18ftypmp42gone").unwrap();
    let options = ScanOptions {
        hash_files: true,
        use_ffprobe: false,
        ..ScanOptions::default()
    };
    let first =
        super::scan_folder(&case_dir, &source_dir, &options, ResumeMode::Auto, None).unwrap();
    assert_eq!(first.video_count, 3);
    let index_before = fs::read_to_string(case_dir.join("db/videos.jsonl")).unwrap();
    let keep_line = index_before
        .lines()
        .find(|line| line.contains("keep.mp4"))
        .unwrap()
        .to_string();
    let change_sha = {
        let line = index_before
            .lines()
            .find(|line| line.contains("change.mp4"))
            .unwrap();
        serde_json::from_str::<serde_json::Value>(line).unwrap()["sha256"]
            .as_str()
            .unwrap()
            .to_string()
    };

    fs::write(
        source_dir.join("change.mp4"),
        b"\0\0\0\x18ftypmp42v2-longer",
    )
    .unwrap();
    fs::remove_file(source_dir.join("gone.mp4")).unwrap();
    fs::write(source_dir.join("new.mov"), b"\0\0\0\x18ftypmp42new").unwrap();

    let rescan = super::scan_folder(
        &case_dir,
        &source_dir,
        &ScanOptions {
            incremental: true,
            ..options
        },
        ResumeMode::Auto,
        None,
    )
    .unwrap();
    assert_eq!(rescan.video_count, 2, "changed + new files processed");
    assert_eq!(rescan.unchanged_files, 1, "keep.mp4 skipped");

    let index_after = fs::read_to_string(case_dir.join("db/videos.jsonl")).unwrap();
    let lines: Vec<&str> = index_after
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    assert_eq!(lines.len(), 4, "stale record stays in the index");

    let keep_after = lines.iter().find(|line| line.contains("keep.mp4")).unwrap();
    assert_eq!(*keep_after, keep_line, "unchanged record is verbatim");
    let gone = lines.iter().find(|line| line.contains("gone.mp4")).unwrap();
    assert!(gone.contains("\"index_status\":\"stale\""), "{gone}");
    assert!(gone.contains("\"stale_since_unix\""));
    let changed = lines
        .iter()
        .find(|line| line.contains("change.mp4"))
        .unwrap();
    let changed_sha = serde_json::from_str::<serde_json::Value>(changed).unwrap()["sha256"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(changed_sha, change_sha, "changed file re-hashed");
    assert!(!changed.contains("index_status"));
    assert!(lines.iter().any(|line| line.contains("new.mov")));

    let _ = fs::remove_dir_all(case_dir.parent().unwrap());
}

/// A record already flagged must not be skipped: reprocessing clears the
/// marker by regenerating the record.
#[test]
fn incremental_rescan_refreshes_flagged_records() {
    let (case_dir, source_dir) = incremental_fixture("flagged");
    fs::write(source_dir.join("a.mp4"), b"\0\0\0\x18ftypmp42one").unwrap();
    let options = ScanOptions {
        use_ffprobe: false,
        ..ScanOptions::default()
    };
    super::scan_folder(&case_dir, &source_dir, &options, ResumeMode::Auto, None).unwrap();
    // Flag the record, then rescan unchanged: the flag forces a fresh
    // record, so the flag does not linger on live evidence.
    let index_path = case_dir.join("db/videos.jsonl");
    let flagged = set_json_field(
        &fs::read_to_string(&index_path).unwrap(),
        "index_status",
        "\"stale\"",
    );
    fs::write(&index_path, flagged).unwrap();
    let rescan = super::scan_folder(
        &case_dir,
        &source_dir,
        &ScanOptions {
            incremental: true,
            ..options
        },
        ResumeMode::Auto,
        None,
    )
    .unwrap();
    assert_eq!(rescan.video_count, 1);
    assert_eq!(rescan.unchanged_files, 0);
    let index_after = fs::read_to_string(&index_path).unwrap();
    assert!(!index_after.contains("index_status"), "{index_after}");
    let _ = fs::remove_dir_all(case_dir.parent().unwrap());
}

/// Writes the checkpoint a crashed run would have left: header +
/// `record_lines` already-completed records.
fn leave_checkpoint(
    case_dir: &Path,
    source_dir: &Path,
    options: &ScanOptions,
    record_lines: &[String],
) {
    // scan_folder fingerprints the CANONICALIZED source path, so the
    // crafted checkpoint must be computed the same way.
    let source_dir = crate::util::canonicalize_display(source_dir).unwrap();
    let candidates = collect_video_candidates(&source_dir, None, &[]).unwrap();
    let fingerprint = scan_fingerprint(&source_dir, options, &candidates.files);
    let mut checkpoint = RunCheckpoint::begin(
        &case_dir.join("db/scan-progress.jsonl"),
        "scan-folder",
        &fingerprint,
        ResumeMode::Auto,
    )
    .unwrap();
    for line in record_lines {
        let record: VideoRecord = serde_json::from_str(line).unwrap();
        let observed = super::observed_file(&record.source_path);
        checkpoint
            .append_line(&super::CheckpointRecord::line(&record, observed.as_deref()).unwrap())
            .unwrap();
    }
    // Drop without finish: the interrupted run's state stays on disk.
}

/// An interrupted run's checkpoint replays finished records verbatim —
/// no re-hash, no re-probe — and the rerun still indexes everything.
#[test]
fn resume_replays_checkpointed_records() {
    let (case_dir, source_dir) = incremental_fixture("resume");
    fs::write(source_dir.join("a.mp4"), b"\0\0\0\x18ftypmp42one").unwrap();
    fs::write(source_dir.join("b.mp4"), b"\0\0\0\x18ftypmp42two").unwrap();
    fs::write(source_dir.join("c.mp4"), b"\0\0\0\x18ftypmp42three").unwrap();
    let options = ScanOptions {
        hash_files: true,
        use_ffprobe: false,
        ..ScanOptions::default()
    };
    let first =
        super::scan_folder(&case_dir, &source_dir, &options, ResumeMode::Auto, None).unwrap();
    assert_eq!(first.video_count, 3);
    let record_lines: Vec<String> = fs::read_to_string(case_dir.join("db/videos.jsonl"))
        .unwrap()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(str::to_string)
        .collect();
    assert_eq!(record_lines.len(), 3);

    // Simulate the crash: index outputs never written, checkpoint with
    // the first two processed files survives.
    for file in [
        "db/videos.jsonl",
        "db/video_index.json",
        "db/video_paths.tsv",
    ] {
        let _ = fs::remove_file(case_dir.join(file));
    }
    leave_checkpoint(&case_dir, &source_dir, &options, &record_lines[..2]);

    let second =
        super::scan_folder(&case_dir, &source_dir, &options, ResumeMode::Auto, None).unwrap();
    assert_eq!(second.resumed_from_checkpoint, 2);
    assert_eq!(second.video_count, 3);
    assert!(
        !case_dir.join("db/scan-progress.jsonl").exists(),
        "checkpoint deleted on full success"
    );
    let index = fs::read_to_string(case_dir.join("db/videos.jsonl")).unwrap();
    for name in ["a.mp4", "b.mp4", "c.mp4"] {
        assert!(index.contains(name), "index missing {name}");
    }
    // The replayed lines are byte-identical to what the crashed run
    // computed — resume does not rewrite prior work.
    for line in index.lines().filter(|line| line.contains(".mp4")) {
        if line.contains("a.mp4") {
            assert_eq!(line, record_lines[0]);
        } else if line.contains("b.mp4") {
            assert_eq!(line, record_lines[1]);
        }
    }
    // The resume is audit-logged.
    let scan_log = fs::read_to_string(case_dir.join("evidence/logs/scan-log.jsonl")).unwrap();
    assert!(scan_log.contains("\"event\":\"scan-resume\""), "{scan_log}");
    assert!(scan_log.contains("\"resumed_records\":2"), "{scan_log}");

    let _ = fs::remove_dir_all(case_dir.parent().unwrap());
}

/// A checkpoint whose input fingerprint does not match (e.g. recorded
/// against different scan options) is discarded, not silently reused.
#[test]
fn resume_rejects_stale_fingerprint_and_scans_fresh() {
    let (case_dir, source_dir) = incremental_fixture("stalefp");
    fs::write(source_dir.join("a.mp4"), b"\0\0\0\x18ftypmp42one").unwrap();
    let options = ScanOptions {
        use_ffprobe: false,
        ..ScanOptions::default()
    };
    let checkpoint_path = case_dir.join("db/scan-progress.jsonl");
    {
        let mut checkpoint =
            RunCheckpoint::begin(&checkpoint_path, "scan-folder", "bogus", ResumeMode::Auto)
                .unwrap();
        checkpoint.append_line("{\"id\":\"vid_000001\"}").unwrap();
    }

    let result =
        super::scan_folder(&case_dir, &source_dir, &options, ResumeMode::Auto, None).unwrap();
    assert_eq!(result.resumed_from_checkpoint, 0);
    assert_eq!(result.video_count, 1);
    assert!(
        result
            .warnings
            .iter()
            .any(|warning| warning.contains("different inputs")),
        "expected a stale-checkpoint warning: {:?}",
        result.warnings
    );
    let _ = fs::remove_dir_all(case_dir.parent().unwrap());
}

/// A checkpoint file torn mid-append drops only the incomplete tail:
/// complete records still replay.
#[test]
fn resume_tolerates_torn_checkpoint_tail() {
    let (case_dir, source_dir) = incremental_fixture("torntail");
    fs::write(source_dir.join("a.mp4"), b"\0\0\0\x18ftypmp42one").unwrap();
    fs::write(source_dir.join("b.mp4"), b"\0\0\0\x18ftypmp42two").unwrap();
    let options = ScanOptions {
        use_ffprobe: false,
        ..ScanOptions::default()
    };
    let first =
        super::scan_folder(&case_dir, &source_dir, &options, ResumeMode::Auto, None).unwrap();
    assert_eq!(first.video_count, 2);
    let record_lines: Vec<String> = fs::read_to_string(case_dir.join("db/videos.jsonl"))
        .unwrap()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(str::to_string)
        .collect();
    for file in [
        "db/videos.jsonl",
        "db/video_index.json",
        "db/video_paths.tsv",
    ] {
        let _ = fs::remove_file(case_dir.join(file));
    }
    leave_checkpoint(&case_dir, &source_dir, &options, &record_lines[..1]);
    // Torn tail: partial JSON appended without a newline.
    use std::io::Write;
    let mut handle = fs::OpenOptions::new()
        .append(true)
        .open(case_dir.join("db/scan-progress.jsonl"))
        .unwrap();
    handle.write_all(b"{\"id\":\"vid_").unwrap();
    drop(handle);

    let second =
        super::scan_folder(&case_dir, &source_dir, &options, ResumeMode::Auto, None).unwrap();
    assert_eq!(second.resumed_from_checkpoint, 1);
    assert_eq!(second.video_count, 2);
    let _ = fs::remove_dir_all(case_dir.parent().unwrap());
}

fn hashes_of_lines<'a>(
    lines: impl Iterator<Item = &'a str>,
) -> std::collections::HashMap<String, (Option<String>, String)> {
    lines
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let value: serde_json::Value = serde_json::from_str(line).unwrap();
            (
                value["relative_path"].as_str().unwrap().to_string(),
                (
                    value["sha256"].as_str().map(str::to_string),
                    value["hash_status"].as_str().unwrap().to_string(),
                ),
            )
        })
        .collect()
}

fn jsonl_hashes(case_dir: &Path) -> std::collections::HashMap<String, (Option<String>, String)> {
    let text = fs::read_to_string(case_dir.join("db/videos.jsonl")).unwrap();
    hashes_of_lines(text.lines())
}

#[test]
fn lighter_rescan_recovers_missing_jsonl_from_sqlite() {
    let (case_dir, source) = incremental_fixture("missing-jsonl");
    let other = source.with_file_name("other");
    fs::create_dir(&other).unwrap();
    fs::write(source.join("a.mp4"), b"camera A").unwrap();
    fs::write(other.join("b.mp4"), b"camera B").unwrap();
    let mut options = ScanOptions {
        hash_files: true,
        use_ffprobe: false,
        ..ScanOptions::default()
    };
    for dir in [&source, &other] {
        super::scan_folder(&case_dir, dir, &options, ResumeMode::Auto, None).unwrap();
    }
    let db_rows = || {
        crate::case_db::load_video_ids(&case_dir)
            .unwrap()
            .into_iter()
            .map(|row| (row.id, row.source_path, row.sha256))
            .collect::<Vec<_>>()
    };
    let before = db_rows();
    assert_eq!(before.len(), 2);
    assert!(before.iter().all(|row| row.2.is_some()));
    let hashes = jsonl_hashes(&case_dir);

    let jsonl = case_dir.join("db/videos.jsonl");
    options.hash_files = false;
    for contents in [None, Some(""), Some(" \n\t")] {
        match contents {
            None => fs::remove_file(&jsonl).unwrap(),
            Some(text) => fs::write(&jsonl, text).unwrap(),
        }
        options.incremental = contents.is_some();
        super::scan_folder(&case_dir, &source, &options, ResumeMode::Auto, None).unwrap();
        assert_eq!(db_rows(), before);
        assert_eq!(jsonl_hashes(&case_dir), hashes);
        let index = fs::read_to_string(case_dir.join("db/video_index.json")).unwrap();
        let index: serde_json::Value = serde_json::from_str(&index).unwrap();
        assert_eq!(index["videos"].as_array().unwrap().len(), 2);
    }
    let _ = fs::remove_dir_all(case_dir.parent().unwrap());
}

/// Blocker 1: a lighter rescan (no --hash, with or without --incremental —
/// the workstation's phase 1 on an existing case) must never downgrade a
/// recorded SHA-256 to `hash_status=skipped`, in the JSONL index, the
/// index JSON or case.db.
#[test]
fn lighter_rescan_keeps_recorded_hashes() {
    let (case_dir, source_dir) = incremental_fixture("keephash");
    fs::write(source_dir.join("a.mp4"), b"\0\0\0\x18ftypmp42one").unwrap();
    fs::write(source_dir.join("b.mp4"), b"\0\0\0\x18ftypmp42two").unwrap();
    let hashed = ScanOptions {
        hash_files: true,
        use_ffprobe: false,
        ..ScanOptions::default()
    };
    super::scan_folder(&case_dir, &source_dir, &hashed, ResumeMode::Auto, None).unwrap();
    let before = jsonl_hashes(&case_dir);
    assert_eq!(before.len(), 2);
    assert!(
        before
            .values()
            .all(|(sha, status)| sha.is_some() && status == "complete")
    );

    for incremental in [false, true] {
        super::scan_folder(
            &case_dir,
            &source_dir,
            &ScanOptions {
                hash_files: false,
                use_ffprobe: false,
                incremental,
                ..ScanOptions::default()
            },
            ResumeMode::Auto,
            None,
        )
        .unwrap();
        assert_eq!(
            jsonl_hashes(&case_dir),
            before,
            "incremental={incremental}: lighter pass dropped hashes"
        );
        let index = fs::read_to_string(case_dir.join("db/video_index.json")).unwrap();
        assert!(!index.contains("\"hash_status\":\"skipped\""), "{index}");
        let db_lines = crate::case_db::load_video_record_lines(&case_dir).unwrap();
        assert_eq!(
            hashes_of_lines(db_lines.iter().map(String::as_str)),
            before,
            "incremental={incremental}: case.db lost hashes"
        );
    }

    // A changed file is never credited with its old hash.
    fs::write(source_dir.join("a.mp4"), b"\0\0\0\x18ftypmp42one-changed").unwrap();
    super::scan_folder(
        &case_dir,
        &source_dir,
        &ScanOptions {
            hash_files: false,
            use_ffprobe: false,
            ..ScanOptions::default()
        },
        ResumeMode::Auto,
        None,
    )
    .unwrap();
    let after = jsonl_hashes(&case_dir);
    assert_eq!(after["a.mp4"], (None, "skipped".to_string()));
    assert_eq!(after["b.mp4"], before["b.mp4"]);
    let _ = fs::remove_dir_all(case_dir.parent().unwrap());
}

/// I11: a lighter rescan keeps a recorded hash FAILURE (`error`,
/// `changed-during-hash`) of an unchanged file instead of rewriting it to
/// `skipped`; a later `--hash` pass retries and records the digest.
#[test]
fn lighter_rescan_keeps_recorded_hash_failures() {
    for failure in ["error", "changed-during-hash"] {
        let (case_dir, source_dir) = incremental_fixture(&format!("keepfail-{failure}"));
        fs::write(source_dir.join("a.mp4"), b"\0\0\0\x18ftypmp42one").unwrap();
        fs::write(source_dir.join("b.mp4"), b"\0\0\0\x18ftypmp42two").unwrap();
        let hashed = ScanOptions {
            hash_files: true,
            use_ffprobe: false,
            ..ScanOptions::default()
        };
        super::scan_folder(&case_dir, &source_dir, &hashed, ResumeMode::Auto, None).unwrap();
        // Record a failed hash attempt for a.mp4 (what hash_with_restat
        // writes when the read fails or the file moves mid-hash).
        let jsonl = case_dir.join("db/videos.jsonl");
        let text = fs::read_to_string(&jsonl).unwrap();
        let rewritten = text
            .lines()
            .map(|line| {
                let mut value: serde_json::Value = serde_json::from_str(line).unwrap();
                if value["relative_path"] == "a.mp4" {
                    value["sha256"] = serde_json::Value::Null;
                    value["hash_status"] = serde_json::json!(failure);
                }
                value.to_string()
            })
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&jsonl, format!("{rewritten}\n")).unwrap();

        for incremental in [false, true] {
            super::scan_folder(
                &case_dir,
                &source_dir,
                &ScanOptions {
                    hash_files: false,
                    use_ffprobe: false,
                    incremental,
                    ..ScanOptions::default()
                },
                ResumeMode::Auto,
                None,
            )
            .unwrap();
            let after = jsonl_hashes(&case_dir);
            assert_eq!(
                after["a.mp4"],
                (None, failure.to_string()),
                "incremental={incremental}: lighter pass erased the {failure} record"
            );
            assert_eq!(after["b.mp4"].1, "complete");
        }
        // A real --hash pass retries the failed file.
        super::scan_folder(&case_dir, &source_dir, &hashed, ResumeMode::Auto, None).unwrap();
        let retried = jsonl_hashes(&case_dir);
        assert!(retried["a.mp4"].0.is_some(), "{retried:?}");
        assert_eq!(retried["a.mp4"].1, "complete");
        let _ = fs::remove_dir_all(case_dir.parent().unwrap());
    }
}

/// Blocker 2: cancel the phase-2 `--incremental --hash` pass mid-way,
/// re-run the analysis (phase 1 = `--incremental --no-ffprobe`, a
/// different checkpoint fingerprint), then phase 2 again. The files the
/// cancelled pass already hashed must not be hashed again. The crafted
/// checkpoint carries a sentinel digest no real hash of these files
/// produces, so its survival proves no re-hash happened.
#[test]
fn rerun_after_cancelled_hash_pass_reuses_computed_hashes() {
    let (case_dir, source_dir) = incremental_fixture("resumehash");
    fs::write(source_dir.join("a.mp4"), b"\0\0\0\x18ftypmp42one").unwrap();
    fs::write(source_dir.join("b.mp4"), b"\0\0\0\x18ftypmp42two").unwrap();
    fs::write(source_dir.join("c.mp4"), b"\0\0\0\x18ftypmp42three").unwrap();
    // Exactly the options the workstation passes (phase1_scan_args and
    // run_folder_enrichment with hashing on, ffprobe off).
    let phase1 = ScanOptions {
        hash_files: false,
        use_ffprobe: false,
        incremental: true,
        ..ScanOptions::default()
    };
    let phase2 = ScanOptions {
        hash_files: true,
        ..phase1.clone()
    };
    super::scan_folder(&case_dir, &source_dir, &phase1, ResumeMode::Auto, None).unwrap();

    // The cancelled phase 2 checkpointed a.mp4 and b.mp4 before the kill.
    let sentinel = "f".repeat(64);
    let lines: Vec<String> = fs::read_to_string(case_dir.join("db/videos.jsonl"))
        .unwrap()
        .lines()
        .filter(|line| line.contains("a.mp4") || line.contains("b.mp4"))
        .map(|line| {
            let mut value: serde_json::Value = serde_json::from_str(line).unwrap();
            value["sha256"] = serde_json::Value::String(sentinel.clone());
            value["hash_status"] = serde_json::Value::String("complete".into());
            value.to_string()
        })
        .collect();
    assert_eq!(lines.len(), 2);
    leave_checkpoint(&case_dir, &source_dir, &phase2, &lines);

    // Re-analysis: phase 1 first (its fingerprint resets the checkpoint)...
    super::scan_folder(&case_dir, &source_dir, &phase1, ResumeMode::Auto, None).unwrap();
    let mid = jsonl_hashes(&case_dir);
    assert_eq!(mid["a.mp4"].0.as_deref(), Some(sentinel.as_str()));
    assert_eq!(mid["b.mp4"].0.as_deref(), Some(sentinel.as_str()));
    assert_eq!(mid["c.mp4"].0, None);

    // ...then phase 2 hashes only the file the cancelled run never reached.
    let rerun =
        super::scan_folder(&case_dir, &source_dir, &phase2, ResumeMode::Auto, None).unwrap();
    assert_eq!(rerun.unchanged_files, 2, "a/b reused, not re-hashed");
    assert_eq!(rerun.video_count, 1, "only c.mp4 processed");
    let done = jsonl_hashes(&case_dir);
    assert_eq!(done["a.mp4"].0.as_deref(), Some(sentinel.as_str()));
    assert_eq!(done["b.mp4"].0.as_deref(), Some(sentinel.as_str()));
    let c_sha = done["c.mp4"].0.clone().expect("c.mp4 hashed");
    assert_ne!(c_sha, sentinel);
    let _ = fs::remove_dir_all(case_dir.parent().unwrap());
}

/// A file name that is not valid Unicode and renders as `\u{FFFD}.mp4`
/// through `to_string_lossy` — raw byte `tag` on unix, an unpaired
/// surrogate on Windows/NTFS.
fn non_unicode_name(tag: u8) -> std::ffi::OsString {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        std::ffi::OsString::from_vec(vec![tag, b'.', b'm', b'p', b'4'])
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        std::ffi::OsString::from_wide(&[
            0xD800 + u16::from(tag),
            u16::from(b'.'),
            u16::from(b'm'),
            u16::from(b'p'),
            u16::from(b'4'),
        ])
    }
}

/// E1: two non-Unicode names that both render as `\u{FFFD}.mp4` used to
/// share one id and one record (the second file's facts silently replaced
/// the first's) and the stored path did not exist, so the next rescan
/// marked it stale. Each now gets its own id, row, and lossless
/// `source_path_raw_hex`; ids stay stable across rescans; UTF-8 records
/// are unchanged.
#[test]
fn non_unicode_names_keep_distinct_ids_and_records() {
    let (case_dir, source_dir) = incremental_fixture("nonunicode");
    let first_name = source_dir.join(non_unicode_name(0xff));
    let second_name = source_dir.join(non_unicode_name(0xfe));
    if fs::write(&first_name, b"\0\0\0\x18ftypmp42one").is_err()
        || fs::write(&second_name, b"\0\0\0\x18ftypmp42two!").is_err()
    {
        // e.g. macOS APFS refuses non-UTF-8 names outright.
        eprintln!("skipping: filesystem refuses non-Unicode file names");
        let _ = fs::remove_dir_all(case_dir.parent().unwrap());
        return;
    }
    fs::write(source_dir.join("plain.mp4"), b"\0\0\0\x18ftypmp42plain").unwrap();
    let options = ScanOptions {
        hash_files: true,
        use_ffprobe: false,
        ..ScanOptions::default()
    };
    let first =
        super::scan_folder(&case_dir, &source_dir, &options, ResumeMode::Auto, None).unwrap();
    assert_eq!(first.video_count, 3);
    assert!(
        first
            .warnings
            .iter()
            .any(|w| w.starts_with("non-unicode-name-collision")),
        "{:?}",
        first.warnings
    );

    let rows = |case_dir: &Path| -> Vec<serde_json::Value> {
        fs::read_to_string(case_dir.join("db/videos.jsonl"))
            .unwrap()
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    };
    let before = rows(&case_dir);
    assert_eq!(before.len(), 3, "one row per file: {before:?}");
    let ids: std::collections::HashSet<&str> = before
        .iter()
        .map(|row| row["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids.len(), 3, "distinct ids: {before:?}");
    let raw: Vec<&serde_json::Value> = before
        .iter()
        .filter(|row| row.get("source_path_raw_hex").is_some())
        .collect();
    assert_eq!(raw.len(), 2, "{before:?}");
    // Distinct contents → distinct hashes: neither record was overwritten.
    assert_ne!(raw[0]["sha256"], raw[1]["sha256"]);
    let plain = before
        .iter()
        .find(|row| row["relative_path"] == "plain.mp4")
        .unwrap();
    assert!(plain.get("source_path_raw_hex").is_none());

    // The stored raw path round-trips to the real OS path.
    for row in &raw {
        let record: VideoRecord = serde_json::from_value((*row).clone()).unwrap();
        assert!(record.source_path.is_file(), "{:?}", record.source_path);
    }

    // Full and incremental rescans: same ids, nothing marked stale.
    super::scan_folder(&case_dir, &source_dir, &options, ResumeMode::Auto, None).unwrap();
    let again = rows(&case_dir);
    let id_of = |rows: &[serde_json::Value], raw_hex: &serde_json::Value| -> String {
        rows.iter()
            .find(|row| row.get("source_path_raw_hex") == Some(raw_hex))
            .map(|row| row["id"].as_str().unwrap().to_string())
            .unwrap()
    };
    for row in &raw {
        let hex = &row["source_path_raw_hex"];
        assert_eq!(id_of(&again, hex), row["id"].as_str().unwrap());
    }
    assert!(
        again.iter().all(|row| row.get("index_status").is_none()),
        "{again:?}"
    );
    let incremental = super::scan_folder(
        &case_dir,
        &source_dir,
        &ScanOptions {
            incremental: true,
            ..options.clone()
        },
        ResumeMode::Auto,
        None,
    )
    .unwrap();
    assert_eq!(incremental.unchanged_files, 3);
    assert_eq!(rows(&case_dir).len(), 3);
    let _ = fs::remove_dir_all(case_dir.parent().unwrap());
}

/// E2: a record marked stale while its drive was disconnected keeps its
/// recorded SHA-256 when the unchanged file comes back and a lighter
/// (no `--hash`) rescan runs — the old code skipped flagged records as
/// fact donors and rewrote the hash to `skipped`.
#[test]
fn stale_record_donates_hash_when_file_returns_unchanged() {
    let (case_dir, source_dir) = incremental_fixture("stalereturn");
    let file = source_dir.join("a.mp4");
    fs::write(&file, b"\0\0\0\x18ftypmp42one").unwrap();
    fs::write(source_dir.join("b.mp4"), b"\0\0\0\x18ftypmp42two").unwrap();
    let hashed = ScanOptions {
        hash_files: true,
        use_ffprobe: false,
        ..ScanOptions::default()
    };
    super::scan_folder(&case_dir, &source_dir, &hashed, ResumeMode::Auto, None).unwrap();
    let recorded = jsonl_hashes(&case_dir)["a.mp4"].clone();
    assert!(recorded.0.is_some());

    // "Unplug": the file is gone during a rescan → marked stale.
    let parked = case_dir.parent().unwrap().join("parked.mp4");
    fs::rename(&file, &parked).unwrap();
    let lighter = ScanOptions {
        hash_files: false,
        use_ffprobe: false,
        ..ScanOptions::default()
    };
    super::scan_folder(&case_dir, &source_dir, &lighter, ResumeMode::Auto, None).unwrap();
    let text = fs::read_to_string(case_dir.join("db/videos.jsonl")).unwrap();
    assert!(text.contains("\"index_status\":\"stale\""), "{text}");

    // "Replug": same bytes, same mtime (rename keeps it).
    fs::rename(&parked, &file).unwrap();
    for incremental in [false, true] {
        super::scan_folder(
            &case_dir,
            &source_dir,
            &ScanOptions {
                incremental,
                ..lighter.clone()
            },
            ResumeMode::Auto,
            None,
        )
        .unwrap();
        assert_eq!(
            jsonl_hashes(&case_dir)["a.mp4"],
            recorded,
            "incremental={incremental}: stale record's hash was dropped"
        );
    }
    let text = fs::read_to_string(case_dir.join("db/videos.jsonl")).unwrap();
    assert!(!text.contains("\"index_status\""), "marker cleared: {text}");
    let _ = fs::remove_dir_all(case_dir.parent().unwrap());
}

#[test]
fn redo_replacement() {
    for incremental in [false, true] {
        let (case, source) = incremental_fixture(if incremental {
            "same-second"
        } else {
            "version"
        });
        let path = source.join("a.mp4");
        let mut opts = ScanOptions {
            hash_files: true,
            use_ffprobe: false,
            ..Default::default()
        };
        let mut seen = vec![];
        for (n, data) in [(100, b"AB"), (900, b"AC")] {
            fs::write(&path, data).unwrap();
            fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_millis(10000 + n))
                .unwrap();
            super::scan_folder(&case, &source, &opts, ResumeMode::Auto, None).unwrap();
            seen.push(read_jsonl_ids_with_hash(&case)[0].0.clone());
            opts.incremental = incremental;
        }
        assert!(
            fs::read_to_string(case.join("db/videos.jsonl"))
                .unwrap()
                .contains(&crate::sha256::digest_bytes(b"AC"))
        );
        assert_ne!(seen[0], seen[1]);
        fs::remove_dir_all(case.parent().unwrap()).unwrap();
    }
}

#[test]
fn redo_audio_probe() {
    let mut probe = crate::model::ProbeSummary::skipped();
    probe.ok = true;
    probe.audio_codec = Some("aac".into());
    assert_ne!(
        super::classify_confidence("wav", &probe),
        "ffprobe-confirmed"
    );
}

#[test]
fn redo_short_search() {
    let (case, source) = incremental_fixture("short-fts");
    fs::write(source.join("전방영상.mp4"), b"AB").unwrap();
    super::scan_folder(
        &case,
        &source,
        &ScanOptions {
            use_ffprobe: false,
            ..Default::default()
        },
        ResumeMode::Auto,
        None,
    )
    .unwrap();
    assert!(
        crate::case_db::fts_search_video_ids(&case, "전방")
            .unwrap()
            .is_none()
    );
    std::fs::remove_dir_all(case.parent().unwrap()).unwrap();
}

#[test]
fn old_probe_survives_light_rescan_and_replacement_keeps_history() {
    let (case, source) = incremental_fixture("old-probe");
    let path = source.join("a.mp4");
    fs::write(&path, b"AB").unwrap();
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(100))
        .unwrap();
    let opts = ScanOptions {
        hash_files: true,
        use_ffprobe: false,
        ..Default::default()
    };
    let scan = || super::scan_folder(&case, &source, &opts, ResumeMode::Auto, None).unwrap();
    let id = scan().records[0].id.clone();
    let index = case.join("db/videos.jsonl");
    let read =
        || serde_json::from_str::<serde_json::Value>(&fs::read_to_string(&index).unwrap()).unwrap();
    let mut old = read();
    old.as_object_mut().unwrap().remove("modified_nanos");
    old["duration_seconds"] = 12.5.into();
    old["video_codec"] = "h264".into();
    old["format_name"] = "mp4".into();
    old["ffprobe_ok"] = true.into();
    old["ffprobe_error"] = serde_json::Value::Null;
    fs::write(&index, old.to_string()).unwrap();
    for _ in 0..2 {
        let r = &scan().records[0];
        assert_eq!(r.id, id);
        assert_eq!(r.probe.duration_seconds, Some(12.5));
        assert_eq!(r.confidence, "ffprobe-confirmed");
    }
    fs::write(&path, b"AC").unwrap();
    assert_ne!(scan().records[0].id, id);
    scan();
    let current = read();
    assert_eq!(current["previous_versions"][0]["id"], id);
    assert_eq!(current["previous_versions"][0]["video_codec"], "h264");
    assert!(current["video_codec"].is_null());
    fs::remove_dir_all(case.parent().unwrap()).unwrap();
}

#[test]
fn interrupted_replacement_keeps_history_and_marks_on_resume_or_rescan() {
    use crate::case_db::{self, RangeSpan, ReviewMarkRow};

    for mode in [ResumeMode::Auto, ResumeMode::Disabled] {
        let (case, source) = incremental_fixture("interrupted-replacement");
        let path = source.join("cam.mp4");
        let opts = ScanOptions {
            hash_files: true,
            use_ffprobe: false,
            ..Default::default()
        };
        let scan = |mode| super::scan_folder(&case, &source, &opts, mode, None);
        let index = case.join("db/videos.jsonl");
        let read = || {
            serde_json::from_str::<serde_json::Value>(&fs::read_to_string(&index).unwrap()).unwrap()
        };
        fs::write(&path, b"red!").unwrap();
        scan(ResumeMode::Auto).unwrap();
        let old = read();
        let marks = [ReviewMarkRow {
            record_id: old["id"].as_str().unwrap().into(),
            status: "important".into(),
            marked_unix: 1_700_000_000,
            note: Some("red car".into()),
            range: Some(RangeSpan {
                start: Some(0.2),
                end: Some(1.2),
                clock: None,
            }),
            ..Default::default()
        }];
        case_db::upsert_review_marks(&case, &marks).unwrap();
        fs::write(&path, b"blue").unwrap();
        crate::util::FAIL_ATOMIC_WRITE.with(|fail| {
            fail.replace(Some(case.join("db/video_paths.tsv")));
            let err = scan(ResumeMode::Auto).unwrap_err();
            fail.replace(None);
            assert!(err.contains("failed to write video path index"), "{err}");
        });

        let pending = read();
        assert_ne!(pending["id"], old["id"]);
        assert_eq!(
            case_db::load_video_ids(&case).unwrap()[0].id,
            marks[0].record_id
        );
        let result = scan(mode).unwrap();
        assert_eq!(
            result.resumed_from_checkpoint,
            usize::from(matches!(mode, ResumeMode::Auto))
        );
        let current = read();
        assert_eq!(current["id"], pending["id"]);
        assert_eq!(current["sha256"], crate::sha256::digest_bytes(b"blue"));
        assert_eq!(current["previous_versions"], serde_json::json!([old]));
        assert_eq!(
            case_db::load_video_record_lines(&case).unwrap(),
            [current.to_string()]
        );
        assert_eq!(case_db::load_review_marks(&case).unwrap(), marks);
        assert!(!case.join("db/scan-progress.jsonl").exists());
        fs::remove_dir_all(case.parent().unwrap()).unwrap();
    }
}

/// The path of an interrupted scan can hold another recording when it is
/// resumed, down to the same size and mtime.
#[test]
fn resume_reads_a_replaced_file_again() {
    let at = |path: &Path, bytes: &[u8], secs| {
        fs::write(path, bytes).unwrap();
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs))
            .unwrap();
    };
    let interrupt = |case: &Path, scan: &dyn Fn() -> Result<ScanResult, String>| {
        let blocked = case.join("db/scan_runs");
        fs::write(&blocked, b"blocked").unwrap();
        assert!(scan().unwrap_err().contains("scan run snapshot"));
        fs::remove_file(blocked).unwrap();
    };
    for hash_files in [true, false] {
        let (case, source) = incremental_fixture("resume-replaced");
        let (path, kept) = (source.join("a.mp4"), source.join("b.mp4"));
        let options = ScanOptions {
            hash_files,
            use_ffprobe: false,
            ..Default::default()
        };
        let scan = || super::scan_folder(&case, &source, &options, ResumeMode::Auto, None);
        at(&path, b"blue", 100);
        at(&kept, b"kept", 100);
        interrupt(&case, &scan);
        // Moved into place, which leaves the bytes and times of the other
        // file as they are on every platform.
        let other = source.join("red.tmp");
        at(&other, b"red!", 100);
        fs::rename(&other, &path).unwrap();
        let result = scan().unwrap();
        assert_eq!(result.resumed_from_checkpoint, 1, "only the untouched file");
        assert!(result.warnings.iter().any(|w| w.contains("read again")));
        if hash_files {
            assert_eq!(
                result.records[0].sha256.as_deref(),
                Some(crate::sha256::digest_bytes(b"red!").as_str())
            );
        }
        fs::remove_dir_all(case.parent().unwrap()).unwrap();
    }

    // Unhashed, with another recording of the path indexed in between.
    let (case, source) = incremental_fixture("resume-other-indexed");
    let path = source.join("a.mp4");
    let options = ScanOptions {
        use_ffprobe: false,
        ..Default::default()
    };
    let scan = || super::scan_folder(&case, &source, &options, ResumeMode::Auto, None);
    at(&path, b"blue", 101);
    interrupt(&case, &scan);
    let line = fs::read_to_string(case.join("db/scan-progress.jsonl")).unwrap();
    let mut other: VideoRecord = serde_json::from_str(line.lines().last().unwrap()).unwrap();
    other.modified_unix = Some(100);
    fs::write(case.join("db/videos.jsonl"), other.to_json()).unwrap();
    let result = scan().unwrap();
    assert_eq!(result.resumed_from_checkpoint, 0);
    assert_ne!(result.records[0].id, other.id, "its marks stay with it");
    fs::remove_dir_all(case.parent().unwrap()).unwrap();
}

fn windows_record(id: &str, path: &str, sha: &str) -> VideoRecord {
    VideoRecord {
        id: id.into(),
        source_path: path.into(),
        relative_path: "a.mp4".into(),
        extension: "mp4".into(),
        size_bytes: 4,
        modified_unix: Some(1),
        modified_nanos: Some(0),
        sha256: Some(sha.into()),
        hash_status: "complete".into(),
        probe: ProbeSummary::skipped(),
        confidence: "extension-candidate".into(),
        source_profile: SourceProfile::generic_media("test"),
    }
}

/// Folders can tell letter case apart, so such paths stay two records, but
/// not without a word.
#[test]
fn windows_paths_differing_only_in_case_are_kept_and_named() {
    let (case, source) = incremental_fixture("letter-case");
    let scan = |rows: [&str; 2]| {
        let rows = [
            windows_record("vid_000001", rows[0], "aa").to_json(),
            windows_record("vid_000002", rows[1], "bb").to_json(),
        ];
        fs::write(case.join("db/videos.jsonl"), rows.join("\n")).unwrap();
        let _ = fs::remove_file(case.join("db/case.db"));
        let result =
            super::scan_folder(&case, &source, &Default::default(), ResumeMode::Auto, None)
                .unwrap();
        assert_eq!(super::load_existing_record_lines(&case).unwrap().len(), 2);
        result.warnings
    };
    let warned = scan([r"C:\CARD\A.MP4", r"c:/card/a.mp4"]);
    assert_eq!(warned.len(), 1, "{warned:?}");
    assert!(warned[0].contains("vid_000001") && warned[0].contains("vid_000002"));
    assert!(scan([r"C:\CARD\A.MP4", r"D:\CARD\A.MP4"]).is_empty());
    assert!(scan(["/CARD/A.MP4", "/card/a.mp4"]).is_empty());
    fs::remove_dir_all(case.parent().unwrap()).unwrap();
}

/// A replaced file whose old row spelled the drive differently: the old
/// version is history in every store, also when SQLite was not reached.
#[test]
fn a_new_version_retires_the_row_of_another_spelling() {
    let (case, source) = incremental_fixture("respelled");
    let publish = |record: VideoRecord, scanned_unix| {
        let result = ScanResult {
            source_path: source.clone(),
            scanned_unix,
            video_count: 1,
            total_bytes: 4,
            unchanged_files: 0,
            resumed_from_checkpoint: 0,
            warnings: Vec::new(),
            options: ScanOptions::default(),
            records: vec![record],
        };
        super::write_scan_outputs(&case, &result).unwrap();
    };
    publish(windows_record("vid_000001", "c:/cam/a.mp4", "aa"), 1);
    let database = case.join("db/case.db");
    let before = fs::read(&database).unwrap();
    publish(windows_record("vid_000002", r"C:\cam\a.mp4", "bb"), 2);
    let ids = || {
        let stored = crate::case_db::load_video_ids(&case).unwrap();
        stored.into_iter().map(|row| row.id).collect::<Vec<_>>()
    };
    assert_eq!(ids(), ["vid_000002"]);
    fs::write(&database, before).unwrap();
    assert_eq!(ids(), ["vid_000001"]);
    for _ in 0..2 {
        super::scan_folder(&case, &source, &Default::default(), ResumeMode::Auto, None).unwrap();
        assert_eq!(ids(), ["vid_000002"]);
    }
    let rows = super::load_existing_record_lines(&case).unwrap();
    let row: serde_json::Value = serde_json::from_str(&rows[0].json_line).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(row["previous_versions"][0]["id"], "vid_000001");
    fs::remove_dir_all(case.parent().unwrap()).unwrap();
}

/// Of two ids an older version gave one path, a scan updates the one whose
/// recording is there, and neither when that is not one.
#[test]
fn a_file_stored_under_two_ids_keeps_the_matching_one() {
    let (case, source) = incremental_fixture("two-ids");
    let file = source.join("a.mp4");
    fs::write(&file, b"blue").unwrap();
    let metadata = fs::metadata(&file).unwrap();
    let blue = crate::sha256::digest_bytes(b"blue");
    let modified = super::modified_unix(&metadata);
    let line = |id: &str, sha: Option<&str>, modified_unix| {
        super::IndexedRecordLine::from_record(&VideoRecord {
            sha256: sha.map(str::to_string),
            modified_unix,
            modified_nanos: None,
            ..windows_record(id, r"C:\cam\a.mp4", "")
        })
    };
    let found = |first, second| {
        super::matching_record(&[first, second], &file, &metadata).map(|line| line.id.clone())
    };
    let hashed = |id, sha: &str| line(id, Some(sha), modified);
    assert_eq!(
        found(hashed("1", "aa"), hashed("2", &blue)).as_deref(),
        Some("2")
    );
    assert_eq!(found(hashed("1", &blue), hashed("2", &blue)), None);
    assert_eq!(found(hashed("1", "aa"), hashed("2", "bb")), None);
    assert_eq!(
        found(line("1", None, modified), hashed("2", "bb")).as_deref(),
        Some("1")
    );
    assert_eq!(
        found(line("1", None, modified), line("2", None, Some(1))).as_deref(),
        Some("1")
    );

    // Published, the other record and both spellings stay.
    let result = |records| ScanResult {
        source_path: source.clone(),
        scanned_unix: 5,
        video_count: 1,
        total_bytes: 4,
        unchanged_files: 0,
        resumed_from_checkpoint: 0,
        warnings: Vec::new(),
        options: ScanOptions::default(),
        records,
    };
    let red = windows_record("vid_000001", r"C:\cam\a.mp4", "aa");
    let other = windows_record("vid_000002", "C:/cam/a.mp4", "bb");
    let index = case.join("db/videos.jsonl");
    fs::write(&index, format!("{}\n{}\n", red.to_json(), other.to_json())).unwrap();
    let updated = VideoRecord {
        modified_unix: Some(9),
        ..other
    };
    super::write_scan_outputs(&case, &result(vec![updated])).unwrap();
    let rows = super::load_existing_record_lines(&case).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].record.sha256.as_deref(), Some("aa"));
    assert_eq!(rows[1].record.modified_unix, Some(9));
    assert_eq!(rows[1].source_path, "C:/cam/a.mp4");
    super::load_existing_video_ids(&case).unwrap();

    // Only Windows can scan a file such records name.
    if cfg!(windows) {
        let path = crate::util::canonicalize_display(&file).unwrap();
        let plain = path.to_string_lossy().to_string();
        let slashes = plain.replace('\\', "/");
        for (first, expected) in [("aa", 1), (blue.as_str(), 0)] {
            let rows = [
                windows_record("vid_000001", &plain, first).to_json(),
                windows_record("vid_000002", &slashes, &blue).to_json(),
            ];
            fs::write(&index, rows.join("\n")).unwrap();
            let _ = fs::remove_file(case.join("db/case.db"));
            for mode in [ResumeMode::Auto, ResumeMode::Disabled] {
                let scanned = super::scan_folder(
                    &case,
                    &source,
                    &ScanOptions {
                        hash_files: true,
                        use_ffprobe: false,
                        ..Default::default()
                    },
                    mode,
                    None,
                )
                .unwrap();
                assert_eq!(scanned.records.len(), expected, "{:?}", scanned.warnings);
                assert!(scanned.records.iter().all(|r| r.id == "vid_000002"));
                assert_eq!(super::load_existing_record_lines(&case).unwrap().len(), 2);
            }
        }
    }
    fs::remove_dir_all(case.parent().unwrap()).unwrap();
}
