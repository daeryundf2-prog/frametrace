//! A card imaged, used again and imaged a second time into one case, by the
//! built-in reader.

use super::*;
use crate::cli::handlers;
use crate::fatfs::tests::{Fat32Builder, mp4_bytes};
use crate::lazy_extract::{ensure_materialized, extracted_root};
use std::fs;

thread_local! {
    pub(crate) static NO_CHANGE_TIME: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(super) fn as_seen_by_the_system(
    identity: crate::serve::FileIdentity,
) -> crate::serve::FileIdentity {
    if NO_CHANGE_TIME.get() {
        identity.without_change_time()
    } else {
        identity
    }
}

pub(crate) struct Desk {
    pub(crate) case: PathBuf,
}

impl Drop for Desk {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.case.parent().unwrap());
    }
}

impl Desk {
    pub(crate) fn new(name: &str) -> Self {
        let root = crate::util::unique_dir(&std::env::temp_dir().join(format!("ft-again-{name}")));
        let case = crate::util::canonicalize_display(&root)
            .unwrap()
            .join("case");
        handlers::init_case(&case, &handlers::InitCaseOptions::default()).unwrap();
        Self { case }
    }

    fn image(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.case.parent().unwrap().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, bytes).unwrap();
        path
    }

    /// Inspects and indexes `image`; the row of its one recording.
    fn index(&self, image: &Path) -> serde_json::Value {
        crate::native_image::inspect(&self.case, image, None, 1000).unwrap();
        handlers::index_image_files(&self.case).unwrap();
        let listing = crate::lazy_extract::allocated_listing(&self.case)
            .unwrap()
            .unwrap();
        let path = extracted_root(&self.case).join(&listing.files[0].relative);
        let rows = self.rows();
        let row = rows
            .iter()
            .find(|row| Path::new(row["source_path"].as_str().unwrap()) == path);
        row.unwrap().clone()
    }

    fn rows(&self) -> Vec<serde_json::Value> {
        crate::scan::index_values(&self.case).unwrap().0
    }

    fn read(&self, row: &serde_json::Value) -> Result<Vec<u8>, String> {
        let path = Path::new(row["source_path"].as_str().unwrap());
        assert!(ensure_materialized(&self.case, path)?);
        Ok(fs::read(path).unwrap())
    }

    fn batch(&self, image: &Path) -> Result<(), String> {
        handlers::recover_batch(&self.case, image, None, 0, false, true, None)
    }
}

/// The image of a card with one recording, stored behind the first 4 MiB.
fn card(video: &[u8]) -> Vec<u8> {
    let mut card = Fat32Builder::new(1, 70_000);
    card.skip_to(9_000);
    card.add_file(2, "REC_0001.MP4", video);
    card.build()
}

#[test]
fn client_summary_keeps_unopened_image_recordings_after_a_folder_scan() {
    let desk = Desk::new("summary-unopened");
    let mut card = Fat32Builder::new(1, 400);
    let bytes = mp4_bytes(3, 9000);
    card.add_file(2, "20260304_100500.MP4", &bytes);
    let image = desk.image("card.img", &card.build());
    let row = desk.index(&image);
    let reserved = Path::new(row["source_path"].as_str().unwrap());
    assert!(!reserved.exists());
    let moment = crate::client_summary::Moment::parse("2026-03-04 10:05", 0, 1).unwrap();
    let report = || crate::client_summary::render(&desk.case, &moment).unwrap();
    let before = report();
    assert!(before.contains("1개가 남아 있습니다"));
    let other = desk.case.parent().unwrap().join("other");
    fs::create_dir(&other).unwrap();
    let rescan = || {
        crate::scan::scan_folder(
            &desk.case,
            &other,
            &crate::model::ScanOptions::default(),
            crate::checkpoint::ResumeMode::Auto,
            None,
        )
        .unwrap();
    };
    rescan();
    assert!(!reserved.exists());
    let after = report();
    let unchanged = desk.rows().remove(0);
    assert_eq!(desk.read(&row).unwrap(), bytes);
    assert_eq!(unchanged, row);
    assert_eq!(before, after);

    // A replacement at the same path cannot stand in for the listed image.
    fs::remove_file(reserved).unwrap();
    fs::write(&image, b"different image").unwrap();
    rescan();
    assert_eq!(desk.rows()[0]["index_status"], "stale");
    assert!(report().contains("직전 스캔에서 확인 불가"));

    fs::write(&image, card.build()).unwrap();
    desk.index(&image);
    assert!(report().contains("1개가 남아 있습니다"));
    fs::remove_file(image).unwrap();
    rescan();
    assert_eq!(desk.rows()[0]["index_status"], "stale");
}

#[test]
fn the_second_image_of_a_card_gives_its_own_recording() {
    let desk = Desk::new("second");
    let (old, new) = (mp4_bytes(3, 90_000), mp4_bytes(4, 90_000));
    let a = desk.image("a.img", &card(&old));
    let b = desk.image("b.img", &card(&new));
    let first = desk.index(&a);
    assert_eq!(desk.read(&first).unwrap(), old);
    let second = desk.index(&b);
    assert_ne!(first["id"], second["id"]);
    assert_eq!(desk.read(&second).unwrap(), new);
    assert_eq!(desk.read(&first).unwrap(), old);

    // Moved, copied and saved over: every record stays with its volume.
    fs::create_dir_all(desk.case.parent().unwrap().join("옮김")).unwrap();
    let moved = desk.case.parent().unwrap().join("옮김/a 2.img");
    fs::rename(&a, &moved).unwrap();
    assert_eq!(desk.index(&moved)["id"], first["id"]);
    fs::copy(&moved, &b).unwrap();
    assert_eq!(desk.index(&b)["id"], first["id"]);
    assert_eq!(desk.rows().len(), 2);
    assert_eq!(desk.read(&second).unwrap(), new);
}

/// The two images differ only where the digest did not read.
#[test]
fn a_difference_the_digest_missed_is_found_by_what_was_read_out() {
    let desk = Desk::new("missed");
    let old = mp4_bytes(3, 90_000);
    let mut new = old.clone();
    new[10_000] ^= 1;
    let a = desk.image("a.img", &card(&old));
    let b = desk.image("b.img", &card(&new));
    let key = |image: &Path| crate::recovery_scan::image_key(image, 0);
    assert_eq!(key(&a), key(&b), "the test needs a place that is not read");

    let first = desk.index(&a);
    assert_eq!(desk.read(&first).unwrap(), old);
    // Without a new inspection nothing is said about the other image.
    assert!(desk.batch(&b).is_err());
    let second = desk.index(&b);
    assert_ne!(first["id"], second["id"]);
    assert_eq!(desk.read(&second).unwrap(), new);
    assert_eq!(desk.read(&first).unwrap(), old);

    // Either one again, from elsewhere.
    let copies = [
        ("x/b.img", &new, &second),
        ("x/a.img", &old, &first),
        ("y/b.img", &new, &second),
    ];
    for (name, video, row) in copies {
        let copy = desk.image(name, &card(video));
        assert_eq!(desk.index(&copy)["id"], row["id"], "{name}");
    }
    assert_eq!(desk.rows().len(), 2);
}

#[test]
fn an_image_saved_over_the_inspected_one_is_not_read_for_its_records() {
    let desk = Desk::new("over");
    let (old, new) = (mp4_bytes(3, 90_000), mp4_bytes(4, 90_000));
    let image = desk.image("card.img", &card(&old));
    let first = desk.index(&image);
    fs::write(&image, card(&new)).unwrap();
    let err = desk.read(&first).unwrap_err();
    assert!(err.contains("inspect it again"), "{err}");
    assert_ne!(desk.index(&image)["id"], first["id"]);
}

#[test]
fn an_extracted_file_is_kept_only_with_the_bytes_of_the_image() {
    let desk = Desk::new("kept");
    let video = mp4_bytes(3, 90_000);
    let image = desk.image("card.img", &card(&video));
    let row = desk.index(&image);
    let path = PathBuf::from(row["source_path"].as_str().unwrap());
    let last = || {
        let log = fs::read_to_string(desk.case.join("artifacts/logs/batch-log.jsonl")).unwrap();
        let line = log.lines().last().unwrap();
        serde_json::from_str::<serde_json::Value>(line).unwrap()
    };
    desk.batch(&image).unwrap();
    assert_eq!(last()["ok"], 1);
    desk.batch(&image).unwrap();
    assert_eq!(last()["skipped"], 1);
    // A copy is compared with the file, the image it was read from is not at
    // hand any more.
    let copy = desk.image("copy/card.img", &fs::read(&image).unwrap());
    fs::remove_file(&image).unwrap();
    desk.index(&copy);
    desk.batch(&copy).unwrap();
    assert_eq!(last()["skipped"], 1);
    assert_eq!(desk.read(&row).unwrap(), video);

    let mut changed = video.clone();
    changed[50] ^= 1;
    fs::write(&path, &changed).unwrap();
    assert!(desk.batch(&copy).is_err());
    assert_eq!(last()["failed"], 1);
    assert!(desk.read(&row).unwrap_err().contains("changed since"));
    assert_eq!(fs::read(&path).unwrap(), changed, "never overwritten");
}

#[test]
fn a_deleted_find_is_read_only_from_the_volume_that_was_searched() {
    use crate::recovery_scan::{Backend, ensure_candidate, latest_candidates, scan_deleted_with};
    let desk = Desk::new("deleted");
    let make = |seed| {
        let mut card = Fat32Builder::new(1, 70_000);
        card.skip_to(9_000);
        card.add_file(2, "LIVE.MP4", &mp4_bytes(9, 5_000));
        let gone = card.add_file(2, "GONE.MP4", &mp4_bytes(seed, 90_000));
        card.delete(&gone, false);
        card.build()
    };
    let image = desk.image("card.img", &make(3));
    let find = || {
        desk.index(&image);
        scan_deleted_with(&desk.case, None, Backend::Native).unwrap();
        let rows = latest_candidates(&desk.case);
        let row = rows.into_iter().find(|row| row.name.contains("GONE"));
        row.unwrap()
    };
    let first = find();
    fs::write(&image, make(4)).unwrap();
    let target = desk.case.join(&first.preview_path);
    let err = ensure_candidate(&desk.case, &target).unwrap_err();
    assert!(err.contains("inspect it again"), "{err}");
    let second = find();
    assert_ne!(first.id, second.id);
    let target = desk.case.join(&second.preview_path);
    assert!(ensure_candidate(&desk.case, &target).unwrap());
    assert_eq!(fs::read(target).unwrap(), mp4_bytes(4, 90_000));
}

/// Two images of a card that differ in one place the digest does not read.
fn near_twins() -> (Vec<u8>, Vec<u8>) {
    let old = mp4_bytes(3, 90_000);
    let mut new = old.clone();
    new[10_000] ^= 1;
    (old, new)
}

/// As a report re-hashes.
fn rehashed(desk: &Desk, row: &serde_json::Value) -> String {
    crate::read_out::settle(&desk.case, true);
    let scan = crate::anomaly::scan_case(&desk.case, true).unwrap();
    let check = scan.checks.iter().find(|check| row["id"] == check.id);
    check.unwrap().status.to_string()
}

#[test]
fn two_images_at_hand_are_compared_before_they_share_records() {
    let desk = Desk::new("twins");
    let (old, new) = near_twins();
    let a = desk.image("a.img", &card(&old));
    let b = desk.image("b.img", &card(&new));
    // Nothing was read out of either.
    let first = desk.index(&a);
    let second = desk.index(&b);
    assert_ne!(first["id"], second["id"]);
    let copy = desk.image("copy.img", &card(&new));
    assert_eq!(desk.index(&copy)["id"], second["id"]);
    assert!(not_compared(&desk.case).is_empty());
    assert_eq!(desk.read(&second).unwrap(), new);
    assert_eq!(rehashed(&desk, &second), "match");
}

#[test]
fn a_file_of_another_image_gives_no_facts_to_the_record_at_its_path() {
    let desk = Desk::new("facts");
    let (old, new) = near_twins();
    let a = desk.image("drive/a.img", &card(&old));
    let drive = a.parent().unwrap().to_owned();
    let away = drive.with_file_name("away");
    let first = desk.index(&a);
    // The first image is not at hand when the second one comes.
    fs::rename(&drive, &away).unwrap();
    let b = desk.image("b.img", &card(&new));
    assert_eq!(desk.index(&b)["id"], first["id"]);
    let lines = not_compared(&desk.case);
    assert!(
        lines.len() == 1 && lines[0].contains("전체를 비교하지 않음"),
        "{lines:?}"
    );
    let listing = crate::lazy_extract::viewer_listing(&desk.case).unwrap();
    let listed = listing
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap());
    assert!(listed.into_iter().any(|row| row["message"] == lines[0]));
    assert_eq!(desk.read(&first).unwrap(), new);
    assert_eq!(rehashed(&desk, &first), "match");
    let digest = crate::sha256::digest_bytes(&new);
    let hashes = || crate::report::evidence_hashes(&desk.case).unwrap();
    let id = first["id"].as_str().unwrap();
    assert_eq!(hashes().get(id), Some(&digest));

    // The first one is back: the file is not what it holds.
    fs::rename(&away, &drive).unwrap();
    let row = desk.index(&a);
    assert_eq!(row["id"], first["id"]);
    assert_eq!(rehashed(&desk, &row), "no-recorded-hash");
    assert_eq!(hashes().get(id), None);
    let read_outs = crate::read_out::ReadOuts::load(&desk.case);
    assert!(read_outs.foreign(id));
    let mut index = serde_json::json!({"videos": desk.rows()});
    index["videos"][0]["duration_seconds"] = 4.into();
    read_outs.annotate(&mut index, false);
    assert!(index["videos"][0]["duration_seconds"].is_null());
    assert!(!index.to_string().contains(&digest));

    // Checked again, the other file is set aside and its own one read.
    let done = crate::read_out::confirm(&desk.case, &[], &mut |_, _| {}).unwrap();
    assert_eq!(done.read_again, [id], "{done:?}");
    assert_eq!(desk.read(&row).unwrap(), old);
    assert_eq!(rehashed(&desk, &row), "match");
    let path = Path::new(row["source_path"].as_str().unwrap());
    let beside: Vec<_> = fs::read_dir(path.parent().unwrap())
        .unwrap()
        .map(|entry| fs::read(entry.unwrap().path()).unwrap())
        .collect();
    assert!(beside.len() == 2 && beside.contains(&new));

    // Both are at hand now: the second one is told apart when inspected.
    let second = desk.index(&b);
    assert_ne!(second["id"], first["id"]);
    assert!(not_compared(&desk.case).is_empty());
    assert_eq!(desk.read(&second).unwrap(), new);
}

#[test]
fn a_read_out_of_an_older_version_is_not_confirmed() {
    let desk = Desk::new("older");
    let video = mp4_bytes(3, 90_000);
    let image = desk.image("card.img", &card(&video));
    let row = desk.index(&image);
    desk.read(&row).unwrap();
    assert_eq!(rehashed(&desk, &row), "match");
    let id = row["id"].as_str().unwrap();
    as_an_older_version_wrote(&desk);
    let read_outs = crate::read_out::ReadOuts::load(&desk.case);
    // Shown and played as before.
    assert!(read_outs.sha256(id).is_none() && !read_outs.foreign(id));
    assert_eq!(desk.read(&row).unwrap(), video);

    // Compared with the image, by a report, a batch or on request; once is
    // enough.
    assert_eq!(rehashed(&desk, &row), "match");
    as_an_older_version_wrote(&desk);
    desk.batch(&image).unwrap();
    let read_outs = crate::read_out::ReadOuts::load(&desk.case);
    assert!(read_outs.sha256(id).is_some());
    as_an_older_version_wrote(&desk);
    let confirm = || crate::read_out::confirm(&desk.case, &[], &mut |_, _| {}).unwrap();
    assert_eq!(confirm().confirmed, [id]);
    assert_eq!(rehashed(&desk, &row), "match");
    assert!(confirm().confirmed.is_empty());

    // Nothing is said of a file that the image does not hold, and nothing
    // of an image that is away.
    as_an_older_version_wrote(&desk);
    let away = image.with_file_name("away.img");
    fs::rename(&image, &away).unwrap();
    let left = confirm().left;
    assert!(left[0].1.contains("제자리에 없음"), "{left:?}");
    assert_eq!(rehashed(&desk, &row), "no-recorded-hash");
}

/// Takes from the records what versions without volume digests did not write.
fn as_an_older_version_wrote(desk: &Desk) {
    let lane = desk.case.join("evidence/logs/tsk-audit.jsonl");
    let rows = crate::audit::read_lane_rows(&lane).unwrap().usable_values();
    fs::remove_file(&lane).unwrap();
    for mut row in rows {
        if row["event"] == IDENTIFY_EVENT || row["event"] == "compare-read-out" {
            continue;
        }
        let row = row.as_object_mut().unwrap();
        for field in [
            "volume_key",
            "image_stamp",
            "previous_entry_sha256",
            "entry_sha256",
        ] {
            row.remove(field);
        }
        let line = serde_json::to_string(row).unwrap();
        crate::audit::append_chained_jsonl(&lane, &line).unwrap();
    }
}

/// An image that was touched is not another image to compare it with, and a
/// comparison that found two images equal leaves no warning.
#[test]
fn an_image_is_not_told_to_be_compared_with_itself() {
    let desk = Desk::new("touched");
    let video = mp4_bytes(3, 90_000);
    let image = desk.image("card.img", &card(&video));
    let row = desk.index(&image);
    let touch = || {
        let file = fs::File::options().write(true).open(&image).unwrap();
        file.set_modified(std::time::SystemTime::now()).unwrap();
    };
    touch();
    assert_eq!(desk.index(&image)["id"], row["id"]);
    assert_eq!(not_compared(&desk.case), Vec::<String>::new());
    desk.read(&row).unwrap();
    touch();
    desk.index(&image);
    assert_eq!(not_compared(&desk.case), Vec::<String>::new());
    let copy = desk.image("copy.img", &card(&video));
    assert_eq!(desk.index(&copy)["id"], row["id"]);
    assert_eq!(not_compared(&desk.case), Vec::<String>::new());
    assert_eq!(rehashed(&desk, &row), "match");
}

#[test]
fn a_replaced_image_is_neither_searched_nor_read_by_inode() {
    use crate::recovery_scan::{Backend, scan_deleted_with};
    let desk = Desk::new("replaced");
    let image = desk.image("card.img", &card(&mp4_bytes(3, 90_000)));
    let row = desk.index(&image);
    fs::write(&image, card(&mp4_bytes(4, 90_000))).unwrap();
    for backend in [Backend::Native, Backend::SleuthKit] {
        let err = scan_deleted_with(&desk.case, None, backend).unwrap_err();
        assert!(err.contains("inspect it again"), "{err}");
    }
    let options = crate::tsk::TskRecoverOptions {
        partition_offset: 0,
        inode: row["listed_source"]["inode"].as_str().unwrap().into(),
        output_path: None,
        recover_deleted: false,
        include_slack: false,
        skip_sparse_holes: false,
        icat_bin: "icat".into(),
        timeout_secs: None,
        extract: false,
    };
    let err = handlers::recover_inode(&desk.case, &image, options).unwrap_err();
    assert!(err.contains("inspect it again"), "{err}");
    fs::write(&image, b"no volume").unwrap();
    assert!(scan_deleted_with(&desk.case, None, Backend::Native).is_err());
}

/// A free-space find of Sleuth Kit is recorded in units of the partition.
#[test]
fn a_find_read_by_units_is_compared_with_the_image() {
    let desk = Desk::new("units");
    let bytes: Vec<u8> = (0..8192u32).map(|n| (n * 7 % 251) as u8).collect();
    let image = desk.image("card.img", &bytes);
    let mut found = bytes[512 + 2 * 1024 + 100..512 + 3 * 1024].to_vec();
    found.extend(&bytes[512 + 5 * 1024..512 + 5 * 1024 + 300]);
    let record = serde_json::json!({
        "event": "recover-unallocated", "unit_bytes": 1024, "partition_offset": 1,
        "stream_offset": 4 * 1024 + 100, "unit_runs": [[2, 1], [5, 1]], "size_bytes": found.len(),
    });
    assert_eq!(
        crate::tsk::recorded_digest(&image, &record).unwrap(),
        crate::sha256::digest_bytes(&found)
    );
}

/// Windows: a copy over an image keeps its creation time and brings along
/// the modification time, and some file systems have no time of change.
#[test]
fn a_copy_over_an_image_is_seen_without_a_time_of_change() {
    NO_CHANGE_TIME.set(true);
    let desk = Desk::new("copied-over");
    let (old, new) = (mp4_bytes(3, 90_000), mp4_bytes(4, 90_000));
    let image = desk.image("card.img", &card(&old));
    let other = desk.image("other.img", &card(&new));
    let time = fs::metadata(&image).unwrap().modified().unwrap();
    let dated = |path: &Path| {
        let file = fs::File::options().write(true).open(path).unwrap();
        file.set_modified(time).unwrap();
    };
    let first = desk.index(&image);
    let before = fs::metadata(&image).unwrap();
    let stamp = image_stamp(&image).unwrap();

    // Read, or moved away and back: the same file.
    fs::read(&image).unwrap();
    let moved = image.with_file_name("moved.img");
    fs::rename(&image, &moved).unwrap();
    assert_eq!(image_stamp(&moved).as_ref(), Some(&stamp));
    fs::rename(&moved, &image).unwrap();
    assert!(desk.batch(&image).is_ok());
    assert_eq!(desk.index(&image)["id"], first["id"]);

    std::thread::sleep(std::time::Duration::from_millis(2100));
    fs::copy(&other, &image).unwrap();
    dated(&image);
    let after = fs::metadata(&image).unwrap();
    assert_eq!(before.len(), after.len());
    assert_eq!(before.modified().unwrap(), after.modified().unwrap());
    if let (Ok(before), Ok(after)) = (before.created(), after.created()) {
        assert_eq!(before, after);
    }
    // What is only shown does not read the image again.
    assert_eq!(known_image_stamp(&image).as_ref(), Some(&stamp));
    assert_ne!(image_stamp(&image), Some(stamp));
    assert!(desk.batch(&image).unwrap_err().contains("inspect it again"));
    let second = desk.index(&image);
    assert_ne!(second["id"], first["id"]);
    assert_eq!(desk.read(&second).unwrap(), new);
    assert_eq!(desk.read(&first).unwrap(), old);
    assert_eq!(rehashed(&desk, &second), "match");
    // Its image is gone.
    assert_eq!(rehashed(&desk, &first), "no-recorded-hash");
    NO_CHANGE_TIME.set(false);
}

#[test]
fn an_image_read_before_its_inspection_is_its_own_first_image() {
    let desk = Desk::new("read-first");
    let (old, new) = near_twins();
    let image = desk.image("a.img", &card(&old));
    let key = present(&desk.case, &image, 0).key.unwrap();
    let out = serde_json::json!({
        "event": "extract-inode", "image_path": norm(&image), "partition_offset": 0,
        "volume_key": key, "image_stamp": image_stamp(&image),
    });
    crate::tsk::append_tsk_audit(&desk.case, &out.to_string()).unwrap();
    let first = desk.index(&image);
    let copy = desk.image("b.img", &card(&old));
    assert_eq!(desk.index(&copy)["id"], first["id"]);
    assert!(not_compared(&desk.case).is_empty());
    let other = desk.image("c.img", &card(&new));
    assert_ne!(desk.index(&other)["id"], first["id"]);
}
