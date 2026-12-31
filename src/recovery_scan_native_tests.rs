//! The built-in FAT32 / exFAT backend of the deleted-video scan over the
//! synthetic fixtures of `fatfs::tests`: what the Sleuth Kit path finds
//! without Sleuth Kit (nothing), what the native path finds, and that each
//! candidate reads out byte-exact without any tool.

use super::*;
use crate::fatfs::tests::{
    ExfatBuilder, FIXTURE_TIME, FIXTURE_TIME_EXFAT, Fat32Builder, exfat_scenario, fat32_scenario,
    mp4_bytes, sha256_hex,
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
    assert!(nested.image_offset.unwrap() >= 2048 * 512);
    assert_eq!(
        sha256_hex(&read_out(&case, nested).unwrap()),
        sha256_hex(&scenario.nested)
    );
    let _ = fs::remove_dir_all(&case);
}

#[test]
fn damaged_e01_and_non_fat_images_are_refused_with_the_reason() {
    let mut e01 = b"EVF\x09\x0d\x0a\xff\x00".to_vec();
    e01.resize(4096, 0);
    let case = case_with_image("e01", &e01, 0, true);
    let err = scan_deleted_with(&case, None, Backend::Native).unwrap_err();
    assert!(err.contains("expected segment 1"), "{err}");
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

/// The scan of an E01 finds and reads what the scan of its raw media does.
#[test]
fn an_e01_gives_the_same_candidates_as_its_raw_image() {
    let scenario = fat32_scenario();
    let raw = case_with_image("e01-raw", &scenario.image, 0, true);
    scan_deleted_with(&raw, None, Backend::Native).unwrap();
    let wanted = latest_candidates(&raw);

    let case = case_with_image("e01-set", b"", 0, true);
    let first = crate::ewf::tests::write_e01(&case, &scenario.image, 5);
    assert!(case.join("card.E02").is_file(), "a set of segments");
    let first = crate::util::canonicalize_display(&first).unwrap();
    fs::write(
        case.join("db/filesystem/tsk-inspection-1.json"),
        serde_json::json!({"image_path": first, "partition_offset": 0}).to_string(),
    )
    .unwrap();
    scan_deleted_with(&case, None, Backend::Native).unwrap();
    let rows = latest_candidates(&case);
    let ids = |rows: &[RecoveryCandidate]| -> Vec<(String, String)> {
        rows.iter()
            .map(|row| (row.id.clone(), row.grade.clone()))
            .collect()
    };
    assert_eq!(ids(&rows), ids(&wanted));
    for row in wanted.iter().filter(|row| row.grade == "intact") {
        let same = rows.iter().find(|other| other.id == row.id).unwrap();
        assert!(read_out(&case, same).unwrap() == read_out(&raw, row).unwrap());
    }
    let _ = fs::remove_dir_all(&case);
    let _ = fs::remove_dir_all(&raw);
}

/// A recording of a dashcam that writes every file at one size: odd chunks
/// without padding, the sizes claim the whole file, only the index tells
/// where the recording ends. `slack` lies behind it as it was.
fn preallocated_avi(fill: u8, frames: usize, slack: &[u8]) -> Vec<u8> {
    let mut out = slack.to_vec();
    let total = out.len();
    let index_at = total - 64 * 1024;
    let movi = 12 + 8 + 4 + 64;
    let mut head = b"RIFF".to_vec();
    head.extend(((total - 8) as u32).to_le_bytes());
    head.extend(b"AVI LIST");
    head.extend(68u32.to_le_bytes());
    head.extend(b"hdrlJUNK");
    head.extend(56u32.to_le_bytes());
    head.resize(movi, 0);
    head.extend(b"LIST");
    head.extend(((index_at - movi - 8) as u32).to_le_bytes());
    head.extend(b"movi");
    let mut index = Vec::new();
    for i in 0..frames {
        let size = 3001 + i % 7;
        index.extend(b"00dc");
        index.extend(16u32.to_le_bytes());
        index.extend(((head.len() - movi - 8) as u32).to_le_bytes());
        index.extend((size as u32).to_le_bytes());
        head.extend(b"00dc");
        head.extend((size as u32).to_le_bytes());
        head.extend(std::iter::repeat_n(fill, size));
    }
    out[..head.len()].copy_from_slice(&head);
    let mut tail = b"idx1".to_vec();
    tail.extend((index.len() as u32).to_le_bytes());
    tail.extend(index);
    tail.resize(total - index_at, 0);
    out[index_at..].copy_from_slice(&tail);
    out
}

/// Sets an entry's modification time to 10:<minute> of one day.
fn modified_at(fat: &mut Fat32Builder, file: &crate::fatfs::tests::FileRef, minute: u16) {
    let entry = &mut fat.entries_mut(file.dir)[file.index];
    entry[22..24].copy_from_slice(&((10 << 11) | (minute << 5)).to_le_bytes());
    entry[24..26].copy_from_slice(&(((2026u16 - 1980) << 9) | (3 << 5) | 4).to_le_bytes());
}

#[test]
fn client_summary_does_not_deny_reuse_after_both_recordings_are_deleted() {
    let mut fat = Fat32Builder::new(1, 200);
    let old = fat.add_file(2, "20260304_100500.MP4", &mp4_bytes(1, 4096));
    modified_at(&mut fat, &old, 6);
    fat.delete(&old, false);
    let taken = fat.place(old.clusters[0], old.clusters.len());
    let new = fat.add_file_in(2, "20260304_103000.MP4", &mp4_bytes(2, 4096), taken);
    modified_at(&mut fat, &new, 31);
    fat.delete(&new, false);

    let case = case_with_image("summary-reuse", &fat.build(), 0, true);
    fs::write(case.join("db/videos.jsonl"), "").unwrap();
    scan_deleted_with(&case, None, Backend::Native).unwrap();
    let rows = latest_candidates(&case);
    let first = candidate(&rows, "20260304_100500.MP4");
    assert_eq!(first.grade, "intact");
    assert_eq!(first.replaced_by[0].card_path, "20260304_103000.MP4");
    assert!(!first.replaced_by[0].live);
    let moment = crate::client_summary::Moment::parse("2026-03-04 10:05", 0, 1).unwrap();
    let html = crate::client_summary::render(&case, &moment).unwrap();
    fs::remove_dir_all(case).unwrap();
    let row = html.lines().find(|l| l.contains("10:05</td>")).unwrap();
    assert!(row.contains("10:30"), "{row}");
    assert!(!row.contains("아직 다른 영상이 쓰지 않았습니다"), "{row}");
    assert!(row.contains("알 수 없습니다"), "{row}");
}

#[test]
fn footage_behind_a_live_recording_is_found_and_the_overwriting_is_named() {
    let size = 4 * 1024 * 1024;
    let old = preallocated_avi(0x11, 1200, &vec![0u8; size]);
    let new = preallocated_avi(0x22, 300, &old);
    let mut fat = Fat32Builder::new(8, 70_000);
    // The other half of the card: its deleted entry keeps the high word.
    fat.skip_to(66_000);
    let high = fat.add_file(2, "HIGH.AVI", &mp4_bytes(1, 9_000));
    fat.skip_to(1_000);
    let first = fat.add_file(2, "OLD.AVI", &old);
    modified_at(&mut fat, &first, 5);
    let clusters = first.clusters.clone();
    fat.delete(&first, false);
    fat.delete(&high, false);
    let taken = fat.place(clusters[0], clusters.len());
    let second = fat.add_file_in(2, "NEW.AVI", &new, taken);
    modified_at(&mut fat, &second, 30);
    let image = fat.build();
    let case = case_with_image("tails", &image, 0, true);
    let summary = scan_deleted_with(&case, None, Backend::Native).unwrap();
    assert_eq!((summary.tail_files, summary.tail_candidates), (1, 1));

    let rows = latest_candidates(&case);
    let gone = candidate(&rows, "OLD.AVI");
    assert_eq!(gone.grade, "overwritten");
    assert_eq!(gone.replaced_by.len(), 1);
    assert_eq!(gone.replaced_by[0].card_path, "NEW.AVI");
    assert!(gone.replaced_by[0].live);
    assert_eq!(gone.replaced_by[0].units, gone.total_units);

    let found = rows.iter().find(|row| row.stream == STREAM_TAILS).unwrap();
    assert_eq!(found.card_path.as_deref(), Some("NEW.AVI"));
    assert_eq!(found.former_files[0].card_path, "OLD.AVI");
    // 300 of the 1200 old frames were overwritten.
    assert_eq!(found.video_frames, Some(900));
    let (start, bytes) = found.byte_runs[0];
    let run = &image[start as usize..(start + bytes) as usize];
    assert!(run.starts_with(b"00dc") && run.ends_with(&[0x11; 3001]));
    let _ = fs::remove_dir_all(&case);
}

/// A size field left from before the recording was finished: the recording's
/// own frames are never offered as older footage, and nothing twice.
#[test]
fn a_stale_size_field_does_not_make_the_recording_its_own_past() {
    let size = 1024 * 1024;
    let mut avi = preallocated_avi(0x22, 100, &vec![0x5A; size]);
    let honest = unused_spans("avi", size as u64, &|at, len| {
        let end = (at + len).min(size as u64) as usize;
        avi.get(at as usize..end).map(<[u8]>::to_vec)
    });
    assert_eq!(honest.len(), 1, "{honest:?}");
    avi[4..8].copy_from_slice(&4096u32.to_le_bytes());
    let spans = unused_spans("avi", size as u64, &|at, len| {
        let end = (at + len).min(size as u64) as usize;
        avi.get(at as usize..end).map(<[u8]>::to_vec)
    });
    assert_eq!(spans[0], honest[0]);
    assert!(
        spans.windows(2).all(|pair| pair[0].1 <= pair[1].0),
        "{spans:?}"
    );
}

/// A live AVI cut off after its header (zeros behind it, as a preallocated
/// file after a power cut): the search for its `movi` list stops at once
/// instead of reading 8 bytes at a time to the end (2 million reads per
/// 16 MiB, one `blkcat` each on the Sleuth Kit path).
#[test]
fn an_avi_header_followed_by_zeros_is_not_walked_eight_bytes_at_a_time() {
    let size = 4u64 * 1024 * 1024;
    let mut data = vec![0u8; size as usize];
    data[..4].copy_from_slice(b"RIFF");
    data[4..8].copy_from_slice(&((size - 8) as u32).to_le_bytes());
    data[8..12].copy_from_slice(b"AVI ");
    let reads = std::cell::Cell::new(0u64);
    let spans = unused_spans("avi", size, &|offset, len| {
        reads.set(reads.get() + 1);
        let end = offset.checked_add(len)?.min(size);
        data.get(offset as usize..end as usize).map(<[u8]>::to_vec)
    });
    assert!(reads.get() <= 16, "{} reads", reads.get());
    assert!(spans.is_empty(), "{spans:?}");
}

/// A deleted exFAT entry whose 64-bit size is near u64::MAX: the place
/// history neither overflows (a panic in debug builds) nor wraps.
#[test]
fn an_absurd_exfat_size_of_a_deleted_entry_does_not_overflow_the_place_history() {
    let mut fs = ExfatBuilder::new(64);
    let file = fs.add_file(3, "HUGE.MP4", &mp4_bytes(61, 100), true);
    let later = fs.add_file(3, "LATER.MP4", &mp4_bytes(62, 100), true);
    fs.modified_later(&later, 5);
    fs.delete(&file);
    let stream = &mut fs.entries_mut(3)[file.index + 1];
    stream[24..32].copy_from_slice(&(u64::MAX - 4096).to_le_bytes());
    stream[8..16].copy_from_slice(&100u64.to_le_bytes());
    let case = case_with_image("huge-place", &fs.build(), 0, true);
    scan_deleted_with(&case, None, Backend::Native).unwrap();
    let rows = latest_candidates(&case);
    let huge = candidate(&rows, "HUGE.MP4");
    let clusters = 64;
    for occupant in &huge.replaced_by {
        assert!(occupant.units <= clusters, "{occupant:?}");
    }
    let _ = fs::remove_dir_all(&case);
}

/// A carved piece is credited only to the deleted files whose place its
/// bytes really come from: the free-space stream skips the live file in
/// between, and with it the deleted file that live file replaced.
#[test]
fn a_carved_piece_is_credited_only_to_files_where_its_bytes_lie() {
    let mut fat = Fat32Builder::new(1, 400);
    let cl = 512usize;
    let mut x_data = mp4_bytes(3, 40 * cl);
    // An MP4 (ftyp + mdat) starting 2 clusters into X, 80 clusters long.
    let mut head = vec![0, 0, 0, 0x18];
    head.extend(b"ftypisom\0\0\x02\0isomiso2");
    head.extend(((80 * cl - 0x18) as u32).to_be_bytes());
    head.extend(b"mdat");
    x_data[2 * cl..2 * cl + head.len()].copy_from_slice(&head);
    fat.skip_to(10);
    let x = fat.add_file(2, "X.MP4", &x_data);
    modified_at(&mut fat, &x, 1);
    let z = fat.add_file(2, "Z.MP4", &mp4_bytes(4, 40 * cl));
    modified_at(&mut fat, &z, 5);
    let z_clusters = z.clusters.clone();
    fat.delete(&x, false);
    fat.delete(&z, false);
    let taken = fat.place(z_clusters[0], z_clusters.len());
    let live = fat.add_file_in(2, "L.MP4", &mp4_bytes(5, 40 * cl), taken);
    modified_at(&mut fat, &live, 10);
    let case = case_with_image("former-runs", &fat.build(), 0, true);
    scan_deleted_with(&case, None, Backend::Native).unwrap();
    let rows = latest_candidates(&case);
    let pieces: Vec<&RecoveryCandidate> = rows
        .iter()
        .filter(|row| row.source != SOURCE_FAT_ENTRY && !row.former_files.is_empty())
        .collect();
    assert!(!pieces.is_empty(), "{rows:?}");
    for piece in pieces {
        let names: Vec<&str> = piece
            .former_files
            .iter()
            .map(|o| o.card_path.as_str())
            .collect();
        assert!(names.contains(&"X.MP4"), "{names:?}");
        assert!(
            !names.contains(&"Z.MP4"),
            "{names:?} for runs {:?}",
            piece.byte_runs
        );
    }
    let _ = fs::remove_dir_all(&case);
}

#[test]
fn a_clip_two_deleted_names_can_claim_is_listed_as_unknown_under_both() {
    let mut fs = Fat32Builder::new(1, 0x1_0000 + 64);
    fs.skip_to(0x1_0000);
    let red = fs.add_file(2, "RED.MP4", &mp4_bytes(9, 3 * 512));
    let green = fs.add_file(2, "GREEN.MP4", &mp4_bytes(8, 2 * 512));
    fs.delete(&red, true);
    fs.delete(&green, true);
    fs.entries_mut(2)[green.index][26..28].copy_from_slice(&[0, 0]);
    let case = case_with_image("contested", &fs.build(), 0, true);
    let summary = scan_deleted_with(&case, None, Backend::Native).unwrap();
    let rows = latest_candidates(&case);
    fs::remove_dir_all(case).unwrap();
    assert_eq!((summary.unknown, summary.intact), (2, 0));
    for name in ["RED.MP4", "GREEN.MP4"] {
        let row = candidate(&rows, name);
        assert_eq!((row.grade.as_str(), row.image_offset), ("unknown", None));
        assert!(row.byte_runs.is_empty());
        assert!(
            row.note.contains("어느 파일의 영상인지 알 수 없습니다"),
            "{}",
            row.note
        );
    }
    // Neither name is given to the footage found there.
    assert!(rows.iter().all(|row| row.former_files.is_empty()));
}

/// A card deleted from by two devices: one cleared the high cluster word, the
/// other kept it. Neither says anything about an unrelated file of the other.
#[test]
fn a_mixed_card_recovers_both_files_and_never_calls_a_doubtful_place_intact() {
    let mut fs = Fat32Builder::new(1, 0x1_0000 + 64);
    fs.skip_to(0x1_0000 + 10);
    let clips = [("CLEARED.MP4", 8), ("KEPT.MP4", 9)].map(|(name, seed)| {
        let data = mp4_bytes(seed, 3 * 512);
        (name, fs.add_file(2, name, &data), data)
    });
    let headless = fs.add_file(2, "HEADLESS.MP4", &[0x5A; 3 * 512]);
    fs.delete(&clips[0].1, true);
    fs.delete(&clips[1].1, false);
    fs.delete(&headless, true);
    let case = case_with_image("mixed-card", &fs.build(), 0, true);
    scan_deleted_with(&case, None, Backend::Native).unwrap();
    let rows = latest_candidates(&case);
    for (name, _, data) in &clips {
        let row = candidate(&rows, name);
        assert_eq!(row.grade, "intact", "{}", row.note);
        assert_eq!(&read_out(&case, row).unwrap(), data);
    }
    // The read-outs are still compared with the image in the background.
    let _ = fs::remove_dir_all(case);
    let row = candidate(&rows, "HEADLESS.MP4");
    assert_eq!(row.grade, "unknown");
    assert!(row.note.contains("위치가 틀릴 수 있습니다"), "{}", row.note);
}

#[test]
fn a_deleted_name_with_two_possible_clips_is_not_given_either() {
    let mut fs = Fat32Builder::new(1, 0x1_0000 + 64);
    fs.skip_to(10);
    let near = fs.add_file(2, "NEAR.MP4", &mp4_bytes(8, 3 * 512));
    fs.skip_to(0x1_0000 + 10);
    let far = fs.add_file(2, "FAR.MP4", &mp4_bytes(9, 3 * 512));
    fs.delete(&near, true);
    fs.delete(&far, true);
    // Only FAR still claims a place; both clips are there.
    fs.entries_mut(2)[near.index][28..32].fill(0);
    let case = case_with_image("two-clips", &fs.build(), 0, true);
    scan_deleted_with(&case, None, Backend::Native).unwrap();
    let rows = latest_candidates(&case);
    let row = candidate(&rows, "FAR.MP4");
    let read = read_out(&case, row);
    fs::remove_dir_all(case).unwrap();
    assert_eq!((row.grade.as_str(), row.image_offset), ("unknown", None));
    assert!(row.byte_runs.is_empty() && read.is_err());
    assert!(
        row.note.contains("후보 2개 중 2개에 컨테이너 헤더가 있어"),
        "{}",
        row.note
    );
}

#[test]
fn image_cut_is_not_evidence_of_overwriting() {
    let mut fs = ExfatBuilder::new(64);
    let cl = fs.cluster_bytes();
    let data = mp4_bytes(12, 3 * cl);
    for name in ["CUT.MP4", "BEYOND.MP4"] {
        let file = fs.add_file(3, name, &data, true);
        fs.delete(&file);
    }
    let mut image = fs.build();
    image.truncate(image.len() - (64 - 4) * cl);
    let case = case_with_image("image-cut", &image, 0, true);
    let summary = scan_deleted_with(&case, None, Backend::Native).unwrap();
    let rows = latest_candidates(&case);
    let cut = candidate(&rows, "CUT.MP4");
    let beyond = candidate(&rows, "BEYOND.MP4");
    let target = case.join(&cut.preview_path);
    read_fat_entry(&case, cut, &target).unwrap();
    assert_eq!(fs::read(target).unwrap(), &data[..2 * cl]);
    assert_eq!(fs::read(case.join("card.img")).unwrap(), image);
    let events = audit_events(&case);
    fs::remove_dir_all(case).unwrap();
    let event = events
        .iter()
        .find(|e| e["event"] == "recover-fat-entry")
        .unwrap();
    for row in [cut, beyond] {
        println!(
            "{} {} {}/{}",
            row.name, row.grade, row.overwritten_units, row.total_units
        );
    }
    assert_eq!(
        (summary.unknown, summary.overwritten, summary.partial),
        (1, 0, 1)
    );
    assert_eq!(event["overwritten_units"], 0);
    assert_eq!(event["beyond_image_units"], 1);
    assert_eq!(event["grade"], "partial");
    assert_eq!(event["size_bytes"], 2 * cl);
    for (row, grade, missing, reason) in [
        (
            cut,
            "partial",
            1,
            "이미지가 여기서 끝나 3 클러스터 중 1개는 읽을 수 없고",
        ),
        (beyond, "unknown", 3, "덮어쓰기 여부를 확인할 수 없습니다"),
    ] {
        assert_eq!(row.grade, grade);
        assert_eq!(
            (row.overwritten_units, row.beyond_image_units),
            (0, missing)
        );
        assert!(row.note.contains(reason), "{}", row.note);
        assert!(!row.note.contains("다른 파일이 쓰고 있어"));
    }
    assert!(beyond.byte_runs.is_empty());
    assert_eq!(beyond.image_offset, None);

    // One readable, one reused, one outside: only the reused one counts.
    fs.overwrite(5, 0xAA);
    let mut mixed = fs.build();
    mixed.truncate(image.len());
    let case = case_with_image("image-cut-mixed", &mixed, 0, true);
    scan_deleted_with(&case, None, Backend::Native).unwrap();
    let rows = latest_candidates(&case);
    let cut = candidate(&rows, "CUT.MP4");
    fs::remove_dir_all(case).unwrap();
    assert_eq!((cut.grade.as_str(), cut.overwritten_units), ("partial", 1));
    assert_eq!(cut.byte_runs[0].1, cl as u64);
    assert_eq!(cut.beyond_image_units, 1);
    assert!(cut.note.contains("이미지가 여기서 끝나"), "{}", cut.note);
}

#[test]
fn client_summary_says_the_image_ends_inside_a_deleted_video() {
    let mut fat = Fat32Builder::new(1, 200);
    let file = fat.add_file(2, "20260304_100500.MP4", &mp4_bytes(1, 8 * 512));
    fat.delete(&file, false);
    let mut image = fat.build();
    let end = crate::fatfs::Volume::open(std::io::Cursor::new(&image), 0)
        .unwrap()
        .cluster_offset(file.first + 3)
        .unwrap();
    image.truncate(end as usize);
    let case = case_with_image("summary-cut", &image, 0, true);
    fs::write(case.join("db/videos.jsonl"), "").unwrap();
    scan_deleted_with(&case, None, Backend::Native).unwrap();
    let rows = latest_candidates(&case);
    let moment = crate::client_summary::Moment::parse("2026-03-04 10:05", 0, 1).unwrap();
    let html = crate::client_summary::render(&case, &moment).unwrap();
    fs::remove_dir_all(case).unwrap();
    let row = candidate(&rows, "20260304_100500.MP4");
    assert_eq!((row.grade.as_str(), row.beyond_image_units), ("partial", 5));
    let line = html.lines().find(|l| l.contains("10:05</td>")).unwrap();
    assert!(line.contains("앞부분만 읽을 수 있습니다"), "{line}");
}

#[test]
fn exfat_recovered_tail_is_not_the_missing_file_header() {
    let mut fs = ExfatBuilder::new(400);
    let cl = fs.cluster_bytes();
    let tail = mp4_bytes(42, 256 * 1024);
    let mut data = vec![0; cl];
    data.extend_from_slice(&tail);
    for name in ["MATCH.MP4", "OTHER.AVI", "TEMP.BIN"] {
        let file = fs.add_file(3, name, &data, true);
        fs.delete(&file);
        fs.overwrite(file.first, 0xAA);
    }
    let image = fs.build();
    let case = case_with_image("missing-head", &image, 0, true);
    scan_deleted_with(&case, None, Backend::Native).unwrap();
    let rows = latest_candidates(&case);
    assert_eq!(fs::read(case.join("card.img")).unwrap(), image);
    fs::remove_dir_all(case).unwrap();
    let mut source = std::io::Cursor::new(image);
    let mut headers = Vec::new();
    for name in ["MATCH.MP4", "OTHER.AVI", "TEMP.BIN"] {
        let row = candidate(&rows, name);
        let mut recovered = Vec::new();
        crate::fatfs::copy_runs(&mut source, &row.byte_runs, &mut recovered).unwrap();
        assert_eq!(recovered, tail);
        assert_eq!(row.grade, "partial");
        headers.push(row.header_ok);
    }
    assert_eq!(headers, [None; 3]);
    assert!(
        candidate(&rows, "TEMP.BIN")
            .note
            .contains("남은 부분에서 MP4")
    );
    for name in ["MATCH.MP4", "OTHER.AVI", "TEMP.BIN"] {
        let note = &candidate(&rows, name).note;
        assert!(note.contains("헤더를 확인할 수 없습니다"), "{note}");
        assert!(!note.contains("첫 부분이"), "{note}");
    }
}

#[test]
fn exfat_grades_and_checks_only_written_video_bytes() {
    let mut fs = ExfatBuilder::new(64);
    let cl = fs.cluster_bytes();
    let data = mp4_bytes(10, 3 * cl);
    let cases = [
        ("FULL.MP4", 3 * cl, None),
        ("MID.MP4", 3 * cl, Some(1)),
        ("END.MP4", 3 * cl, Some(2)),
        ("SHORT.MP4", 2 * cl + 17, None),
        ("SPLIT.MP4", 2 * cl + 17, Some(1)),
        ("EMPTY.MP4", 0, None),
        ("LOST.MP4", cl, Some(0)),
        ("RESERVE.MP4", cl, Some(2)),
    ];
    for (name, valid, reused) in cases {
        let file = fs.add_file(3, name, &data, true);
        let stream = &mut fs.entries_mut(3)[file.index + 1];
        stream[8..16].copy_from_slice(&(valid as u64).to_le_bytes());
        fs.modified_later(&file, 0);
        fs.delete(&file);
        if let Some(i) = reused {
            fs.overwrite(file.first + i, 0xAA);
        }
    }
    let image = fs.build();
    let case = case_with_image("written-length", &image, 0, true);
    let summary = scan_deleted_with(&case, None, Backend::Native).unwrap();
    let rows = latest_candidates(&case);
    assert_eq!(fs::read(case.join("card.img")).unwrap(), image);
    fs::remove_dir_all(case).unwrap();
    let mut source = std::io::Cursor::new(image);
    for (name, valid, reused) in cases {
        let row = candidate(&rows, name);
        let mut bytes = Vec::new();
        crate::fatfs::copy_runs(&mut source, &row.byte_runs, &mut bytes).unwrap();
        let expected: Vec<u8> = data[..valid]
            .chunks(cl)
            .enumerate()
            .filter(|(i, _)| Some(*i as u32) != reused)
            .flat_map(|(_, chunk)| chunk.iter().copied())
            .collect();
        assert_eq!(bytes, expected);
        println!("{name} {} {:?} {}", row.grade, row.header_ok, bytes.len());
    }
    let empty = candidate(&rows, "EMPTY.MP4");
    assert_eq!((empty.grade.as_str(), empty.header_ok), ("unknown", None));
    assert_eq!(empty.size_bytes, data.len() as u64);
    assert!(empty.note.contains("유효 길이 0 B"));
    assert_eq!(candidate(&rows, "LOST.MP4").grade, "overwritten");
    assert_eq!(candidate(&rows, "LOST.MP4").header_ok, None);
    assert_eq!(candidate(&rows, "RESERVE.MP4").grade, "intact");
    assert_eq!(
        (
            summary.intact,
            summary.partial,
            summary.overwritten,
            summary.unknown
        ),
        (3, 3, 1, 1)
    );
}

/// A recording whose valid length was never updated: its row reads nothing
/// and claims nothing, but the footage at its place keeps the name and time.
#[test]
fn footage_at_the_place_of_a_file_with_valid_length_zero_keeps_its_name() {
    for name in ["20260304_100500.MP4", "20260304_100500.tmp"] {
        let mut fs = ExfatBuilder::new(400);
        // A whole MP4: ftyp, then an mdat to the end.
        let mut data = mp4_bytes(7, 256 * 1024);
        let mut head = vec![0, 0, 0, 0x18];
        head.extend(b"ftypisom\0\0\x02\0isomiso2");
        head.extend(((256 * 1024 - 0x18) as u32).to_be_bytes());
        head.extend(b"mdat");
        data[..head.len()].copy_from_slice(&head);
        let file = fs.add_file(3, name, &data, true);
        let stream = &mut fs.entries_mut(3)[file.index + 1];
        stream[8..16].copy_from_slice(&0u64.to_le_bytes());
        fs.modified_later(&file, 0);
        fs.delete(&file);
        let case = case_with_image("vdl-zero", &fs.build(), 0, true);
        let summary = scan_deleted_with(&case, None, Backend::Native).unwrap();
        let rows = latest_candidates(&case);
        fs::remove_dir_all(case).unwrap();
        assert_eq!((summary.intact, summary.unknown), (0, 1));
        let row = candidate(&rows, name);
        assert_eq!((row.grade.as_str(), row.header_ok), ("unknown", None));
        assert!(row.byte_runs.is_empty());
        let piece = rows
            .iter()
            .find(|row| row.source == STREAM_UNALLOCATED)
            .expect("the footage itself");
        assert_eq!(piece.former_files[0].card_path, name);
        assert!(piece.former_files[0].modified.is_some());
        assert!(piece.note.contains(name), "{}", piece.note);
    }
}

/// exFAT valid length counts file positions: with an overwritten cluster
/// skipped by the exact extents, nothing past the valid length is read.
/// A deleted entry whose first cluster is off the volume has no offset
/// (it was written as 0).
#[test]
fn valid_length_cuts_at_the_file_position_and_an_unknown_place_has_no_offset() {
    let mut fs = ExfatBuilder::new(64);
    let cl = fs.cluster_bytes();
    let file = fs.add_file(3, "VDL.MP4", &mp4_bytes(9, 10 * cl), true);
    fs.delete(&file);
    fs.overwrite(file.first + 2, 0xAB);
    let stream = &mut fs.entries_mut(3)[file.index + 1];
    stream[8..16].copy_from_slice(&((5 * cl) as u64).to_le_bytes());
    let image = fs.build();
    let case = case_with_image("vdl-trim", &image, 0, true);
    scan_deleted_with(&case, None, Backend::Native).unwrap();
    let rows = latest_candidates(&case);
    let row = candidate(&rows, "VDL.MP4");
    let volume = crate::fatfs::Volume::open(std::io::Cursor::new(image), 0).unwrap();
    let valid_end = volume.cluster_offset(file.first + 5).unwrap();
    let read_end = row
        .byte_runs
        .iter()
        .map(|(start, bytes)| start + bytes)
        .max();
    assert_eq!(read_end, Some(valid_end), "{:?}", row.byte_runs);
    let read: u64 = row.byte_runs.iter().map(|run| run.1).sum();
    assert_eq!(read, 4 * cl as u64, "5 clusters minus the overwritten one");
    let _ = fs::remove_dir_all(&case);

    let mut fat = Fat32Builder::new(1, 64);
    let gone = fat.add_file(2, "GONE.MP4", &mp4_bytes(8, 3 * 512));
    fat.delete(&gone, false);
    fat.entries_mut(2)[gone.index][26..28].copy_from_slice(&0xF000u16.to_le_bytes());
    let case = case_with_image("off-volume", &fat.build(), 0, true);
    scan_deleted_with(&case, None, Backend::Native).unwrap();
    let rows = latest_candidates(&case);
    let row = candidate(&rows, "GONE.MP4");
    assert_eq!(row.image_offset, None);
    assert_eq!((row.grade.as_str(), row.overwritten_units), ("unknown", 0));
    assert!(row.byte_runs.is_empty(), "{:?}", row.byte_runs);
    let _ = fs::remove_dir_all(&case);
}

/// A deleted exFAT file kept by a FAT chain has an assumed place, like a
/// FAT32 one: its notes say so, and do not claim the chain is gone.
#[test]
fn an_exfat_file_kept_by_a_fat_chain_says_its_place_is_assumed() {
    let mut fs = ExfatBuilder::new(64);
    let cl = fs.cluster_bytes();
    let old = fs.add_file(3, "OLD.MP4", &mp4_bytes(11, 4 * cl), false);
    fs.delete(&old);
    fs.rewind_to(old.first);
    let new = fs.add_file(3, "NEW.MP4", &mp4_bytes(12, 2 * cl), true);
    fs.modified_later(&new, 30);
    let case = case_with_image("exfat-chain", &fs.build(), 0, true);
    scan_deleted_with(&case, None, Backend::Native).unwrap();
    let rows = latest_candidates(&case);
    let row = candidate(&rows, "OLD.MP4");
    assert!(row.note.contains("연속 저장을 가정"), "{}", row.note);
    assert!(
        !row.note.contains("FAT 체인이 남아 있지 않아"),
        "{}",
        row.note
    );
    assert!(row.note.contains("NEW.MP4"), "{}", row.note);
    assert!(row.note.contains("연속 저장으로 가정"), "{}", row.note);
    let _ = fs::remove_dir_all(&case);
}
