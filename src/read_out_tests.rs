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

/// The name an index gives an image: a temporary folder may be reached by a
/// link or, on Windows, by a short name.
fn listed_name(image: &Path) -> String {
    let image = crate::util::canonicalize_display(image).unwrap();
    image_name(&image.to_string_lossy())
}

/// The image files of a desk and what each one holds.
struct Images {
    desk: Desk,
    root: PathBuf,
    cards: [Card; 4],
    /// By the name an index gives the image.
    at: HashMap<String, usize>,
    /// Which card each row was last indexed from.
    indexed: std::cell::RefCell<HashMap<String, usize>>,
}

impl Images {
    fn new(name: &str) -> Self {
        let desk = Desk::new(name);
        Self {
            root: desk.root.clone(),
            desk,
            cards: cards(),
            at: HashMap::new(),
            indexed: Default::default(),
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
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
        self.at.insert(listed_name(&path), card);
        path
    }

    /// Renames the folder of the case, or puts it into another one.
    fn move_case(&mut self, name: &str) {
        let to = self.root.join(name);
        fs::create_dir_all(to.parent().unwrap()).unwrap();
        fs::rename(&self.desk.case, &to).unwrap();
        self.desk.case = to;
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
        self.note_indexed(image);
        Ok(())
    }

    fn note_indexed(&self, image: &Path) {
        let name = listed_name(image);
        let mut noted = 0;
        for row in self.rows() {
            if row["listed_source"]["image_path"] == name.as_str() {
                let id = row["id"].as_str().unwrap().to_owned();
                self.indexed.borrow_mut().insert(id, self.at[&name]);
                noted += 1;
            }
        }
        assert!(noted > 0, "no row is of {name}");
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
fn shuffled(seeds: std::ops::Range<u64>, steps: usize, change_time: bool, moves: bool) {
    let (reports, stated) = std::thread::scope(|scope| {
        let runs: Vec<_> = seeds
            .map(|seed| {
                scope.spawn(move || {
                    NO_CHANGE_TIME.set(!change_time);
                    one_order(seed, steps, change_time, moves)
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
fn one_order(seed: u64, steps: usize, every_page: bool, moves: bool) -> (usize, usize) {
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
        if moves && step % 4 == 3 {
            story.push_str(" move");
            images.move_case(["사건 (1)", "보관/2026/사건", "case"][step / 4 % 3]);
        }
        let place = PLACES[dice.roll(4)];
        let path = images.path(place);
        let act = dice.roll(14);
        story.push_str(&format!(" {act}@{place}"));
        let case = images.desk.case.clone();
        let mut flipped = None;
        match act {
            0..=2 => drop(images.inspect(&path)),
            3 | 4 => {
                for row in images.rows() {
                    let _ = images.read(&row);
                }
            }
            5 => drop(handlers::forensic::recover_batch_run(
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
            12 | 13 => {
                // A file that was read out is lost, or one byte of it.
                let mut files: Vec<_> = images
                    .rows()
                    .iter()
                    .map(|row| PathBuf::from(row["source_path"].as_str().unwrap()))
                    .collect();
                files.retain(|file| file.is_file());
                if !files.is_empty() {
                    let file = &files[dice.roll(files.len())];
                    if act == 12 {
                        fs::remove_file(file).unwrap();
                    } else {
                        let mut bytes = fs::read(file).unwrap();
                        let at = dice.roll(bytes.len());
                        bytes[at] ^= 1;
                        fs::write(file, bytes).unwrap();
                        flipped = Some(file.clone());
                    }
                }
            }
            _ => {}
        }
        if every_page {
            images.check_pages(&format!("seed {seed}:{story}"));
        }
        // Whatever else happened before, a byte that is changed now shows.
        if let Some(file) = flipped {
            let before = ReadOuts::load(&case);
            let scan = crate::anomaly::scan_case(&case, true).unwrap();
            for row in images.rows() {
                let id = row["id"].as_str().unwrap();
                if Path::new(row["source_path"].as_str().unwrap()) == file
                    && before.last.contains_key(id)
                {
                    let check = scan.checks.iter().find(|check| check.id == id).unwrap();
                    assert_eq!(check.status, "mismatch", "seed {seed}:{story}");
                }
            }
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
    shuffled(1..15, 30, true, false);
}

/// The same where the system does not show that an image was saved over:
/// a report compares again.
#[test]
fn a_report_states_only_true_hashes_without_a_time_of_change() {
    shuffled(101..106, 30, false, false);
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
    // The two cards differ at a place no digest reads: nothing shows it.
    let why = |(_, why): &(String, String)| why.contains("내용이 바뀌었는지는 모름");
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

/// A read-out file that is changed after it was confirmed and signed is
/// found by the report, with the image at hand or not.
#[test]
fn a_changed_file_is_a_mismatch_and_a_change_after_the_sign_off() {
    let mut images = Images::new("tampered");
    let image = images.put("drive/card.img", 0);
    images.inspect(&image).unwrap();
    let row = images.row(NAMES[0]);
    let id = row["id"].as_str().unwrap();
    images.read(&row).unwrap();
    let case = &images.desk.case;
    let marks = images.path("marks.json");
    let mark = serde_json::json!({
        "schema_version": 1,
        "case_id": crate::selection::read_case_id(case).unwrap(),
        "marks": [{"id": id, "status": "important", "marked_unix": 1_798_560_400}],
    });
    fs::write(&marks, mark.to_string()).unwrap();
    handlers::import_marks(case, &marks).unwrap();
    assert_eq!(images.report("before"), 1);
    let signoff = crate::report::Signoff::build_v4(case, "시험자", 1_798_560_500).unwrap();
    crate::report::record_signoff_audit(case, &signoff).unwrap();
    let signed = images.path("signoff.json");
    fs::write(&signed, &signoff.text).unwrap();

    let path = Path::new(row["source_path"].as_str().unwrap());
    fs::write(path, twin(&images.cards[0].files[0].1)).unwrap();
    for away in [false, true] {
        if away {
            images.swing("drive");
        }
        handlers::make_report(case, true, false, Some(&signed)).unwrap();
        let scan = crate::anomaly::scan_case(case, true).unwrap();
        let check = scan.checks.iter().find(|check| check.id == id).unwrap();
        assert_eq!(check.status, "mismatch", "away: {away}");
        let kind = "hash-revalidation-mismatch";
        assert!(scan.findings.iter().any(|found| found.kind == kind));
        let html = fs::read_to_string(case.join("reports").join("case-report.html")).unwrap();
        assert!(html.contains("서명 후 파일이 바뀜"), "away: {away}");
        assert_eq!(images.check_pages("changed"), 0);
    }
}

/// What the log says of a file that is gone is not stated any more.
#[test]
fn a_lost_file_has_no_hash_in_any_table() {
    let mut images = Images::new("lost");
    let image = images.put("card.img", 1);
    images.inspect(&image).unwrap();
    let row = images.row(NAMES[0]);
    let id = row["id"].as_str().unwrap();
    images.read(&row).unwrap();
    assert_eq!(images.report("read out"), 1);
    images.put("card.img", 0);
    images.inspect(&image).unwrap();
    let file = row["source_path"].as_str().unwrap();
    fs::remove_file(file).unwrap();
    assert_eq!(images.report("lost"), 0);
    let read_outs = ReadOuts::load(&images.desk.case).to_json();
    for name in [id, &format!("path:{file}")] {
        let why = &read_outs[name]["unconfirmed"];
        assert_eq!(why, "꺼낸 파일이 없음", "{name}: {read_outs}");
    }
}

/// The one button that helps when the image changed.
#[test]
fn a_changed_image_is_indexed_again_on_request() {
    let mut images = Images::new("reindex");
    let image = images.put("card.img", 0);
    images.inspect(&image).unwrap();
    for row in images.rows() {
        images.read(&row).unwrap();
    }
    assert_eq!(images.report("indexed"), 2);
    let ids = |images: &Images| -> Vec<_> {
        let rows = images.rows();
        rows.iter().map(|row| row["id"].clone()).collect()
    };
    let before = ids(&images);
    // Set read-only, or copied back: other times, the same content.
    let writable = fs::metadata(&image).unwrap().permissions();
    let mut mode = writable.clone();
    mode.set_readonly(true);
    fs::set_permissions(&image, mode).unwrap();
    assert_eq!(images.report("read-only"), 2);
    fs::set_permissions(&image, writable).unwrap();
    images.put("card.img", 0);
    assert_eq!(images.report("copied back"), 2);
    images.put("card.img", 3);
    let case = &images.desk.case;
    assert_eq!(images.report("replaced"), 0);
    let read_outs = ReadOuts::load(case).to_json();
    let state = &read_outs[before[0].as_str().unwrap()];
    assert_eq!(state["stale"], true);
    let why = state["unconfirmed"].as_str().unwrap();
    assert!(why.contains("색인한 뒤 이미지가 바뀜"), "{why}");
    assert_eq!(stale_images(case).len(), 1);
    handlers::confirm_read_outs(case, &[], false).unwrap();
    assert_eq!(images.check_pages("only compared"), 0);
    handlers::confirm_read_outs(case, &[], true).unwrap();
    images.note_indexed(&image);
    for row in images.rows() {
        let _ = images.read(&row);
    }
    // The records of the card that is gone stay, without a hash; there is
    // nothing left to index.
    assert!(stale_images(case).is_empty());
    assert_eq!(images.report("indexed again"), 2);
    assert_eq!(images.rows().len(), 4);
}

/// The case is opened by another name of its folder than it was made by.
#[cfg(unix)]
#[test]
fn a_case_reached_by_another_name_keeps_its_hashes() {
    let mut images = Images::new("linked");
    let image = images.put("card.img", 0);
    images.inspect(&image).unwrap();
    let real = images.desk.case.clone();
    let link = images.path("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    scan_deleted_with(&link, None, Backend::Native).unwrap();
    let find = crate::recovery_scan::viewer_candidates(&link)[0].clone();
    let preview = find["preview_path"].as_str().unwrap();
    crate::recovery_scan::ensure_candidate(&link, &link.join(preview)).unwrap();
    images.read(&images.row(NAMES[0])).unwrap();
    for case in [&link, &real] {
        settle(case, true);
        let read_outs = ReadOuts::load(case).to_json();
        images.check(&read_outs, "linked");
        for id in [&find["id"], &images.row(NAMES[0])["id"]] {
            let state = &read_outs[id.as_str().unwrap()];
            assert!(state["sha256"].is_string(), "{id} by {case:?}: {read_outs}");
        }
    }
}

/// The index and the log of the read-outs.
fn recorded(case: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    [
        "db/videos.jsonl",
        "db/video_index.json",
        "evidence/logs/tsk-audit.jsonl",
    ]
    .iter()
    .map(|rel| (PathBuf::from(rel), fs::read(case.join(rel)).unwrap()))
    .collect()
}

/// A card whose two recordings and deleted one were read out and confirmed.
fn read_out_case(name: &str) -> Images {
    let mut images = Images::new(name);
    let image = images.put("card.img", 0);
    images.inspect(&image).unwrap();
    for row in images.rows() {
        assert!(images.read(&row).unwrap());
    }
    let case = images.desk.case.clone();
    scan_deleted_with(&case, None, Backend::Native).unwrap();
    for row in crate::recovery_scan::viewer_candidates(&case) {
        let preview = case.join(row["preview_path"].as_str().unwrap());
        assert!(crate::recovery_scan::ensure_candidate(&case, &preview).unwrap());
    }
    settle(&case, false);
    assert_eq!(images.check_pages("made"), 3);
    images
}

#[test]
fn a_moved_case_keeps_what_was_read_out() {
    let mut images = read_out_case("moved");
    let before = images.rows();
    let logs = recorded(&images.desk.case);
    for (name, unplugged) in [("이름 바꿈", false), ("다른 곳/2026 (2)/사건", true)] {
        images.move_case(name);
        let case = images.desk.case.clone();
        // Nothing has to be read out of the image or compared again.
        assert_eq!(
            images.check_pages(name),
            3,
            "{:?}",
            ReadOuts::load(&case).to_json()
        );
        for (row, old) in images.rows().iter().zip(&before) {
            assert_eq!(row["id"], old["id"]);
            let path = Path::new(row["source_path"].as_str().unwrap());
            assert!(path.starts_with(&case) && path.is_file(), "{row}");
            let selector = row["id"].as_str().unwrap();
            let found = crate::video_export::resolve_video_source(&case, selector);
            assert_eq!(found.as_deref(), Ok(path));
        }
        if unplugged {
            fs::rename(images.path("card.img"), images.path("away.img")).unwrap();
            for row in images.rows() {
                assert!(images.read(&row).unwrap(), "{row}");
            }
            fs::rename(images.path("away.img"), images.path("card.img")).unwrap();
        }
        assert_eq!(recorded(&case), logs, "opening rewrites no record");
    }
    // Indexed again at the new place: the same records.
    images.inspect(&images.path("card.img")).unwrap();
    let ids = |rows: &[serde_json::Value]| -> Vec<_> {
        rows.iter().map(|row| row["id"].clone()).collect()
    };
    assert_eq!(ids(&images.rows()), ids(&before));
    assert_eq!(images.report("moved"), 3);
}

/// A raw image made of an E01 set lies in the case and moves with it.
#[test]
fn an_image_in_the_case_moves_with_it() {
    let mut images = Images::new("moved-image");
    let image = images.put("case/evidence/images/card.raw", 0);
    images.inspect(&image).unwrap();
    let row = images.row(NAMES[0]);
    let (id, hash) = (row["id"].as_str().unwrap(), images.cards[0].hash(NAMES[0]));
    images.read(&row).unwrap();
    settle(&images.desk.case, false);
    images.move_case("옮긴 사건");
    let case = images.desk.case.clone();
    assert_eq!(ReadOuts::load(&case).sha256(id), Some(&*hash));
    // Compared with it there, not only remembered.
    let file = PathBuf::from(images.row(NAMES[0])["source_path"].as_str().unwrap());
    let own = fs::read(&file).unwrap();
    fs::write(&file, twin(&own)).unwrap();
    settle(&case, true);
    assert_eq!(ReadOuts::load(&case).sha256(id), None);
    fs::write(&file, own).unwrap();
    settle(&case, true);
    assert_eq!(ReadOuts::load(&case).sha256(id), Some(&*hash));
}

#[test]
fn a_file_missing_or_exchanged_in_a_moved_case_is_said_so() {
    let mut images = read_out_case("moved-lost");
    images.move_case("옮긴 사건");
    let case = images.desk.case.clone();
    let rows = images.rows();
    let file = |at: usize| PathBuf::from(rows[at]["source_path"].as_str().unwrap());
    fs::remove_file(file(0)).unwrap();
    // The same size, one byte exchanged.
    fs::write(file(1), twin(&fs::read(file(1)).unwrap())).unwrap();
    fs::remove_file(images.path("card.img")).unwrap();
    assert_eq!(images.check_pages("lost and exchanged"), 0);
    let read_outs = ReadOuts::load(&case).to_json();
    let why = |at: usize| read_outs[rows[at]["id"].as_str().unwrap()]["unconfirmed"].clone();
    // The other file is not opened for the record.
    for at in [0, 1] {
        assert_eq!(why(at), "꺼낸 파일이 없음");
        let id = rows[at]["id"].as_str().unwrap();
        assert!(crate::video_export::resolve_video_source(&case, id).is_err());
    }
    let checks = crate::anomaly::scan_case(&case, true).unwrap().checks;
    let status = |at: usize| {
        let check = checks.iter().find(|check| rows[at]["id"] == check.id);
        check.unwrap().status.to_string()
    };
    assert_ne!(status(0), "match");
    assert_ne!(status(1), "match");
    handlers::make_report(&case, false, false, None).unwrap();
    let report = fs::read_to_string(case.join("reports").join("case-report.html")).unwrap();
    assert!(report.contains("영상 1개는 기록된 자리의 파일이 없거나 다르고"));
}

/// The folder was copied, and the first one worked on: each case has its own
/// files.
#[test]
fn a_copied_case_does_not_read_the_files_of_the_first() {
    let mut images = read_out_case("copied");
    let first = images.desk.case.clone();
    images.move_case("사본");
    let copy = images.desk.case.clone();
    // Something else is where the case was.
    let row = images.row(NAMES[0]);
    let own = PathBuf::from(row["source_path"].as_str().unwrap());
    let there = first.join(own.strip_prefix(&copy).unwrap());
    fs::create_dir_all(there.parent().unwrap()).unwrap();
    fs::write(&there, b"of another case").unwrap();
    assert!(own.starts_with(&copy), "{row}");
    assert_eq!(images.check_pages("copied"), 3);
    fs::remove_file(&own).unwrap();
    assert_eq!(images.check_pages("copied and lost"), 2);
}

/// A folder that leads out of the case is not followed for a moved record.
#[cfg(unix)]
#[test]
fn a_moved_case_opens_nothing_outside_itself() {
    let mut images = read_out_case("moved-out");
    let extracted = Path::new("artifacts").join("extracted");
    images.move_case("옮김");
    let case = images.desk.case.clone();
    let outside = images.path("outside");
    fs::rename(case.join(&extracted), &outside).unwrap();
    std::os::unix::fs::symlink(&outside, case.join(&extracted)).unwrap();
    let id = images.rows()[0]["id"].as_str().unwrap().to_owned();
    assert!(crate::video_export::resolve_video_source(&case, &id).is_err());
    assert_eq!(images.check_pages("led out"), 1);
}

#[test]
fn a_stated_hash_is_what_the_image_holds_wherever_the_case_is() {
    shuffled(301..309, 30, true, true);
}
