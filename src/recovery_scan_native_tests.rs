//! The built-in FAT32 / exFAT backend of the deleted-video scan over the
//! synthetic fixtures of `fatfs::tests`: what the Sleuth Kit path finds
//! without Sleuth Kit (nothing), what the native path finds, and that each
//! candidate reads out byte-exact without any tool.

use super::*;
use crate::fatfs::tests::{
    FIXTURE_TIME, FIXTURE_TIME_EXFAT, Fat32Builder, exfat_scenario, fat32_scenario, mp4_bytes,
    sha256_hex,
};

/// A case folder holding `image` as its forensic image: with an inspection
/// summary naming it (the shape inspect-image writes) or only as a
/// registered evidence source (inspect-image registers the source before
/// Sleuth Kit runs, so a machine without it leaves exactly this).
fn case_with_image(name: &str, image: &[u8], partition_offset: u64, inspected: bool) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ft-fat-native-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("db/filesystem")).unwrap();
    fs::create_dir_all(dir.join("evidence/logs")).unwrap();
    let image_path = dir.join("card.img");
    fs::write(&image_path, image).unwrap();
    if inspected {
        let canonical = crate::util::canonicalize_display(&image_path).unwrap();
        fs::write(
            dir.join("db/filesystem/tsk-inspection-1.json"),
            format!(
                "{{\"image_path\":\"{}\",\"partition_offset\":{partition_offset}}}",
                json_escape(&canonical.to_string_lossy())
            ),
        )
        .unwrap();
    } else {
        crate::case_db::register_evidence_source(
            &dir,
            &crate::case_db::EvidenceSourceInput {
                kind: "forensic-image".to_string(),
                path: image_path.clone(),
                source_id: None,
                write_protect: None,
                acquisition_tool: None,
                evidence_hash: None,
                notes: None,
                metadata_json: None,
            },
        )
        .unwrap();
    }
    dir
}

fn candidate<'a>(rows: &'a [RecoveryCandidate], name: &str) -> &'a RecoveryCandidate {
    rows.iter()
        .find(|row| row.name == name)
        .unwrap_or_else(|| panic!("{name} missing from {rows:?}"))
}

/// Reads a candidate out the way playback does and returns its bytes.
fn read_out(case: &Path, row: &RecoveryCandidate) -> Result<Vec<u8>, String> {
    let target = case.join(&row.preview_path);
    assert!(
        ensure_candidate(case, &target)?,
        "{} is a candidate of the newest scan",
        row.preview_path
    );
    fs::read(&target).map_err(|err| err.to_string())
}

fn audit_events(case: &Path) -> Vec<serde_json::Value> {
    fs::read_to_string(case.join("evidence/logs/tsk-audit.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

#[test]
fn baseline_without_sleuth_kit_finds_no_deleted_entry_and_the_native_reader_finds_them_all() {
    let scenario = fat32_scenario();
    let case = case_with_image("baseline", &scenario.image, 0, true);
    // 075a8da: every deleted-file fact came from fls/istat text. Without
    // Sleuth Kit that path refuses (no fsstat) or, with the tools but no
    // fls listing, grades nothing.
    let before = scan_deleted_with(&case, None, Backend::SleuthKit)
        .map(|summary| summary.deleted_entries)
        .unwrap_or(0);
    assert_eq!(before, 0);
    assert!(
        latest_candidates(&case)
            .iter()
            .all(|row| row.source != "deleted-entry")
    );

    let after = scan_deleted_with(&case, None, Backend::Native).unwrap();
    assert_eq!(after.backend, "fat-native");
    assert_eq!(
        (
            after.deleted_entries,
            after.intact,
            after.partial,
            after.overwritten
        ),
        (3, 2, 0, 1)
    );
    assert!(
        after
            .warnings
            .iter()
            .any(|warning| warning.contains("Sleuth Kit 없이")),
        "{:?}",
        after.warnings
    );
    let rows = latest_candidates(&case);
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert!(rows.iter().all(|row| {
        row.source == SOURCE_FAT_ENTRY && row.kind == ROW_KIND && row.id.starts_with("fat:")
    }));
    assert!(
        !rows
            .iter()
            .any(|row| row.name == "LIVE_VIDEO.MP4" || row.name == "notes.txt")
    );

    let contiguous = candidate(&rows, "DELETED_CONTIG.MP4");
    assert_eq!(contiguous.grade, "intact");
    assert_eq!(contiguous.size_bytes, scenario.contiguous.len() as u64);
    assert!(contiguous.size_exact && contiguous.header_ok == Some(true));
    assert_eq!(
        contiguous
            .times
            .as_ref()
            .and_then(|times| times.modified.as_deref()),
        Some(FIXTURE_TIME)
    );
    assert!(
        contiguous
            .note
            .contains("가정한 데이터 영역을 현재 다른 파일이 쓰고 있지 않습니다")
            && contiguous.note.contains("시간대 정보 없음")
            && contiguous.note.contains("연속 저장을 가정"),
        "{}",
        contiguous.note
    );
    assert_eq!(
        sha256_hex(&read_out(&case, contiguous).unwrap()),
        sha256_hex(&scenario.contiguous)
    );

    let nested = candidate(&rows, "IN_DELETED_DIR.MP4");
    assert_eq!(
        nested.card_path.as_deref(),
        Some("EVENT/IN_DELETED_DIR.MP4")
    );
    assert_eq!(
        nested.preview_path,
        format!(
            "artifacts/Recovery/Filesystem/{}_IN_DELETED_DIR.MP4",
            nested.id.replace(':', "")
        )
    );
    assert_eq!(
        sha256_hex(&read_out(&case, nested).unwrap()),
        sha256_hex(&scenario.nested)
    );

    let reused = candidate(&rows, "REUSED_FIRST.MP4");
    assert_eq!(reused.grade, "overwritten");
    assert_eq!((reused.total_units, reused.overwritten_units), (4, 4));
    assert!(
        reused
            .note
            .contains("전체를 현재 다른 파일이 쓰고 있습니다"),
        "{}",
        reused.note
    );
    assert!(reused.byte_runs.is_empty());
    let err = read_out(&case, reused).unwrap_err();
    assert!(err.contains("읽을 수 있는 데이터 영역이 없습니다"), "{err}");

    let events = audit_events(&case);
    let scan_event = events
        .iter()
        .find(|event| event["event"] == "recovery-scan" && event["backend"] == "fat-native")
        .expect("the native scan logs a recovery-scan event");
    assert_eq!(scan_event["deleted_entries"], 3);
    assert_eq!(scan_event["filesystem"], "FAT32");
    let reads: Vec<_> = events
        .iter()
        .filter(|event| event["event"] == "recover-fat-entry")
        .collect();
    assert_eq!(reads.len(), 2);
    assert_eq!(reads[0]["sha256"].as_str().unwrap().len(), 64);
    assert_eq!(reads[0]["validation_status"], "candidate-unvalidated");
    let _ = fs::remove_dir_all(&case);
}

#[test]
fn exfat_candidates_keep_exact_extents_and_the_recorder_offset() {
    let scenario = exfat_scenario();
    let case = case_with_image("exfat", &scenario.image, 0, true);
    let summary = scan_deleted_with(&case, None, Backend::Native).unwrap();
    assert_eq!(
        (
            summary.deleted_entries,
            summary.intact,
            summary.partial,
            summary.overwritten
        ),
        (3, 2, 1, 0)
    );
    let rows = latest_candidates(&case);
    let reused = candidate(&rows, "REUSED_FIRST.MP4");
    assert_eq!(reused.grade, "partial");
    assert_eq!((reused.total_units, reused.overwritten_units), (4, 1));
    assert!(
        reused.note.contains("NoFatChain")
            && reused.note.contains("1/4 클러스터")
            && reused.note.contains("건너뛰었습니다"),
        "{}",
        reused.note
    );
    assert_eq!(
        read_out(&case, reused).unwrap(),
        scenario.reused[scenario.cluster_bytes..]
    );
    let contiguous = candidate(&rows, "DELETED_CONTIG.MP4");
    assert_eq!(
        contiguous
            .times
            .as_ref()
            .and_then(|times| times.created.as_deref()),
        Some(FIXTURE_TIME_EXFAT)
    );
    assert_eq!(
        sha256_hex(&read_out(&case, contiguous).unwrap()),
        sha256_hex(&scenario.contiguous)
    );
    // The rows survive the JSONL round trip with their byte runs and times.
    let text = latest_candidates_jsonl(&case);
    assert!(
        text.contains("\"byte_runs\":[[") && text.contains("\"times\":{"),
        "{text}"
    );
    let _ = fs::remove_dir_all(&case);
}

#[test]
fn without_an_inspection_the_registered_image_and_its_partition_table_are_used() {
    let scenario = fat32_scenario();
    // MBR naming the volume at sector 2048.
    let mut image = vec![0u8; 2048 * 512];
    image[0x1BE] = 0x80;
    image[0x1BE + 4] = 0x0C;
    image[0x1BE + 8..0x1BE + 12].copy_from_slice(&2048u32.to_le_bytes());
    image[0x1BE + 12..0x1BE + 16]
        .copy_from_slice(&((scenario.image.len() / 512) as u32).to_le_bytes());
    image[510] = 0x55;
    image[511] = 0xAA;
    image.extend_from_slice(&scenario.image);
    let case = case_with_image("mbr", &image, 0, false);
    let summary = scan_deleted_with(&case, None, Backend::Native).unwrap();
    assert_eq!(summary.deleted_entries, 3);
    let rows = latest_candidates(&case);
    assert!(rows.iter().all(|row| row.partition_offset == 2048));
    let nested = candidate(&rows, "IN_DELETED_DIR.MP4");
    assert!(nested.image_offset >= 2048 * 512);
    assert_eq!(
        sha256_hex(&read_out(&case, nested).unwrap()),
        sha256_hex(&scenario.nested)
    );
    let _ = fs::remove_dir_all(&case);
}

#[test]
fn e01_and_non_fat_images_are_refused_with_the_reason() {
    let mut e01 = b"EVF\x09\x0d\x0a\xff\x00".to_vec();
    e01.resize(4096, 0);
    let case = case_with_image("e01", &e01, 0, true);
    let err = scan_deleted_with(&case, None, Backend::Native).unwrap_err();
    assert!(err.contains("E01"), "{err}");
    let _ = fs::remove_dir_all(&case);

    let case = case_with_image("ntfs", &mp4_bytes(99, 8192), 0, true);
    let err = scan_deleted_with(&case, None, Backend::Native).unwrap_err();
    assert!(
        err.contains("no FAT32 or exFAT boot sector") && err.contains("Sleuth Kit"),
        "{err}"
    );
    let _ = fs::remove_dir_all(&case);

    let dir = std::env::temp_dir().join(format!("ft-fat-native-empty-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("db")).unwrap();
    let err = scan_deleted_with(&dir, None, Backend::Native).unwrap_err();
    assert!(
        err.contains("no filesystem inspection and no registered forensic image"),
        "{err}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn directory_remnants_in_free_space_are_rows_with_an_unknown_path() {
    let mut fs_image = Fat32Builder::new(1, 200);
    let (lost, _) = fs_image.mkdir(2, "REC");
    let a = mp4_bytes(21, 1000);
    let b = mp4_bytes(22, 1500);
    fs_image.add_file(lost, "A.MP4", &a);
    fs_image.add_file(lost, "B.MP4", &b);
    fs_image.clear_dir(2);
    for entry in fs_image.fat_mut().iter_mut().skip(3) {
        *entry = 0;
    }
    let case = case_with_image("orphan", &fs_image.build(), 0, true);
    let summary = scan_deleted_with(&case, None, Backend::Native).unwrap();
    assert_eq!((summary.deleted_entries, summary.intact), (2, 2));
    let rows = latest_candidates(&case);
    let found = candidate(&rows, "B.MP4");
    assert_eq!(
        found.card_path.as_deref(),
        Some(format!("[분리된 폴더 #{lost}]/B.MP4").as_str())
    );
    assert!(
        found.note.contains("원래 경로는 알 수 없습니다"),
        "{}",
        found.note
    );
    assert_eq!(read_out(&case, found).unwrap(), b);
    let _ = fs::remove_dir_all(&case);
}
