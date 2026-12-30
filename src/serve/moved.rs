//! Showing what a case read out of its images after the case folder was
//! renamed or moved.
//!
//! The records name files by their full path, and they stay the only word on
//! evidence: a re-hash, a validation, an export or a report looks where the
//! record says and nowhere else. Here a file is only played, or a picture
//! made of it, from the place it has now. That takes all of this:
//!
//! - nothing is at the recorded path;
//! - the case's own audit lane has an entry that wrote this very path: a
//!   read-out or a carve, which are only ever written into the case;
//! - the same place in the case, from `artifacts` on, holds a file, without
//!   a link leading out of the case;
//! - that file has the SHA-256 of the entry, read when it is asked for, and
//!   no index row of that path has another one.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const CHANGED: &str =
    "지금 케이스 폴더의 파일이 기록된 해시와 다름 — 바뀐 파일일 수 있음. 보여 주지 않음";
const MOVED: &str = "케이스 폴더를 옮긴 것으로 보임. 지금 폴더에 이름과 크기가 같은 파일이 있어, 재생할 때 기록된 해시와 같은지 확인하고 같을 때만 보여 줌";
const INDEX: &str = "db/videos.jsonl";

/// What the case wrote at a path: SHA-256 and size.
struct Written {
    sha256: String,
    size: Option<u64>,
}

/// What is at the place in the case where a file seems to be now.
enum Now<'a> {
    Same(PathBuf, &'a Written),
    /// Not the size, or not the hash the index has for the path.
    Other,
}

/// By the path as recorded; the last entry of a path counts.
pub(crate) struct Outputs {
    case: PathBuf,
    written: HashMap<String, Written>,
    /// Paths for which the index has another hash.
    differs: HashSet<String>,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl Outputs {
    pub(crate) fn of(case: &Path) -> Option<Self> {
        let case = case.canonicalize().ok()?;
        let mut written = HashMap::new();
        for lane in [
            "evidence/logs/tsk-audit.jsonl",
            "artifacts/carved/carve-log.jsonl",
        ] {
            let Ok(rows) = crate::audit::read_lane_rows(&crate::audit::join_rel(&case, lane))
            else {
                continue;
            };
            for entry in rows.usable().map(|row| &row.value) {
                let made = matches!(
                    entry["event"].as_str(),
                    Some(
                        "extract-inode"
                            | "recover-inode"
                            | "recover-fat-entry"
                            | "recover-unallocated"
                            | "repair-video"
                            | "carve-file"
                    )
                );
                if let (true, Some(path), Some(sha256)) = (
                    made,
                    entry["output_path"].as_str(),
                    entry["sha256"].as_str(),
                ) {
                    let entry = Written {
                        sha256: sha256.to_ascii_lowercase(),
                        size: entry["size_bytes"].as_u64(),
                    };
                    written.insert(path.to_owned(), entry);
                }
            }
        }
        // Rows of one path should agree; a row that does not speaks of
        // another file.
        let (rows, _) = crate::scan::index_values(&case).ok()?;
        let differs = rows
            .iter()
            .filter_map(|row| {
                let path = row["source_path"].as_str()?;
                let hash = row["sha256"].as_str().filter(|hash| !hash.is_empty())?;
                let other = !hash.eq_ignore_ascii_case(&written.get(path)?.sha256);
                other.then(|| path.to_owned())
            })
            .collect();
        Some(Self {
            case,
            written,
            differs,
        })
    }

    /// What the page says of a file that is not where it was recorded. The
    /// content of the one in the case was not looked at.
    fn said_of(&self, path: &str) -> Option<&'static str> {
        Some(match self.find(path)? {
            Now::Same(..) => MOVED,
            Now::Other => CHANGED,
        })
    }

    fn find(&self, path: &str) -> Option<Now<'_>> {
        let written = self.written.get(path)?;
        if !is_gone(path) {
            return None;
        }
        let here = self.case.join(below_case(path)?).canonicalize().ok()?;
        let meta = here.metadata().ok()?;
        if !here.starts_with(&self.case) || !meta.is_file() {
            return None;
        }
        let size = written.size.is_none_or(|size| size == meta.len());
        Some(if size && !self.differs.contains(path) {
            Now::Same(here, written)
        } else {
            Now::Other
        })
    }
}

/// Certainly nothing there; a drive that does not answer says nothing.
fn is_gone(path: &str) -> bool {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    Path::new(path)
        .symlink_metadata()
        .is_err_and(|err| matches!(err.kind(), NotFound | NotADirectory))
}

/// The part of the path of an output from `artifacts` on; `None` when it is
/// not certain where the folder of the case ended.
fn below_case(path: &str) -> Option<PathBuf> {
    let windows = cfg!(windows) || path.as_bytes().get(1) == Some(&b':');
    let parts: Vec<_> = path.split(|c| c == '/' || windows && c == '\\').collect();
    let mut starts = parts.windows(2).enumerate().filter(|(_, two)| {
        two[0] == "artifacts" && matches!(two[1], "extracted" | "Recovery" | "recovered" | "carved")
    });
    let (at, _) = starts.next()?;
    if at == 0 || starts.next().is_some() {
        return None;
    }
    let below: PathBuf = parts[at..].iter().collect();
    below
        .components()
        .all(|part| matches!(part, Component::Normal(_)))
        .then_some(below)
}

/// Files being read for their hash since none was: finished and asked for.
static CHECKING: Mutex<(u64, u64)> = Mutex::new((0, 0));

/// `{done, total}` for the page while files are read, else null.
pub(crate) fn progress() -> serde_json::Value {
    match *locked(&CHECKING) {
        (_, 0) => serde_json::Value::Null,
        (done, total) => serde_json::json!({ "done": done, "total": total }),
    }
}

struct Checking;

impl Checking {
    fn start() -> Self {
        locked(&CHECKING).1 += 1;
        Self
    }
}

impl Drop for Checking {
    fn drop(&mut self) {
        let mut checking = locked(&CHECKING);
        checking.0 += 1;
        if checking.0 == checking.1 {
            *checking = (0, 0);
        }
    }
}

/// What the page is to say of a file that was asked for, as `(times, words,
/// whether it was refused, when)`: the page looks whether the number grew. A
/// player asks several times for one file.
static NOTICE: Mutex<(u64, String, bool, Option<Instant>)> =
    Mutex::new((0, String::new(), false, None));

pub(crate) fn notice() -> serde_json::Value {
    let notice = locked(&NOTICE);
    match notice.0 {
        0 => serde_json::Value::Null,
        count => serde_json::json!({ "count": count, "text": notice.1, "refused": notice.2 }),
    }
}

/// [`to_show`] for a player, and the page says what came of it: that a file
/// was refused, or that a carved one is shown from another place, which its
/// record has no line for.
pub(crate) fn to_play(case: &Path, path: &Path) -> Result<Option<PathBuf>, String> {
    let shown = to_show(case, path);
    let recorded = path.to_string_lossy();
    let said = match &shown {
        Err(why) => why.as_str(),
        Ok(Some(_)) if is_carved(&recorded) => {
            "기록된 자리에 파일이 없음 — 케이스 폴더를 옮긴 것으로 보임. 지금 폴더의 파일이 기록된 해시와 같은 것을 확인하고 보여 줌"
        }
        Ok(_) => return shown,
    };
    let name = recorded.rsplit(['/', '\\']).next().unwrap_or_default();
    let text = format!("{name}: {said}");
    let mut notice = locked(&NOTICE);
    let again =
        notice.1 == text && (notice.3).is_some_and(|at| at.elapsed() < Duration::from_secs(10));
    *notice = (
        notice.0 + u64::from(!again),
        text,
        shown.is_err(),
        Some(Instant::now()),
    );
    drop(notice);
    shown
}

fn is_carved(path: &str) -> bool {
    below_case(path).is_some_and(|below| below.starts_with("artifacts/carved"))
}

/// The file recorded at `path`, to be played or pictured from where it is
/// now; an error when the one there is not the recorded one. It is read in
/// full the first time, as a player asks for many parts, but each time on a
/// disk that may not show that a file was changed (exFAT has no time of
/// change).
pub(crate) fn to_show(case: &Path, path: &Path) -> Result<Option<PathBuf>, String> {
    /// The file, and the stamps of it and the index when it was found to be
    /// the recorded one.
    type Checked = Arc<Mutex<Option<(PathBuf, [Option<String>; 2])>>>;
    static CHECKED: LazyLock<Mutex<HashMap<(PathBuf, String), Checked>>> =
        LazyLock::new(Default::default);
    let Some(recorded) = path.to_str() else {
        return Ok(None);
    };
    if path.starts_with(case) || !is_gone(recorded) || below_case(recorded).is_none() {
        return Ok(None);
    }
    let index = crate::audit::join_rel(case, INDEX);
    let stamps = |file: &Path| {
        let of = |path| crate::card_volume::file_stamp(path).map(|(stamp, _)| stamp);
        [of(file), of(&index)]
    };
    let key = (case.to_owned(), recorded.to_owned());
    let slot = locked(&CHECKED).entry(key).or_default().clone();
    // Who asks for the same file waits for the answer.
    let mut slot = locked(&slot);
    if let Some((file, seen)) = &*slot
        && stamps(file) == *seen
    {
        return Ok(Some(file.clone()));
    }
    *slot = None;
    let outputs = Outputs::of(case);
    let (file, written) = match outputs.as_ref().and_then(|all| all.find(recorded)) {
        None => return Ok(None),
        Some(Now::Other) => return Err(CHANGED.into()),
        Some(Now::Same(file, written)) => (file, written),
    };
    let before = stamps(&file);
    let checking = Checking::start();
    let digest = crate::audit::digest_file(&file)?;
    drop(checking);
    if digest != written.sha256 || stamps(&file) != before {
        return Err(CHANGED.into());
    }
    let shows_changes = crate::card_volume::file_stamp(&file).is_some_and(|(_, all)| all);
    let file = crate::util::strip_windows_extended_prefix(&file);
    if shows_changes {
        *slot = Some((file.clone(), before));
    }
    Ok(Some(file))
}

/// Says in the `read_outs` of the pages which of the files that are gone
/// from their recorded place can still be shown. What they state is kept.
pub(crate) fn explain(case: &Path, videos: &serde_json::Value, read_outs: &mut serde_json::Value) {
    const GONE: &str = "꺼낸 파일이 없음";
    let Some(states) = read_outs.as_object_mut() else {
        return;
    };
    if !states.values().any(|state| state["unconfirmed"] == GONE) {
        return;
    }
    let Some(outputs) = Outputs::of(case) else {
        return;
    };
    let rows: HashMap<_, _> = videos
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| Some((row["id"].as_str()?, row["source_path"].as_str()?)))
        .collect();
    for (name, state) in states.iter_mut() {
        let path = name.strip_prefix("path:");
        let path = path.or_else(|| rows.get(name.as_str()).copied());
        if state["unconfirmed"] == GONE
            && let Some(said) = path.and_then(|path| outputs.said_of(path))
        {
            state["unconfirmed"] = format!("기록된 자리에 {GONE} — {said}").into();
        }
    }
}

/// The same for carved files, whose records have no such line, as warnings of
/// the case.
pub(crate) fn carved_warnings(case: &Path, carved: &[serde_json::Value]) -> Vec<String> {
    let mut gone = carved
        .iter()
        .filter_map(|entry| entry["output_path"].as_str())
        .filter(|path| is_carved(path) && is_gone(path))
        .collect::<HashSet<_>>()
        .into_iter()
        .peekable();
    if gone.peek().is_none() {
        return Vec::new();
    }
    let Some(outputs) = Outputs::of(case) else {
        return Vec::new();
    };
    let (mut moved, mut changed) = (0, 0);
    for path in gone {
        match outputs.find(path) {
            Some(Now::Same(..)) => moved += 1,
            Some(Now::Other) => changed += 1,
            None => {}
        }
    }
    [(moved, MOVED), (changed, CHANGED)]
        .iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, said)| format!("카빙한 파일 {count}개가 기록된 자리에 없음 — {said}"))
        .collect()
}

#[cfg(test)]
#[path = "tests_moved.rs"]
mod tests;
