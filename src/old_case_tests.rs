//! A case made by 4152b10 (one AVI in a FAT32 image: listed, read out,
//! checked, proxied, reviewed) opened by this version. Whatever that
//! version showed is still shown, and what this one holds back returns
//! when the file was compared with the image.

use crate::cli::handlers;
use crate::fatfs::tests::Fat32Builder;
use crate::read_out::{ReadOuts, confirm};
use std::fs;
use std::path::{Path, PathBuf};

const VIDEO: &[u8] = include_bytes!("../tests/fixtures/case-of-4152b10/video.avi");

struct OldCase {
    root: PathBuf,
    /// Where the case is now; it was made at `case`.
    at: PathBuf,
}

impl Drop for OldCase {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn card(video: &[u8]) -> Vec<u8> {
    let mut card = Fat32Builder::new(1, 70_000);
    card.skip_to(9_000);
    card.add_file(2, "REC_0001.AVI", video);
    card.build()
}

impl OldCase {
    /// The recorded files at a place of their own; the chains are written
    /// anew, as the paths are part of them.
    fn open(name: &str) -> Self {
        let root = crate::util::unique_dir(&std::env::temp_dir().join(format!("ft-old-{name}")));
        let root = crate::util::canonicalize_display(&root).unwrap();
        let at = root.join("case");
        let old = Self { root, at };
        fs::write(old.image(), card(VIDEO)).unwrap();
        let recorded =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/case-of-4152b10/case");
        for rel in [
            "case.json",
            "db/videos.jsonl",
            "db/video_index.json",
            "db/filesystem/tsk-files-1798560000.jsonl",
            "db/filesystem/tsk-inspection-1798560000.json",
            "evidence/logs/tsk-audit.jsonl",
            "evidence/logs/validation-log.jsonl",
            "artifacts/proxies/proxy-log.jsonl",
        ] {
            let text = fs::read_to_string(recorded.join(rel)).unwrap();
            let to = old.case().join(rel);
            fs::create_dir_all(to.parent().unwrap()).unwrap();
            if rel.ends_with(".json") {
                let mut value: serde_json::Value = serde_json::from_str(&text).unwrap();
                old.place(&mut value);
                if value["inspected_unix"].is_u64() {
                    // After the image was written, which was just now.
                    value["inspected_unix"] = (crate::util::now_unix().unwrap() + 2).into();
                }
                fs::write(to, value.to_string()).unwrap();
                continue;
            }
            let mut plain = String::new();
            for line in text.lines() {
                let mut value: serde_json::Value = serde_json::from_str(line).unwrap();
                old.place(&mut value);
                if rel.starts_with("db/") {
                    plain.push_str(&format!("{value}\n"));
                    continue;
                }
                for field in ["previous_entry_sha256", "entry_sha256"] {
                    value.as_object_mut().unwrap().remove(field);
                }
                crate::audit::append_chained_jsonl(&to, &value.to_string()).unwrap();
            }
            if !plain.is_empty() {
                fs::write(to, plain).unwrap();
            }
        }
        let paths = fs::read_to_string(recorded.join("db/video_paths.tsv")).unwrap();
        let paths = paths.replace("@ROOT@", &crate::audit::path_string(&old.root));
        fs::write(old.case().join("db").join("video_paths.tsv"), paths).unwrap();
        let db = old.case().join("db").join("case.db");
        fs::copy(recorded.join("db/case.db"), &db).unwrap();
        old.place_database(&db);
        for (from, to) in [
            ("artifacts/proxies/proxy.mp4", old.proxy()),
            ("review/thumbs/vid_000001.jpg", old.thumbnail()),
            (
                "review/thumbs/vid_000001.jpg.sha256",
                old.thumbnail().with_extension("jpg.sha256"),
            ),
        ] {
            fs::create_dir_all(to.parent().unwrap()).unwrap();
            fs::copy(recorded.join(from), to).unwrap();
        }
        fs::create_dir_all(old.video().parent().unwrap()).unwrap();
        fs::write(old.video(), VIDEO).unwrap();
        old
    }

    fn place(&self, value: &mut serde_json::Value) {
        match value {
            serde_json::Value::String(text) if text.starts_with("@ROOT@") => {
                let name = text.rsplit('/').next().unwrap().to_owned();
                *text = if name.starts_with("proxy_vid") {
                    crate::audit::path_string(&self.proxy())
                } else {
                    let rel = text["@ROOT@/".len()..].split('/');
                    crate::audit::path_string(
                        &rel.fold(self.root.clone(), |to, part| to.join(part)),
                    )
                };
            }
            serde_json::Value::String(text) => {
                *text = text.replace("@ROOT@", &crate::audit::path_string(&self.root));
            }
            serde_json::Value::Array(all) => all.iter_mut().for_each(|value| self.place(value)),
            serde_json::Value::Object(all) => {
                all.values_mut().for_each(|value| self.place(value));
            }
            _ => {}
        }
    }

    fn place_database(&self, db: &Path) {
        let db = rusqlite::Connection::open(db).unwrap();
        for (table, column) in [
            ("scan_runs", "source_path"),
            ("videos", "source_path"),
            ("videos", "file_url"),
            ("videos", "record_json"),
            ("evidence_sources", "path"),
            ("jobs", "subject_path"),
        ] {
            let cells: Vec<(i64, String)> = db
                .prepare(&format!("SELECT rowid, {column} FROM {table}"))
                .unwrap()
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            for (rowid, text) in cells {
                let mut value = serde_json::from_str(&text).unwrap_or_else(|_| text.into());
                self.place(&mut value);
                let text = value
                    .as_str()
                    .map_or_else(|| value.to_string(), str::to_owned);
                let sql = format!("UPDATE {table} SET {column} = ?1 WHERE rowid = ?2");
                db.execute(&sql, rusqlite::params![text, rowid]).unwrap();
            }
        }
    }

    fn case(&self) -> PathBuf {
        self.at.clone()
    }

    fn move_to(&mut self, name: &str) {
        let to = self.root.join(name);
        fs::create_dir_all(to.parent().unwrap()).unwrap();
        fs::rename(&self.at, &to).unwrap();
        self.at = to;
    }

    fn image(&self) -> PathBuf {
        self.root.join("card.img")
    }

    fn video(&self) -> PathBuf {
        self.case()
            .join("artifacts")
            .join("extracted")
            .join("REC_0001.AVI")
    }

    fn proxy(&self) -> PathBuf {
        let made_of = self.root.join("case").join("artifacts").join("extracted");
        let hash = crate::artifacts::source_hash8(&made_of.join("REC_0001.AVI"));
        let name = format!("proxy_vid_000001_{hash}.mp4");
        self.case().join("artifacts").join("proxies").join(name)
    }

    fn thumbnail(&self) -> PathBuf {
        self.case()
            .join("review")
            .join("thumbs")
            .join("vid_000001.jpg")
    }

    fn row(&self) -> serde_json::Value {
        let (mut rows, _) = crate::scan::index_values(&self.case()).unwrap();
        assert_eq!(rows.len(), 1);
        rows.remove(0)
    }

    /// Everything the older version did with the video.
    fn shows_the_video(&self) {
        let (case, row) = (self.case(), self.row());
        assert_eq!(row["id"], "vid_000001");
        assert!(crate::lazy_extract::ensure_materialized(&case, &self.video()).unwrap());
        assert_eq!(fs::read(self.video()).unwrap(), VIDEO);
        // What a browser cannot play is played from the proxy it has.
        let proxies = crate::artifacts::existing_proxies(&case, "vid_000001");
        assert_eq!(proxies.len(), 1);
        assert_eq!(proxies[0].file_name(), self.proxy().file_name());
        let index = serde_json::json!({ "videos": [row] });
        assert_eq!(crate::artifacts::indexed_proxies(&case, &index).len(), 1);
        assert!(crate::video_export::indexed_thumbnail(
            &row,
            &self.thumbnail(),
            &mut Default::default()
        ));
        let read_outs = ReadOuts::load(&case);
        assert!(!read_outs.foreign("vid_000001"));
        assert_eq!(
            crate::card_volume::not_compared(&case),
            Vec::<String>::new()
        );

        // Marks, review, report and package.
        let marks = self.root.join("marks.json");
        let mark = serde_json::json!({"schema_version": 1, "marks": [
            {"id": "vid_000001", "status": "important", "marked_unix": 1_798_560_400, "note": "본 것"}
        ]});
        fs::write(&marks, mark.to_string()).unwrap();
        handlers::import_marks(&case, &marks).unwrap();
        handlers::make_review(&case, false, false).unwrap();
        let bundle = fs::read_to_string(case.join("review").join("data-bundle.js")).unwrap();
        assert!(bundle.contains(self.proxy().file_name().unwrap().to_str().unwrap()));
        assert!(bundle.contains("본 것"));
        handlers::make_report(&case, true, false, None).unwrap();
        handlers::package_case_with_pending(&case, Default::default(), false, None).unwrap();
    }

    fn rehash(&self) -> String {
        let scan = crate::anomaly::scan_case(&self.case(), true).unwrap();
        scan.checks[0].status.to_string()
    }
}

#[test]
fn a_case_of_an_older_version_shows_what_it_showed() {
    let old = OldCase::open("shows");
    assert_eq!(old.rehash(), "no-recorded-hash");
    assert!(ReadOuts::load(&old.case()).sha256("vid_000001").is_none());

    // The one thing held back returns without moving a file by hand: on
    // request, or with the next review or report.
    let other = OldCase::open("shows-first");
    other.shows_the_video();
    assert_eq!(other.rehash(), "match");
    let done = confirm(&old.case(), &[], &mut |_, _| {}).unwrap();
    assert_eq!(done.confirmed, ["vid_000001"], "{done:?}");
    assert_eq!(old.rehash(), "match");
    old.shows_the_video();

    // Inspected again, as the image of the same card.
    crate::native_image::inspect(&old.case(), &old.image(), None, 1000).unwrap();
    handlers::index_image_files(&old.case()).unwrap();
    assert_eq!(old.rehash(), "match");
    old.shows_the_video();
}

#[test]
fn a_batch_confirms_what_an_older_version_read_out() {
    let old = OldCase::open("batch");
    handlers::recover_batch(&old.case(), &old.image(), None, 0, false, true, None).unwrap();
    assert_eq!(old.rehash(), "match");
    old.shows_the_video();
}

/// An older version could leave the file of one card at the path of the
/// record of another.
#[test]
fn a_file_of_another_card_is_replaced_on_request() {
    let old = OldCase::open("mixed");
    let mut own = VIDEO.to_vec();
    own[6_000] ^= 1;
    fs::write(old.image(), card(&own)).unwrap();
    let confirm = || confirm(&old.case(), &[], &mut |_, _| {}).unwrap();
    // The image may be the wrong one as well as the file.
    let left = confirm().left;
    assert!(left[0].1.contains("다시 검사"), "{left:?}");
    assert_eq!(fs::read(old.video()).unwrap(), VIDEO);
    assert_eq!(old.rehash(), "no-recorded-hash");

    crate::native_image::inspect(&old.case(), &old.image(), None, 1000).unwrap();
    handlers::index_image_files(&old.case()).unwrap();
    let done = confirm();
    assert_eq!(done.read_again, ["vid_000001"], "{done:?}");
    assert_eq!(fs::read(old.video()).unwrap(), own);
    assert_eq!(old.rehash(), "match");
    // The proxy was made of the other file.
    assert!(crate::artifacts::existing_proxies(&old.case(), "vid_000001").is_empty());
}

#[test]
fn a_moved_case_of_an_older_version_shows_what_it_showed() {
    let mut old = OldCase::open("moved");
    old.move_to("새 이름");
    old.shows_the_video();
    assert_eq!(old.rehash(), "match");
    let report = |redact: bool| {
        handlers::make_report(&old.case(), false, redact, None).unwrap();
        let html = old.case().join("reports").join("case-report.html");
        let html = fs::read_to_string(html).unwrap();
        let at = html.find("케이스 폴더가 옮겨짐").unwrap();
        html[at..].chars().take(200).collect::<String>()
    };
    assert!(report(false).contains("새 이름"));
    assert!(!report(true).contains("이름"));
    old.move_to("보관함/2026/사건 (2)");
    // Without its image as well, but for the hash.
    fs::remove_file(old.image()).unwrap();
    old.shows_the_video();
    fs::write(old.video(), b"exchanged").unwrap();
    assert_eq!(old.rehash(), "mismatch");
    assert!(ReadOuts::load(&old.case()).sha256("vid_000001").is_none());
    fs::remove_file(old.video()).unwrap();
    let read_outs = ReadOuts::load(&old.case()).to_json();
    assert_eq!(read_outs["vid_000001"]["unconfirmed"], "꺼낸 파일이 없음");
}
