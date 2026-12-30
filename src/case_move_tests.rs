//! What the records of a case are read as once its folder is not where they
//! were made: the same file only when that is proven, else what they say.

use crate::cli::handlers;
use crate::util::canonicalize_display;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};

/// Two cases with files of one name and size, and evidence outside them.
struct Place(PathBuf);

impl Drop for Place {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const FILE: &str = "evidence/files/REC.mp4";
const OURS: &str = "recording of ours";
const OTHER: &str = "recording, others";

fn sha(text: &str) -> String {
    crate::sha256::digest_bytes(text.as_bytes())
}

fn write(at: &Path, rel: &str, text: &str) -> PathBuf {
    let path = crate::audit::join_rel(at, rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, text).unwrap();
    path
}

fn text(path: &Path) -> String {
    crate::audit::path_string(path)
}

fn log(case: &Path, lane: &str, entry: Value) {
    let lane = crate::audit::join_rel(case, lane);
    crate::audit::append_chained_jsonl(&lane, &entry.to_string()).unwrap();
}

fn lane(case: &Path, lane: &str) -> Vec<Value> {
    let lane = crate::audit::join_rel(case, lane);
    crate::audit::read_lane_rows(&lane).unwrap().usable_values()
}

const CARVED: &str = "artifacts/carved/carve-log.jsonl";
const CHECKED: &str = "evidence/logs/validation-log.jsonl";

fn rows(case: &Path) -> Vec<Value> {
    crate::scan::index_values(case).unwrap().0
}

fn scan(case: &Path, folder: &Path, hash_files: bool) {
    let options = crate::model::ScanOptions {
        hash_files,
        use_ffprobe: false,
        ..Default::default()
    };
    let resume = crate::checkpoint::ResumeMode::Disabled;
    crate::scan::scan_folder(case, folder, &options, resume, None).unwrap();
}

fn found(case: &Path, selector: &str) -> Result<PathBuf, String> {
    crate::video_export::resolve_video_source(case, selector)
}

impl Place {
    fn new(name: &str) -> Self {
        let root = crate::util::unique_dir(&std::env::temp_dir().join(format!("ft-move-{name}")));
        Self(canonicalize_display(&root).unwrap())
    }

    /// A case at `name` with one indexed file.
    fn case(&self, name: &str, file: &str, hash: bool) -> PathBuf {
        let case = self.0.join(name);
        handlers::init_case(&case, &handlers::InitCaseOptions::default()).unwrap();
        let file = write(&case, FILE, file);
        scan(&case, file.parent().unwrap(), hash);
        case
    }

    fn rename(&self, from: &Path, to: &str) -> PathBuf {
        let to = self.0.join(to);
        fs::create_dir_all(to.parent().unwrap()).unwrap();
        fs::rename(from, &to).unwrap();
        to
    }

    /// A case that was moved, and another one where it was.
    fn replaced(name: &str, hash: bool) -> (Self, PathBuf, PathBuf) {
        let place = Self::new(name);
        let case = place.case("case", OURS, hash);
        let clip = write(&case, "artifacts/carved/a.avi", "carved");
        let clip = json!({"event": "carve-file", "id": "carve_1", "output_path": text(&clip), "sha256": sha("carved")});
        log(&case, CARVED, clip);
        let moved = place.rename(&case, "moved");
        let other = place.case("case", OTHER, true);
        (place, moved, other)
    }
}

/// Reported: the hash of a file of another case stood in the report beside
/// the path of ours.
#[test]
fn a_file_checked_where_the_case_was_is_not_taken_for_ours() {
    for hash in [false, true] {
        let (_place, case, other) = Place::replaced("checked", hash);
        let theirs = crate::audit::join_rel(&other, FILE);
        let options = crate::validation::ValidationOptions::default();
        let checked = crate::validation::validate_artifact(&case, &text(&theirs), &options);
        assert_eq!(checked.unwrap().target_sha256, sha(OTHER));
        let entry = lane(&case, CHECKED).pop().unwrap();
        assert_eq!(entry["target_path"], text(&theirs), "hashed: {hash}");
        let row = &rows(&case)[0];
        if hash {
            assert_eq!(
                row["source_path"],
                text(&crate::audit::join_rel(&case, FILE))
            );
        } else {
            assert_eq!(row["source_path"], text(&theirs), "nothing says it is ours");
        }
        handlers::make_report(&case, false, false, None).unwrap();
        let report = fs::read_to_string(case.join("reports").join("case-report.html")).unwrap();
        let log = report
            .lines()
            .filter(|line| line.contains(&sha(OTHER)) && line.contains("validate-artifact"));
        for line in log {
            assert!(!line.contains(&format!(
                "\"target_path\":{}",
                json!(text(&crate::audit::join_rel(&case, FILE)))
            )));
        }
    }
}

/// Reported: merged records of the case that is there now.
#[test]
fn a_record_merged_from_the_case_that_is_there_keeps_its_file() {
    let (_place, case, other) = Place::replaced("merged", true);
    let extra = write(&other, "evidence/more/NEW.mp4", "theirs only");
    write(&case, "evidence/more/NEW.mp4", "a file of ours");
    scan(&other, extra.parent().unwrap(), true);
    crate::case_merge::merge_cases(&case, std::slice::from_ref(&other)).unwrap();
    let merged = rows(&case);
    let row = merged
        .iter()
        .find(|row| row["sha256"] == sha("theirs only"))
        .unwrap();
    assert_eq!(row["source_path"], text(&extra));
    let id = row["id"].as_str().unwrap();
    assert_eq!(found(&case, id), Ok(extra));
}

/// Reported: evidence that was indexed where the case had been was read from
/// a file in the case, and the next scan wrote that path into the index.
#[test]
fn new_evidence_where_the_case_was_is_read_there_and_stays_so_in_the_index() {
    let (place, case, other) = Place::replaced("new", true);
    let new = write(&other, "evidence/new/NEW.mp4", "new evidence");
    write(&case, "evidence/new/NEW.mp4", "another file");
    scan(&case, new.parent().unwrap(), true);
    let row = |case: &Path| {
        let rows = rows(case);
        let row = rows.iter().find(|row| row["sha256"] == sha("new evidence"));
        row.unwrap().clone()
    };
    let id = row(&case)["id"].as_str().unwrap().to_owned();
    assert_eq!(found(&case, &id), Ok(new.clone()));

    // An unrelated scan carries every record on as it was written.
    let index = || fs::read_to_string(case.join("db").join("videos.jsonl")).unwrap();
    let line = |id: &str| {
        let index = index();
        let line = index
            .lines()
            .find(|line| line.contains(&format!("\"{id}\"")));
        line.unwrap().to_owned()
    };
    let before = [line("vid_000001"), line(&id)];
    let unrelated = write(&place.0, "drive/x.mp4", "unrelated");
    scan(&case, unrelated.parent().unwrap(), true);
    assert_eq!([line("vid_000001"), line(&id)], before);
    assert_eq!(found(&case, &id), Ok(new.clone()));

    // Detached: said to be missing, not read from the file in the case.
    fs::remove_file(&new).unwrap();
    assert!(found(&case, &id).is_err());
    assert_eq!(row(&case)["source_path"], text(&new));
}

/// Reported: a file outside the audit chain, or a line that is not part of
/// it, turned a record to another file.
#[test]
fn nothing_planted_turns_a_record_to_another_file() {
    let place = Place::new("planted");
    let case = place.0.join("case");
    handlers::init_case(&case, &handlers::InitCaseOptions::default()).unwrap();
    let real = write(&place.0, "ev/evidence/REC.mp4", OURS);
    scan(&case, real.parent().unwrap(), true);
    let entry = json!({"event": "validate-artifact", "target_path": text(&real), "target_sha256": sha(OURS)});
    log(&case, CHECKED, entry);
    write(&case, "evidence/REC.mp4", OTHER);
    write(&case, "REC.mp4", OTHER);
    for root in [place.0.join("ev"), place.0.join("ev").join("evidence")] {
        let listing = root.join("db").join("filesystem").join("x.jsonl");
        write(&case, "db/filesystem/x.jsonl", "{}\n");
        let summary = json!({"entries_jsonl_path": text(&listing)}).to_string();
        write(&case, "db/filesystem/tsk-inspection-1.json", &summary);
        let bare =
            json!({"case_folder": text(&root), "output_path": text(&root.join("artifacts/x"))});
        write(&case, "artifacts/x", "x");
        write(&case, "evidence/logs/scan-log.jsonl", &format!("{bare}\n"));
        for there in [true, false] {
            if !there {
                fs::rename(&real, place.0.join("away.mp4")).unwrap();
            }
            assert_eq!(rows(&case)[0]["source_path"], text(&real));
            assert_eq!(lane(&case, CHECKED)[0]["target_path"], text(&real));
            assert_eq!(found(&case, "vid_000001").is_ok(), there);
        }
        fs::rename(place.0.join("away.mp4"), &real).unwrap();
    }
}

/// Reported: a case whose outputs were logged by a relative path.
#[test]
fn a_case_worked_on_by_a_relative_path_finds_its_files() {
    for there in [false, true] {
        let place = Place::new("relative");
        let case = place.case("case", OURS, false);
        let file = crate::audit::join_rel(&case, FILE);
        write(&case, "artifacts/proxies/p.mp4", "proxy");
        let entry = json!({
            "event": "make-proxy", "source_path": text(&file), "source_sha256": sha(OURS),
            "output_path": "case/artifacts/proxies/p.mp4", "output_sha256": sha("proxy"),
        });
        log(&case, "artifacts/proxies/proxy-log.jsonl", entry);
        let case = place.rename(&case, "archive/moved");
        if there {
            place.case("case", OTHER, false);
        }
        let file = crate::audit::join_rel(&case, FILE);
        assert_eq!(found(&case, "vid_000001"), Ok(file.clone()), "{there}");
        let entry = lane(&case, "artifacts/proxies/proxy-log.jsonl").remove(0);
        assert_eq!(entry["source_path"], text(&file));
        let output = crate::audit::join_rel(&case, "artifacts/proxies/p.mp4");
        assert_eq!(entry["output_path"], text(&output));
    }
}

/// Reported: a running program did not see what came later.
#[test]
fn a_running_program_sees_files_and_records_that_come_later() {
    let place = Place::new("running");
    let case = place.0.join("case");
    let entry = |n: usize| json!({"event": "carve-file", "id": format!("c{n}"), "output_path": format!("/old/case/artifacts/carved/{n}.avi"), "sha256": sha(&n.to_string())});
    log(&case, CARVED, entry(1));
    assert_eq!(
        lane(&case, CARVED)[0]["output_path"],
        entry(1)["output_path"]
    );
    // The file is copied in after its record.
    let first = write(&case, "artifacts/carved/1.avi", "1");
    assert_eq!(lane(&case, CARVED)[0]["output_path"], text(&first));
    fs::remove_file(&first).unwrap();
    assert_eq!(
        lane(&case, CARVED)[0]["output_path"],
        entry(1)["output_path"]
    );

    // Another case, with a longer record, takes the place.
    fs::remove_dir_all(&case).unwrap();
    for n in 2..6 {
        let mut entry = entry(n);
        entry["output_path"] = format!("/elsewhere/{n}/artifacts/carved/{n}.avi").into();
        log(&case, CARVED, entry);
        write(&case, &format!("artifacts/carved/{n}.avi"), &n.to_string());
    }
    for entry in lane(&case, CARVED) {
        assert!(
            entry["output_path"]
                .as_str()
                .unwrap()
                .starts_with(&text(&case)),
            "{entry}"
        );
    }
}

/// A case with one carved file, recorded at `output`.
fn carved(place: &Place, output: &str) -> PathBuf {
    let case = place.0.join("사건");
    write(&case, "artifacts/carved/a.avi", "carved");
    let entry = json!({
        "event": "carve-file", "id": "carve_1", "output_path": output,
        "source_path": "/evidence/card.dd", "sha256": sha("carved"),
    });
    log(&case, CARVED, entry);
    case
}

fn index(case: &Path, rows_: &[Value]) -> Vec<Value> {
    let text: String = rows_.iter().map(|row| format!("{row}\n")).collect();
    write(case, "db/videos.jsonl", &text);
    rows(case)
}

#[test]
fn a_case_made_on_windows_finds_its_files() {
    for root in [
        r"D:\사건들\Old Name",
        r"\\?\D:\사건들\Old Name",
        r"\\nas\증거\사건 1",
        r"\\?\UNC\nas\증거\사건 1",
        "D:/사건들/Old Name",
        "Old Name",
    ] {
        let place = Place::new("windows");
        let output = format!(r"{root}\artifacts\carved\a.avi");
        let case = carved(&place, &output);
        let clip = crate::audit::join_rel(&case, "artifacts/carved/a.avi");
        assert_eq!(lane(&case, CARVED)[0]["output_path"], text(&clip), "{root}");
        assert_eq!(lane(&case, CARVED)[0]["recorded_output_path"], *output);
        assert_eq!(crate::report::evidence_target_paths(&case)["carve_1"], clip);
        for selector in ["carve_1", &output] {
            let found = crate::validation::resolve_artifact_path(&case, selector);
            assert_eq!(found, Ok(clip.clone()));
        }
        let pair = crate::validation::resolve_artifact_pair(&case, "carve_1", Path::new(&output));
        assert_eq!(pair, Ok(clip));

        let listed = write(&case, "artifacts/extracted/DCIM/b c.mp4", "listed");
        let source = format!(r"{root}\artifacts\extracted\DCIM\b c.mp4");
        let row = json!({"id": "vid_000001", "source_path": source, "file_url": "file:///D:/x", "sha256": sha("listed")});
        assert_eq!(index(&case, &[row])[0]["source_path"], text(&listed));
        for selector in ["vid_000001", &source] {
            assert_eq!(found(&case, selector), Ok(listed.clone()), "{root}");
        }
        // The lane says what it said, and still verifies.
        let log = crate::audit::join_rel(&case, CARVED);
        let rows = crate::audit::read_lane_rows(&log).unwrap();
        assert!(!rows.rows[0].raw.contains("recorded_"));
        assert!(crate::audit::verify_chained_jsonl(&log).is_ok());
    }
}

#[test]
fn a_path_that_leads_elsewhere_stays_as_recorded() {
    for output in [
        r"D:\case\artifacts\..\artifacts\carved\a.avi",
        "/old/case/artifacts/../artifacts/carved/a.avi",
        "/old/case/carved/a.avi",
        "/old/case/artifacts/carved/other.avi",
        "/old/case/artifacts",
        "",
    ] {
        let place = Place::new("elsewhere");
        let case = carved(&place, output);
        assert_eq!(lane(&case, CARVED)[0]["output_path"], *output);
    }
    // A package speaks of the case it was made of.
    let place = Place::new("package");
    let output = "/old/case/artifacts/carved/a.avi";
    let case = carved(&place, output);
    write(&case, "package-manifest.json", "{}");
    assert_eq!(lane(&case, CARVED)[0]["output_path"], *output);
}

#[cfg(unix)]
#[test]
fn a_link_does_not_lead_a_record_out_of_the_case() {
    let place = Place::new("link");
    let case = carved(&place, "-");
    let secret = write(&place.0, "secret/s.avi", "secret");
    std::os::unix::fs::symlink(&secret, case.join("artifacts/carved/b.avi")).unwrap();
    std::os::unix::fs::symlink(secret.parent().unwrap(), case.join("artifacts/out")).unwrap();
    for (n, name) in ["carved/b.avi", "out/s.avi"].iter().enumerate() {
        let path = format!("/old/case/artifacts/{name}");
        let id = format!("carve_{}", n + 2);
        let entry =
            json!({"event": "carve-file", "id": id, "output_path": path, "sha256": sha("secret")});
        log(&case, CARVED, entry);
        assert_eq!(lane(&case, CARVED).pop().unwrap()["output_path"], *path);
    }
    // Nor is the place of a video that was not read out yet.
    std::os::unix::fs::symlink(secret.parent().unwrap(), case.join("artifacts/extracted")).unwrap();
    let path = "/old/case/artifacts/extracted/x.mp4";
    let row = json!({"id": "vid_1", "source_path": path, "listed_source": {"inode": "1"}});
    assert_eq!(index(&case, &[row])[0]["source_path"], *path);
}

/// A video listed in an image: its place is kept in the case until it is
/// read out; a file that is there without a record is not taken for it.
#[test]
fn a_place_kept_for_a_listed_video_is_in_the_case() {
    let place = Place::new("listed");
    let case = carved(&place, "-");
    let old = "/old/case/artifacts/extracted/x.mp4";
    let row = |more: Value| {
        let mut row = json!({"id": "vid_1", "source_path": old, "listed_source": {"inode": "1"}});
        let more = more.as_object().unwrap().clone();
        row.as_object_mut().unwrap().extend(more);
        row
    };
    let here = crate::audit::join_rel(&case, "artifacts/extracted/x.mp4");
    let path = |more: Value| index(&case, &[row(more)])[0]["source_path"].clone();
    assert_eq!(path(json!({})), text(&here));
    assert_eq!(path(json!({"merged_from": "/other/case"})), *old);
    assert_eq!(path(json!({"listed_source": null})), *old);
    write(&case, "artifacts/extracted/x.mp4", "read out");
    assert_eq!(path(json!({})), *old);
    let entry = json!({"event": "extract-inode", "inode": "1", "output_path": text(&here), "sha256": sha("read out")});
    log(&case, "evidence/logs/tsk-audit.jsonl", entry);
    assert_eq!(path(json!({})), text(&here));
    write(&case, "artifacts/extracted/x.mp4", "exchanged");
    assert_eq!(path(json!({})), *old);
}

/// Two records of one file: the case was indexed again after the move by a
/// version that did not know about moves. Both ids, and their marks, stay.
#[test]
fn a_row_does_not_take_the_file_of_another_row() {
    let place = Place::new("again");
    let case = carved(&place, "-");
    let own = write(&case, "artifacts/extracted/b.mp4", "b");
    let kept = write(&case, "artifacts/extracted/c.mp4", "c");
    let old = |name: &str| format!("/old/case/artifacts/extracted/{name}.mp4");
    let rows = index(
        &case,
        &[
            json!({"id": "vid_1", "source_path": old("b"), "sha256": sha("b"), "index_status": "stale", "stale_since_unix": 5}),
            json!({"id": "vid_2", "source_path": own, "sha256": sha("b")}),
            json!({"id": "vid_3", "source_path": old("c"), "sha256": sha("c"), "index_status": "stale", "stale_since_unix": 5}),
        ],
    );
    let paths: Vec<_> = rows
        .iter()
        .map(|row| row["source_path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, [&old("b"), &text(&own), &text(&kept)]);
    assert_eq!(rows[0]["index_status"], "stale");
    assert!(
        rows[2]["index_status"].is_null(),
        "it is there: {}",
        rows[2]
    );
}

/// An entry whose path is its id keeps it: marks are filed under it.
#[test]
fn an_id_made_of_a_path_stays() {
    let place = Place::new("id");
    let case = carved(&place, "-");
    write(&case, "artifacts/x.bin", "x");
    let old = "/old/case/artifacts/x.bin";
    let mut entry = json!({"event": "recover-inode", "output_path": old, "sha256": sha("x")});
    const TSK: &str = "evidence/logs/tsk-audit.jsonl";
    log(&case, TSK, entry.clone());
    entry["inode"] = "7".into();
    log(&case, TSK, entry);
    let lane = lane(&case, TSK);
    assert_eq!(lane[0]["output_path"], *old);
    assert!(
        lane[1]["output_path"]
            .as_str()
            .unwrap()
            .starts_with(&text(&case))
    );
}
