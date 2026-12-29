//! A card imaged, used again and imaged a second time into one case, by the
//! built-in reader.

use super::*;
use crate::cli::handlers;
use crate::fatfs::tests::{Fat32Builder, mp4_bytes};
use crate::lazy_extract::{ensure_materialized, extracted_root};
use std::fs;

struct Desk {
    case: PathBuf,
}

impl Drop for Desk {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.case.parent().unwrap());
    }
}

impl Desk {
    fn new(name: &str) -> Self {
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
