//! What is shown of a moved case, and that nothing else follows the move.

use super::super::*;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};

// ---- evidence is judged where its record says ----

const EVIDENCE: &str = "evidence/REC.mp4";

fn sha(text: &str) -> String {
    crate::sha256::digest_bytes(text.as_bytes())
}

fn write(at: &Path, rel: &str, text: &str) -> PathBuf {
    let path = crate::audit::join_rel(at, rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, text).unwrap();
    path
}

fn place(name: &str) -> PathBuf {
    let root = crate::util::unique_dir(&std::env::temp_dir().join(format!("ft-moved-{name}")));
    crate::util::canonicalize_display(&root).unwrap()
}

fn new_case(root: &Path, name: &str) -> PathBuf {
    let case = root.join(name);
    let options = crate::cli::handlers::InitCaseOptions::default();
    crate::cli::handlers::init_case(&case, &options).unwrap();
    case
}

fn index(case: &Path, folder: &Path) {
    let options = crate::model::ScanOptions {
        hash_files: true,
        use_ffprobe: false,
        ..Default::default()
    };
    let resume = crate::checkpoint::ResumeMode::Disabled;
    crate::scan::scan_folder(case, folder, &options, resume, None).unwrap();
}

/// Reported: the original on the card was changed or deleted, and the re-hash
/// said "match" of a copy in the case.
#[test]
fn a_copy_in_the_case_does_not_answer_for_changed_or_lost_evidence() {
    for moved in [false, true] {
        let root = place("verdict");
        let mut case = new_case(&root, "case");
        let original = write(&root, &format!("card/{EVIDENCE}"), "the recording");
        index(&case, original.parent().unwrap());
        for copy in [EVIDENCE, "artifacts/extracted/REC.mp4"] {
            write(&case, copy, "the recording");
        }
        if moved {
            std::fs::rename(&case, root.join("moved")).unwrap();
            case = root.join("moved");
        }
        let judged = || {
            let scan = crate::anomaly::scan_case(&case, true).unwrap();
            let check = &scan.checks[0];
            assert_eq!(check.source_path, crate::audit::path_string(&original));
            (check.status.to_string(), scan.findings.len())
        };
        let export = || crate::video_export::resolve_video_source(&case, "vid_000001");
        assert_eq!(judged(), ("match".into(), 0));
        std::fs::write(&original, "another video").unwrap();
        assert_eq!(judged(), ("mismatch".into(), 1), "moved: {moved}");
        assert_eq!(export(), Ok(original.clone()));
        std::fs::remove_file(&original).unwrap();
        assert_eq!(judged().0, "missing", "moved: {moved}");
        assert!(export().is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
}

// ---- what is shown ----

const TSK: &str = "evidence/logs/tsk-audit.jsonl";
const CLIP: &str = "artifacts/extracted/DCIM/영상 1.mp4";

fn log(case: &Path, lane: &str, entry: serde_json::Value) {
    let lane = crate::audit::join_rel(case, lane);
    crate::audit::append_chained_jsonl(&lane, &entry.to_string()).unwrap();
}

fn read_out(path: &str, text: &str) -> serde_json::Value {
    serde_json::json!({"event": "extract-inode", "inode": "5", "output_path": path, "size_bytes": text.len(), "sha256": sha(text)})
}

struct Server {
    root: PathBuf,
    case: PathBuf,
    state: SharedState,
    address: std::net::SocketAddr,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Server {
    /// A case that read out one video, moved from `case` to `moved`.
    fn new(name: &str) -> (Self, PathBuf) {
        let root = place(name);
        let made = new_case(&root, "case");
        let clip = write(&made, CLIP, "read out");
        log(&made, TSK, read_out(clip.to_str().unwrap(), "read out"));
        let row = serde_json::json!({"id": "vid_000001", "source_path": clip, "listed_source": {"image_path": "/card.img", "partition_offset": 0, "inode": "5"}});
        write(&made, "db/videos.jsonl", &format!("{row}\n"));
        let index = serde_json::json!({"video_count": 1, "videos": [row]});
        write(&made, "db/video_index.json", &index.to_string());
        let case = root.join("옮긴 곳").join("moved");
        std::fs::create_dir_all(case.parent().unwrap()).unwrap();
        std::fs::rename(&made, &case).unwrap();
        let mut job = JobState::new();
        job.case_dir = Some(case.clone());
        job.media_roots = vec![case.clone()];
        let state: SharedState = Arc::new(Mutex::new(job));
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let serving = Arc::clone(&state);
        std::thread::spawn(move || serve_on(listener, serving));
        let server = Self {
            root,
            case,
            state,
            address,
        };
        (server, clip)
    }

    fn get(&self, path: &str, more: &str) -> (String, String) {
        let path: String = path.bytes().map(|b| format!("%{b:02X}")).collect();
        let request = format!("GET /media?path={path}{more} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
        let mut stream = TcpStream::connect(self.address).unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        let (head, body) = answer.split_once("\r\n\r\n").unwrap();
        (head[9..12].to_owned(), body.to_owned())
    }

    fn shows(&self, path: &Path) -> Option<String> {
        let (code, body) = self.get(path.to_str().unwrap(), "");
        (code == "200").then_some(body)
    }

    fn said(&self) -> String {
        let meta: serde_json::Value =
            serde_json::from_str(&records::api_records_meta(&self.state)).unwrap();
        let state = &meta["scan"]["read_outs"]["vid_000001"];
        assert!(state["sha256"].is_null(), "a page states no hash by this");
        state["unconfirmed"].as_str().unwrap().to_owned()
    }
}

#[test]
fn a_moved_case_shows_what_it_read_out_and_judges_nothing_by_it() {
    let (server, clip) = Server::new("shows");
    let lane = || std::fs::read(crate::audit::join_rel(&server.case, TSK)).unwrap();
    let before = lane();
    assert_eq!(server.shows(&clip).as_deref(), Some("read out"));
    assert!(server.said().contains("케이스 폴더를 옮긴 것으로 보임"));
    // Not for a download, an export, a re-hash.
    assert_eq!(server.get(clip.to_str().unwrap(), "&download=1").0, "404");
    assert!(crate::video_export::resolve_video_source(&server.case, "vid_000001").is_err());
    let read_outs = crate::read_out::ReadOuts::load(&server.case).to_json();
    assert_eq!(read_outs["vid_000001"]["unconfirmed"], "꺼낸 파일이 없음");
    assert_eq!(lane(), before);

    // Exchanged by one of the same size, while the program runs.
    let here = crate::audit::join_rel(&server.case, CLIP);
    std::fs::write(&here, "read OUT").unwrap();
    assert_eq!(server.shows(&clip), None);
    std::fs::write(&here, "read out").unwrap();
    assert!(server.shows(&clip).is_some());
    std::fs::remove_file(&here).unwrap();
    assert_eq!(server.shows(&clip), None);
    assert_eq!(server.said(), "꺼낸 파일이 없음");
}

#[test]
fn whatever_is_at_the_recorded_place_comes_first() {
    let (server, clip) = Server::new("first");
    assert!(server.shows(&clip).is_some());
    std::fs::create_dir_all(clip.parent().unwrap()).unwrap();
    for there in ["read out", "of another case"] {
        std::fs::write(&clip, there).unwrap();
        // Outside the approved folders, as before.
        assert_eq!(server.get(clip.to_str().unwrap(), "").0, "403");
    }
    std::fs::remove_file(&clip).unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("nowhere", &clip).unwrap();
        assert_eq!(server.shows(&clip), None);
    }
}

/// Opened again from the list, made on the command line or merged: the case
/// folder is then the only approved one.
#[test]
fn an_indexed_original_plays_while_it_is_the_recorded_file() {
    let (server, _) = Server::new("original");
    let card = server.root.join("카드");
    let video = write(&card, "DCIM/REC 1.mp4", "original");
    let other = write(&card, "DCIM/REC 2.mp4", "not in the index");
    let text = write(&card, "private.txt", "original");
    let row = |path: &Path| {
        let meta = path.metadata().unwrap();
        let since = meta.modified().unwrap().duration_since(UNIX_EPOCH);
        let since = since.unwrap();
        serde_json::json!({"id": "vid_000002", "source_path": path, "size_bytes": meta.len(),
            "modified_unix": since.as_secs(), "modified_nanos": since.subsec_nanos()})
    };
    let index = serde_json::json!({"video_count": 2, "videos": [row(&video), row(&text)]});
    write(&server.case, "db/video_index.json", &index.to_string());
    assert_eq!(server.shows(&video).as_deref(), Some("original"));
    assert_eq!(server.get(other.to_str().unwrap(), "").0, "403");
    assert_eq!(server.get(text.to_str().unwrap(), "").0, "403");

    // Another card at the same place: same name and size, another time.
    let time = video.metadata().unwrap().modified().unwrap();
    std::fs::write(&video, "ORIGINAL").unwrap();
    let file = std::fs::File::options().write(true).open(&video).unwrap();
    file.set_modified(time + std::time::Duration::from_secs(60))
        .unwrap();
    assert_eq!(server.get(video.to_str().unwrap(), "").0, "403");
}

#[test]
fn only_what_the_case_wrote_itself_is_looked_for() {
    let (server, _) = Server::new("own");
    // In the case, but evidence or an entry of another kind.
    for (path, event) in [
        ("/card/evidence/REC.mp4", "extract-inode"),
        ("/card/artifacts/REC.mp4", "extract-inode"),
        ("/card/artifacts/extracted/v.mp4", "validate-artifact"),
        (
            "/card/artifacts/extracted/../extracted/d.mp4",
            "extract-inode",
        ),
        (
            "/artifacts/extracted/x/artifacts/extracted/t.mp4",
            "extract-inode",
        ),
    ] {
        let at = path.find("evidence").or(path.rfind("artifacts")).unwrap();
        write(&server.case, &path[at..].replace("../extracted/", ""), "x");
        let mut entry = read_out(path, "x");
        entry["event"] = event.into();
        log(&server.case, TSK, entry);
        assert_eq!(server.get(path, "").0, "404", "{path}");
    }
    // No entry at all, and a folder that is only claimed to be the old one.
    write(&server.case, "artifacts/extracted/n.mp4", "x");
    let listing = r#"{"entries_jsonl_path":"/card/db/filesystem/x.jsonl"}"#;
    write(&server.case, "db/filesystem/tsk-inspection-1.json", listing);
    assert_eq!(server.get("/card/artifacts/extracted/n.mp4", "").0, "404");

    // Of another system.
    let windows = r"D:\사건\case\artifacts\carved\a.avi";
    let mut entry = read_out(windows, "x");
    entry["event"] = "carve-file".into();
    write(&server.case, "artifacts/carved/a.avi", "x");
    log(&server.case, "artifacts/carved/carve-log.jsonl", entry);
    assert_eq!(server.get(windows, ""), ("200".into(), "x".into()));

    // A line that is not part of the chain, and one after it.
    let planted = read_out("/card/artifacts/extracted/n.mp4", "x");
    let lane = crate::audit::join_rel(&server.case, TSK);
    let mut text = std::fs::read_to_string(&lane).unwrap();
    text.push_str(&format!("{planted}\n"));
    std::fs::write(&lane, text).unwrap();
    assert_eq!(server.get("/card/artifacts/extracted/n.mp4", "").0, "404");
}

#[cfg(unix)]
#[test]
fn a_link_leads_nothing_out_of_the_case() {
    let (server, clip) = Server::new("link");
    let folder = crate::audit::join_rel(&server.case, "artifacts/extracted");
    let outside = server.root.join("outside");
    std::fs::rename(&folder, &outside).unwrap();
    std::os::unix::fs::symlink(&outside, &folder).unwrap();
    assert_eq!(server.shows(&clip), None);
}

#[test]
fn the_page_is_told_while_a_file_is_read() {
    let checking = moved::Checking::start();
    let state: SharedState = Arc::new(Mutex::new(JobState::new()));
    let status: serde_json::Value = serde_json::from_str(&system::api_status(&state)).unwrap();
    assert!(
        status["moved_files"]["total"].as_u64() >= Some(1),
        "{status}"
    );
    drop(checking);
}

/// A preview is made of the moved file, and only of that one.
#[test]
fn a_preview_of_a_moved_file_is_made_from_where_it_is() {
    let (server, clip) = Server::new("preview");
    let source = |id: &str, path: &str| {
        let request = Request {
            method: "POST".into(),
            path: "/api/proxy".into(),
            query: String::new(),
            body: serde_json::json!({"id": id, "path": path}).to_string(),
            range: None,
            origin: None,
            host: None,
            cookie: None,
            token_header: None,
            nonce_header: None,
        };
        media::moved_source(&request, &server.state, &server.case, id)
            .ok()
            .flatten()
    };
    let here = crate::audit::join_rel(&server.case, CLIP);
    let here = crate::audit::path_string(&here);
    assert_eq!(source("vid_000001", "/etc/hosts").as_ref(), Some(&here));
    assert_eq!(
        source("inode:0:5", clip.to_str().unwrap()).as_ref(),
        Some(&here)
    );
    assert_eq!(source("vid_000002", clip.to_str().unwrap()), None);
    assert_eq!(source("inode:0:5", "/etc/hosts"), None);
    std::fs::write(here, "exchanged").unwrap();
    assert_eq!(source("vid_000001", ""), None);
}

fn shown(case: &Path, path: &Path) -> Option<PathBuf> {
    moved::to_show(case, path).ok().flatten()
}

/// Reported: on exFAT a file that was exchanged after it had been checked,
/// with its time set back, was shown.
#[test]
fn where_a_change_may_not_show_the_file_is_read_each_time() {
    crate::card_volume::tests::NO_CHANGE_TIME.set(true);
    let (server, clip) = Server::new("exfat");
    let here = crate::audit::join_rel(&server.case, CLIP);
    assert!(shown(&server.case, &clip).is_some());
    let time = std::fs::metadata(&here).unwrap().modified().unwrap();
    std::fs::write(&here, "read OUT").unwrap();
    let file = std::fs::File::options().write(true).open(&here).unwrap();
    file.set_modified(time).unwrap();
    assert_eq!(shown(&server.case, &clip), None);
}

/// Reported: a record of another hash showed the file the lane has for its
/// path.
#[test]
fn the_hash_of_the_index_row_counts_as_well() {
    let (server, clip) = Server::new("row");
    assert!(server.shows(&clip).is_some());
    let index = |sha256: &str| {
        let row = serde_json::json!({"id": "vid_000001", "source_path": clip, "sha256": sha256});
        write(&server.case, "db/videos.jsonl", &format!("{row}\n"));
    };
    index(&sha("another"));
    assert_eq!(server.shows(&clip), None);
    index(&sha("read out").to_uppercase());
    assert!(server.shows(&clip).is_some());
}

/// Reported: "media not found" was all that was said of an exchanged file.
#[test]
fn a_file_that_may_have_been_changed_is_called_so() {
    let (server, clip) = Server::new("changed");
    let here = crate::audit::join_rel(&server.case, CLIP);
    for other in ["read OUT", "longer than it was"] {
        std::fs::write(&here, other).unwrap();
        let (code, body) = server.get(clip.to_str().unwrap(), "");
        assert_eq!(code, "409", "{body}");
        assert!(body.contains("바뀐 파일일 수 있음"), "{body}");
        assert!(!body.contains(other));
        let status: serde_json::Value =
            serde_json::from_str(&system::api_status(&server.state)).unwrap();
        assert!(status["moved_notice"]["count"].as_u64() >= Some(1));
    }
    assert!(server.said().contains("바뀐 파일일 수 있음"));
    // One that is only gone is not called changed.
    std::fs::remove_file(&here).unwrap();
    assert_eq!(server.get(clip.to_str().unwrap(), "").0, "404");
}

/// Reported: a carved file was shown from its new place without a word.
#[test]
fn a_carved_file_is_said_to_have_moved_as_well() {
    let (server, _) = Server::new("carved");
    let old = server.root.join("case/artifacts/carved/a.avi");
    write(&server.case, "artifacts/carved/a.avi", "carved");
    let entry = serde_json::json!({"event": "carve-file", "id": "carve_1", "output_path": old, "size_bytes": 6, "sha256": sha("carved"), "validation_note": "as logged"});
    log(&server.case, "artifacts/carved/carve-log.jsonl", entry);
    let warned = || {
        let meta: serde_json::Value =
            serde_json::from_str(&records::api_records_meta(&server.state)).unwrap();
        assert_eq!(meta["carveLog"][0]["validation_note"], "as logged");
        let entries = meta["flsEntries"].as_array().unwrap().clone();
        entries
            .iter()
            .filter(|entry| entry["kind"] == "recovery-warning")
            .map(|entry| entry["message"].as_str().unwrap().to_owned())
            .find(|message| message.contains("카빙한 파일 1개"))
    };
    assert!(warned().unwrap().contains("케이스 폴더를 옮긴 것으로 보임"));
    assert_eq!(server.shows(&old).as_deref(), Some("carved"));
    assert!(moved::notice()["count"].as_u64() >= Some(1));
    write(&server.case, "artifacts/carved/a.avi", "carved, longer");
    assert!(warned().unwrap().contains("바뀐 파일일 수 있음"));
    // Where it was recorded, nothing is said.
    std::fs::create_dir_all(old.parent().unwrap()).unwrap();
    std::fs::write(&old, "carved").unwrap();
    assert_eq!(warned(), None);
}
