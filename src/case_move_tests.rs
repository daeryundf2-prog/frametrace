//! Paths recorded where the case was, on this and on another system.

use super::*;
use std::fs;

struct Case(PathBuf);

impl Drop for Case {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.0.parent().unwrap());
    }
}

impl Case {
    /// A case with one carved file, recorded at `output`.
    fn new(name: &str, output: &str) -> Self {
        let root = crate::util::unique_dir(&std::env::temp_dir().join(format!("ft-move-{name}")));
        let case = Self(canonicalize_display(&root).unwrap().join("사건"));
        case.write("case.json", r#"{"case_id":"FT-1"}"#);
        case.write("artifacts/carved/a.avi", "carved");
        let lane = case.0.join("artifacts/carved/carve-log.jsonl");
        let entry = serde_json::json!({
            "event": "carve-file", "id": "carve_1", "output_path": output,
            "source_path": "/evidence/card.dd", "sha256": "ab",
        });
        crate::audit::append_chained_jsonl(&lane, &entry.to_string()).unwrap();
        case
    }

    fn write(&self, rel: &str, text: &str) -> PathBuf {
        let path = crate::audit::join_rel(&self.0, rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        path
    }

    fn at(&self, rel: &str) -> PathBuf {
        crate::audit::join_rel(&self.0, rel)
    }

    fn moved(&self) -> Moved {
        Moved::of(&self.0).unwrap()
    }

    fn index(&self, rows: &[Value]) -> Vec<Value> {
        let text: String = rows.iter().map(|row| format!("{row}\n")).collect();
        self.write("db/videos.jsonl", &text);
        crate::scan::index_values(&self.0).unwrap().0
    }
}

#[test]
fn a_case_made_on_windows_finds_its_files() {
    let case = Case::new("windows", r"D:\사건들\Old Name\artifacts\carved\a.avi");
    let moved = case.moved();
    let clip = Some(case.at("artifacts/extracted/DCIM/b c.mp4"));
    for path in [
        r"D:\사건들\Old Name\artifacts\extracted\DCIM\b c.mp4",
        r"d:\사건들\OLD NAME\artifacts/extracted\DCIM\b c.mp4",
        r"\\?\D:\사건들\Old Name\artifacts\extracted\DCIM\b c.mp4",
    ] {
        assert_eq!(moved.path(path), clip, "{path}");
    }
    for path in [
        r"D:\사건들\Old Name 2\artifacts\carved\a.avi",
        r"E:\사건들\Old Name\artifacts\carved\a.avi",
        r"D:\사건들\Old Name\..\Other\a.avi",
        r"D:\사건들\Old Name\artifacts\..\..\Other\a.avi",
        r"D:\사건들\Old Name",
        r"\\server\사건들\Old Name\artifacts\carved\a.avi",
        r"사건들\Old Name\artifacts\carved\a.avi",
        "/evidence/card.dd",
        "",
    ] {
        assert_eq!(moved.path(path), None, "{path}");
    }

    // Everything that asks for the file of a record.
    let listed = case.write("artifacts/extracted/b.mp4", "listed");
    let source = r"\\?\D:\사건들\Old Name\artifacts\extracted\b.mp4";
    let rows = case.index(&[serde_json::json!({
        "id": "vid_000001", "source_path": source, "file_url": "file:///D:/x", "sha256": "cd",
    })]);
    assert_eq!(rows[0]["source_path"], listed.to_str().unwrap());
    let targets = crate::report::evidence_target_paths(&case.0);
    assert_eq!(targets["vid_000001"], listed);
    assert_eq!(targets["carve_1"], case.at("artifacts/carved/a.avi"));
    for selector in ["vid_000001", source] {
        let found = crate::video_export::resolve_video_source(&case.0, selector);
        assert_eq!(found, Ok(listed.clone()));
    }
    let found = crate::validation::resolve_artifact_path(&case.0, "carve_1");
    assert_eq!(found, Ok(case.at("artifacts/carved/a.avi")));
    // The lane says what it said, and still verifies.
    let lane = case.at("artifacts/carved/carve-log.jsonl");
    assert!(
        crate::audit::read_lane_rows(&lane).unwrap().rows[0]
            .raw
            .contains("Old Name")
    );
    assert!(crate::audit::verify_chained_jsonl(&lane).is_ok());
}

#[test]
fn a_case_on_a_windows_share_finds_its_files() {
    for output in [
        r"\\nas\증거\사건 1\artifacts\carved\a.avi",
        r"\\?\UNC\nas\증거\사건 1\artifacts\carved\a.avi",
    ] {
        let case = Case::new("share", output);
        let moved = case.moved();
        let carved = Some(case.at("artifacts/carved/a.avi"));
        assert_eq!(
            moved.path(r"\\NAS\증거\사건 1\artifacts\carved\a.avi"),
            carved
        );
        assert_eq!(moved.path(r"C:\증거\사건 1\artifacts\carved\a.avi"), None);
    }
}

#[test]
fn a_folder_is_not_taken_for_the_case_without_proof() {
    // Its output is not in the case.
    let case = Case::new("unproven", "/old/case/artifacts/carved/gone.avi");
    assert!(Moved::of(&case.0).is_none());
    // Where it was made.
    assert_eq!(
        placed(&case.at("evidence/logs/tsk-audit.jsonl"), "{}"),
        "{}"
    );
    let case = Case::new("unmoved", "-");
    let own = case.at("artifacts/carved/a.avi");
    let lane = case.at("artifacts/carved/carve-log.jsonl");
    let entry = serde_json::json!({"event": "carve-file", "id": "carve_2", "output_path": own});
    crate::audit::append_chained_jsonl(&lane, &entry.to_string()).unwrap();
    assert!(Moved::of(&case.0).is_none());
    // `artifacts` above the case is not the one in it.
    let case = Case::new("nested", "/a/artifacts/carved/case/artifacts/carved/a.avi");
    let to = case.moved().path("/a/artifacts/carved/case/artifacts/x");
    assert_eq!(to, Some(case.at("artifacts/x")));
}

/// Two records of one file: the case was indexed again after the move by a
/// version that did not know about moves. Both ids, and their marks, stay.
#[test]
fn a_row_does_not_take_the_file_of_another_row() {
    let case = Case::new("again", "/old/case/artifacts/carved/a.avi");
    let own = case.write("artifacts/extracted/b.mp4", "b");
    let kept = case.write("artifacts/extracted/c.mp4", "c");
    let rows = case.index(&[
        serde_json::json!({"id": "vid_1", "source_path": "/old/case/artifacts/extracted/b.mp4", "index_status": "stale", "stale_since_unix": 5}),
        serde_json::json!({"id": "vid_2", "source_path": own}),
        serde_json::json!({"id": "vid_3", "source_path": "/old/case/artifacts/extracted/c.mp4", "index_status": "stale", "stale_since_unix": 5}),
        serde_json::json!({"id": "vid_4", "source_path": "/evidence/d.mp4"}),
        // Merged from the case that is at the old place now.
        serde_json::json!({"id": "vid_5", "source_path": "/old/case/artifacts/extracted/e.mp4", "merged_from": "/old/case"}),
    ]);
    let paths: Vec<_> = rows
        .iter()
        .map(|row| row["source_path"].as_str().unwrap())
        .collect();
    assert_eq!(
        paths,
        [
            "/old/case/artifacts/extracted/b.mp4",
            own.to_str().unwrap(),
            kept.to_str().unwrap(),
            "/evidence/d.mp4",
            "/old/case/artifacts/extracted/e.mp4",
        ]
    );
    assert_eq!(rows[0]["index_status"], "stale");
    assert!(
        rows[2]["index_status"].is_null(),
        "it is there: {}",
        rows[2]
    );
}

#[cfg(unix)]
#[test]
fn a_link_does_not_lead_a_moved_record_out_of_the_case() {
    let case = Case::new("link", "/old/case/artifacts/carved/a.avi");
    let secret = case.0.parent().unwrap().join("secret.avi");
    fs::write(&secret, "secret").unwrap();
    std::os::unix::fs::symlink(&secret, case.at("artifacts/carved/b.avi")).unwrap();
    std::os::unix::fs::symlink(case.0.parent().unwrap(), case.at("artifacts/out")).unwrap();
    let moved = case.moved();
    for name in ["carved/b.avi", "out/secret.avi", "out/new/x.avi"] {
        assert_eq!(moved.path(&format!("/old/case/artifacts/{name}")), None);
    }
    assert!(moved.path("/old/case/artifacts/new/x.avi").is_some());
}

#[test]
fn a_package_speaks_of_the_case_it_was_made_of() {
    let case = Case::new("package", "/old/case/artifacts/carved/a.avi");
    case.write("package-manifest.json", "{}");
    assert!(Moved::of(&case.0).is_none());
}

/// An entry whose path is its id keeps it: marks are filed under it.
#[test]
fn an_id_made_of_a_path_stays() {
    let case = Case::new("id", "/old/case/artifacts/carved/a.avi");
    let old = "/old/case/artifacts/x.bin";
    let mut entry = serde_json::json!({"event": "recover-inode", "output_path": old});
    case.moved().entry(&mut entry);
    assert_eq!(entry["output_path"], old);
    entry["inode"] = "7".into();
    case.moved().entry(&mut entry);
    assert_eq!(
        entry["output_path"],
        case.at("artifacts/x.bin").to_str().unwrap()
    );
}

/// What was only checked at the second place, and written there without a new
/// file, is found at the third.
#[test]
fn every_move_is_known_from_what_was_logged_there() {
    let mut case = Case::new("twice", "/old/case/artifacts/carved/a.avi");
    let lane = |case: &Case| case.at("evidence/logs/validation-log.jsonl");
    let checked = case.at("artifacts/carved/a.avi");
    let entry = serde_json::json!({"event": "validate-artifact", "target_path": checked});
    crate::audit::append_chained_jsonl(&lane(&case), &entry.to_string()).unwrap();
    let to = case.0.with_file_name("셋째");
    fs::rename(&case.0, &to).unwrap();
    case.0 = to;
    let rows = crate::audit::read_lane_rows(&lane(&case)).unwrap();
    assert_eq!(rows.status(), "structural");
    let now = case.at("artifacts/carved/a.avi");
    assert_eq!(rows.rows[0].value["target_path"], now.to_str().unwrap());
    assert_eq!(
        case.moved().former(&now),
        [
            "/old/case/artifacts/carved/a.avi",
            checked.to_str().unwrap()
        ]
    );
}
