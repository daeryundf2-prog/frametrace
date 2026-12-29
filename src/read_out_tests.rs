//! The one rule of this module, tried on cards that are nearly the same: a
//! hash that a page, a report, a re-hash or a sign-off states is what the
//! image named beside it holds, now, under that name.

use super::*;
use crate::card_volume::tests::{Desk, NO_CHANGE_TIME};
use crate::cli::handlers;
use crate::fatfs::tests::{Fat32Builder, mp4_bytes};
use crate::lazy_extract::ensure_materialized;
use crate::recovery_scan::{Backend, scan_deleted_with};
use std::fs;

/// What an image holds: two recordings by name, and a deleted one.
#[derive(Clone)]
struct Card {
    files: [(&'static str, Vec<u8>); 2],
    deleted: Vec<u8>,
    image: Vec<u8>,
}

const NAMES: [&str; 2] = ["REC_0001.MP4", "REC_0002.MP4"];

impl Card {
    fn new(names: [&'static str; 2], videos: [Vec<u8>; 2], deleted: Vec<u8>) -> Self {
        // Behind the first 4 MiB, which the card digest reads in full.
        let mut card = Fat32Builder::new(1, 10_500);
        card.skip_to(9_000);
        for (name, video) in names.iter().zip(&videos) {
            card.add_file(2, name, video);
        }
        let gone = card.add_file(2, "GONE.MP4", &deleted);
        card.delete(&gone, false);
        let [a, b] = videos;
        Self {
            files: [(names[0], a), (names[1], b)],
            deleted,
            image: card.build(),
        }
    }

    fn hash(&self, name: &str) -> String {
        let file = self.files.iter().find(|(own, _)| *own == name).unwrap();
        crate::sha256::digest_bytes(&file.1)
    }
}

/// One byte differs where the card digest does not read.
fn twin(video: &[u8]) -> Vec<u8> {
    let mut twin = video.to_vec();
    twin[10_000] ^= 1;
    twin
}

/// A card; the same one with one recording read differently; the same with
/// the two names exchanged; and another card with the same names.
fn cards() -> [Card; 4] {
    let (one, two, gone) = (
        mp4_bytes(3, 90_000),
        mp4_bytes(5, 90_000),
        mp4_bytes(8, 90_000),
    );
    [
        Card::new(NAMES, [one.clone(), two.clone()], gone.clone()),
        Card::new(NAMES, [twin(&one), two.clone()], twin(&gone)),
        Card::new([NAMES[1], NAMES[0]], [one, two], gone),
        Card::new(
            NAMES,
            [6, 7].map(|seed| mp4_bytes(seed, 90_000)),
            mp4_bytes(9, 90_000),
        ),
    ]
}

/// The image files of a desk and what each one holds.
struct Images {
    desk: Desk,
    cards: [Card; 4],
    /// By the name an index gives the image.
    at: HashMap<String, usize>,
    /// Which card each row was last indexed from.
    indexed: std::cell::RefCell<HashMap<String, usize>>,
}

impl Images {
    fn new(name: &str) -> Self {
        Self {
            desk: Desk::new(name),
            cards: cards(),
            at: HashMap::new(),
            indexed: Default::default(),
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.desk.case.parent().unwrap().join(name)
    }

    /// Writes a card at `name`; an image that is there keeps its times, as
    /// a copy that carries them over leaves it.
    fn put(&mut self, name: &str, card: usize) -> PathBuf {
        let path = self.path(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let time = fs::metadata(&path).and_then(|meta| meta.modified()).ok();
        fs::write(&path, &self.cards[card].image).unwrap();
        if let Some(time) = time {
            let file = fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(time).unwrap();
        }
        self.at.insert(image_name(&path.to_string_lossy()), card);
        path
    }

    /// Unplugs a drive, or plugs it in again.
    fn swing(&self, drive: &str) {
        let (here, away) = (self.path(drive), self.path(&format!("{drive}-away")));
        if here.exists() {
            fs::rename(here, away).unwrap();
        } else if away.exists() {
            fs::rename(away, here).unwrap();
        }
    }

    fn inspect(&self, image: &Path) -> Result<(), String> {
        crate::native_image::inspect(&self.desk.case, image, None, 1000)?;
        handlers::index_image_files(&self.desk.case)?;
        let name = image_name(&image.to_string_lossy());
        for row in self.rows() {
            if row["listed_source"]["image_path"] == name.as_str() {
                let id = row["id"].as_str().unwrap().to_owned();
                self.indexed.borrow_mut().insert(id, self.at[&name]);
            }
        }
        Ok(())
    }

    fn rows(&self) -> Vec<serde_json::Value> {
        crate::scan::index_values(&self.desk.case)
            .map(|(rows, _)| rows)
            .unwrap_or_default()
    }

    fn row(&self, name: &str) -> serde_json::Value {
        let found = |row: &serde_json::Value| row["listed_source"]["card_path"] == name;
        self.rows().into_iter().rfind(found).unwrap()
    }

    fn read(&self, row: &serde_json::Value) -> Result<bool, String> {
        let path = Path::new(row["source_path"].as_str().unwrap());
        ensure_materialized(&self.desk.case, path)
    }

    /// The card at an image path, `None` while its drive is unplugged.
    fn card(&self, image: &serde_json::Value) -> Option<&Card> {
        let image = image.as_str().unwrap();
        Path::new(image)
            .is_file()
            .then(|| &self.cards[self.at[&image_name(image)]])
    }

    /// What the image named in the row holds under the name in the row.
    fn truth(&self, row: &serde_json::Value) -> Option<String> {
        let owner = &row["listed_source"];
        let name = owner["card_path"].as_str().unwrap();
        Some(self.card(&owner["image_path"])?.hash(name))
    }

    /// Every hash in `read_outs` against the images; how many there are.
    fn check(&self, read_outs: &serde_json::Value, when: &str) -> usize {
        let mut stated = 0;
        let mut check = |id: &serde_json::Value, truth: Option<String>| {
            if let Some(hash) = read_outs[id.as_str().unwrap()]["sha256"].as_str() {
                assert_eq!(Some(hash), truth.as_deref(), "{id} {when}");
                stated += 1;
            }
        };
        for row in self.rows() {
            check(&row["id"], self.truth(&row));
            // Nor is it a hash of what took the place of the indexed image;
            // without a time of change nothing tells the two apart.
            let id = row["id"].as_str().unwrap();
            if !NO_CHANGE_TIME.get()
                && let Some(hash) = read_outs[id]["sha256"].as_str()
            {
                let card = &self.cards[self.indexed.borrow()[id]];
                let name = row["listed_source"]["card_path"].as_str().unwrap();
                assert_eq!(hash, card.hash(name), "{id} as indexed, {when}");
            }
        }
        for row in crate::recovery_scan::viewer_candidates(&self.desk.case) {
            let card = self.card(&row["image_path"]);
            check(
                &row["id"],
                card.map(|card| crate::sha256::digest_bytes(&card.deleted)),
            );
        }
        stated
    }

    fn check_pages(&self, when: &str) -> usize {
        self.check(&ReadOuts::load(&self.desk.case).to_json(), when)
    }

    /// Makes the report and checks every way a hash leaves the case by.
    fn report(&self, when: &str) -> usize {
        let case = &self.desk.case;
        handlers::make_report(case, true, false, None).unwrap();
        let html = fs::read_to_string(case.join("reports").join("case-report.html")).unwrap();
        let scan = html
            .lines()
            .find_map(|line| line.trim().strip_prefix("const scanInput = objectOrNull("))
            .unwrap();
        let scan: serde_json::Value =
            serde_json::from_str(scan.strip_suffix(");").unwrap()).unwrap();
        let stated = self.check(&scan["read_outs"], when);
        let hashes = crate::report::evidence_hashes(case).unwrap();
        let checks = crate::anomaly::scan_case(case, true).unwrap().checks;
        for row in scan["videos"].as_array().unwrap() {
            let truth = self.truth(row);
            for hash in [
                row["sha256"].as_str(),
                hashes.get(row["id"].as_str().unwrap()).map(String::as_str),
            ] {
                assert!(hash.is_none() || hash == truth.as_deref(), "{row} {when}");
            }
            let path = Path::new(row["source_path"].as_str().unwrap());
            for check in checks.iter().filter(|check| row["id"] == check.id) {
                if check.status == "match" {
                    let live = crate::audit::digest_file(path).unwrap();
                    assert_eq!(Some(live), truth, "{row} {when}");
                }
            }
        }
        // A read-out file that equals its image is never left without one.
        for row in self.rows() {
            let path = Path::new(row["source_path"].as_str().unwrap());
            let truth = self.truth(&row);
            let owner = &row["listed_source"];
            let image = Path::new(owner["image_path"].as_str().unwrap());
            if path.is_file()
                && truth.is_some()
                && owner["image_stamp"].as_str()
                    == crate::card_volume::image_stamp(image).as_deref()
                && crate::audit::digest_file(path).ok() == truth
                && self.size_and_place(&row)
            {
                assert_eq!(hashes.get(row["id"].as_str().unwrap()), truth.as_ref());
            }
        }
        stated
    }

    /// Whether the name is still at the inode of the row.
    fn size_and_place(&self, row: &serde_json::Value) -> bool {
        let owner = &row["listed_source"];
        let image = Path::new(owner["image_path"].as_str().unwrap());
        crate::native_image::list_now(image, 0)
            .unwrap()
            .iter()
            .any(|file| {
                !file.deleted
                    && owner["inode"] == file.inode.as_str()
                    && owner["card_path"] == file.path.as_str()
            })
    }
}

/// A numbered generator: the same order every time.
struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % sides as u64) as usize
    }
}

/// Images are inspected, indexed, read out, saved over, touched, unplugged
/// and plugged in, in any order.
fn shuffled(seeds: std::ops::Range<u64>, steps: usize, change_time: bool) {
    let (reports, stated) = std::thread::scope(|scope| {
        let runs: Vec<_> = seeds
            .map(|seed| {
                scope.spawn(move || {
                    NO_CHANGE_TIME.set(!change_time);
                    one_order(seed, steps, change_time)
                })
            })
            .collect();
        runs.into_iter().fold((0, 0), |sum, run| {
            let (reports, stated) = run.join().unwrap();
            (sum.0 + reports, sum.1 + stated)
        })
    });
    // The rule is not kept by never stating a hash.
    assert!(stated > reports, "{stated} hashes in {reports} reports");
}

/// Answers how many reports were made and how many hashes they stated.
fn one_order(seed: u64, steps: usize, every_page: bool) -> (usize, usize) {
    const PLACES: [&str; 4] = [
        "drive/a.img",
        "drive/copy.img",
        "local/a.img",
        "local/d.img",
    ];
    let (mut reports, mut stated) = (0, 0);
    let mut dice = Dice(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut images = Images::new(&format!("shuffled-{seed}"));
    images.put(PLACES[0], 0);
    images.put(PLACES[1], 0);
    images.put(PLACES[2], 0);
    images.put(PLACES[3], 1);
    images.inspect(&images.path(PLACES[0])).unwrap();
    let mut story = String::new();
    for step in 0..steps {
        let place = PLACES[dice.roll(4)];
        let path = images.path(place);
        let act = dice.roll(12);
        story.push_str(&format!(" {act}@{place}"));
        let case = images.desk.case.clone();
        match act {
            0..=2 => drop(images.inspect(&path)),
            3 | 4 => {
                for row in images.rows() {
                    let _ = images.read(&row);
                }
            }
            5 => drop(handlers::recover_batch(
                &case, &path, None, 0, false, true, None,
            )),
            6 | 7 if path.is_file() => {
                // Mostly what is nearly the same.
                let card = [0, 1, 0, 1, 2, 3][dice.roll(6)];
                story.push_str(&format!("={card}"));
                images.put(place, card);
            }
            8 => images.swing("drive"),
            9 => {
                let _ = scan_deleted_with(&case, None, Backend::Native);
                for row in crate::recovery_scan::viewer_candidates(&case) {
                    let preview = case.join(row["preview_path"].as_str().unwrap());
                    let _ = crate::recovery_scan::ensure_candidate(&case, &preview);
                }
            }
            10 if path.is_file() => {
                let file = fs::File::options().write(true).open(&path).unwrap();
                file.set_modified(std::time::SystemTime::now()).unwrap();
            }
            11 => drop(confirm(&case, &[], &mut |_, _| {})),
            _ => {}
        }
        if every_page {
            images.check_pages(&format!("seed {seed}:{story}"));
        }
        if step % 3 == 2 {
            stated += images.report(&format!("report, seed {seed}:{story}"));
            reports += 1;
        }
    }
    (reports, stated)
}

#[test]
fn a_stated_hash_is_what_the_image_holds_whatever_happened_before() {
    shuffled(1..15, 30, true);
}

/// The same where the system does not show that an image was saved over:
/// a report compares again.
#[test]
fn a_report_states_only_true_hashes_without_a_time_of_change() {
    shuffled(101..106, 30, false);
}

/// The second reading of a bad card saved over a local copy while the first
/// one is unplugged: `a.img` was compared with nothing.
#[test]
fn a_replaced_copy_gives_no_hash_to_the_image_that_was_away() {
    let mut images = Images::new("weak");
    let outer = images.put("drive/card.img", 0);
    let local = images.put("local/card.img", 1);
    let key = |image: &Path| crate::recovery_scan::image_key(image, 0);
    assert_eq!(
        key(&outer),
        key(&local),
        "the test needs a place that is not read"
    );
    images.put("local/card.img", 0);
    images.inspect(&outer).unwrap();
    images.inspect(&local).unwrap();
    images.swing("drive");
    images.put("local/card.img", 1);
    images.inspect(&local).unwrap();
    let row = images.row(NAMES[0]);
    images.read(&row).unwrap();
    assert!(images.report("the second reading") > 0);
    assert!(!crate::card_volume::not_compared(&images.desk.case).is_empty());

    images.swing("drive");
    images.inspect(&outer).unwrap();
    images.report("the first one again");
    let row = images.row(NAMES[0]);
    let id = row["id"].as_str().unwrap().to_owned();
    assert_eq!(ReadOuts::load(&images.desk.case).sha256(&id), None);
    let done = confirm(&images.desk.case, &[], &mut |_, _| {}).unwrap();
    assert!(done.read_again.contains(&id), "{done:?}");
    assert!(images.report("read again") > 0);
    let own = images.cards[0].hash(NAMES[0]);
    assert_eq!(
        ReadOuts::load(&images.desk.case).sha256(&id),
        Some(own.as_str())
    );
}

/// The names of two recordings are exchanged in the image: the bytes at the
/// inode are right, the name is not.
#[test]
fn a_name_the_image_gives_to_another_file_is_not_confirmed() {
    let mut images = Images::new("renamed");
    let image = images.put("card.img", 0);
    images.inspect(&image).unwrap();
    for row in images.rows() {
        images.read(&row).unwrap();
    }
    // As the rows of versions without a card digest are.
    let index = images.desk.case.join("db").join("videos.jsonl");
    let text = fs::read_to_string(&index).unwrap();
    let older = |stamp: Option<String>| {
        let rows = text.lines().map(|line| {
            let mut row: serde_json::Value = serde_json::from_str(line).unwrap();
            let owner = row["listed_source"].as_object_mut().unwrap();
            owner.remove("volume_key");
            if let Some(stamp) = &stamp {
                owner.insert("image_stamp".into(), stamp.as_str().into());
            }
            format!("{row}\n")
        });
        fs::write(&index, rows.collect::<String>()).unwrap();
    };
    older(None);
    assert_eq!(images.report("as inspected"), 2);
    images.put("card.img", 2);
    // Even if nothing else told that the image is another one.
    older(crate::card_volume::image_stamp(&image));
    let done = confirm(&images.desk.case, &[], &mut |_, _| {}).unwrap();
    assert!(
        done.confirmed.is_empty() && done.left.len() == 2,
        "{done:?}"
    );
    assert!(done.left[0].1.contains("다시 검사"), "{done:?}");
    assert_eq!(images.report("renamed"), 0);
}

/// Indexed from the first reading, saved over with the second one, and then
/// read out: the bytes are those of the image, the record is not of it.
#[test]
fn a_record_of_a_replaced_image_is_not_confirmed_until_it_is_indexed_again() {
    let mut images = Images::new("indexed-before");
    let image = images.put("card.img", 0);
    images.inspect(&image).unwrap();
    images.put("card.img", 1);
    for row in images.rows() {
        images.read(&row).unwrap();
    }
    assert_eq!(images.report("not indexed again"), 0);
    let done = confirm(&images.desk.case, &[], &mut |_, _| {}).unwrap();
    assert!(
        done.confirmed.is_empty() && done.left.len() == 2,
        "{done:?}"
    );
    let why = |(_, why): &(String, String)| why.contains("색인한 뒤 이미지가 바뀜");
    assert!(done.left.iter().all(why), "{done:?}");

    images.inspect(&image).unwrap();
    assert_eq!(images.report("indexed again"), 2);
}

/// Nothing is stated without the image, and a file that changed after it
/// was compared is found by the re-hash.
#[test]
fn a_hash_needs_the_image_and_the_file_as_they_were_compared() {
    let mut images = Images::new("needs");
    let image = images.put("drive/card.img", 0);
    images.inspect(&image).unwrap();
    let row = images.row(NAMES[0]);
    images.read(&row).unwrap();
    assert_eq!(images.report("at hand"), 1);
    let id = row["id"].as_str().unwrap();
    let hash = images.cards[0].hash(NAMES[0]);
    images.swing("drive");
    assert_eq!(images.report("away"), 0);
    // A sign-off of the comparison can still be checked.
    let read_outs = ReadOuts::load(&images.desk.case);
    assert!(read_outs.was_confirmed(id, &hash));
    images.swing("drive");
    assert_eq!(images.report("back"), 1);

    let path = Path::new(row["source_path"].as_str().unwrap());
    fs::write(path, twin(&images.cards[0].files[0].1)).unwrap();
    assert_eq!(ReadOuts::load(&images.desk.case).sha256(id), None);
    let checks = crate::anomaly::scan_case(&images.desk.case, true)
        .unwrap()
        .checks;
    let check = checks.iter().find(|check| check.id == id).unwrap();
    assert_eq!(check.status, "mismatch");
    assert_eq!(images.report("changed"), 0);
}
