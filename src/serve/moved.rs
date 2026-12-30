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
//! - that file has the SHA-256 of the entry, read when it is asked for.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

/// What the case wrote at a path: SHA-256 and size.
struct Written {
    sha256: String,
    size: Option<u64>,
}

/// By the path as recorded; the last entry of a path counts.
pub(crate) struct Outputs {
    case: PathBuf,
    written: HashMap<String, Written>,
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
        Some(Self { case, written })
    }

    /// Where the file recorded at `path` seems to be now. Its content was
    /// not looked at.
    pub(crate) fn place(&self, path: &str) -> Option<PathBuf> {
        Some(self.find(path)?.0)
    }

    fn find(&self, path: &str) -> Option<(PathBuf, &Written)> {
        let written = self.written.get(path)?;
        if !is_gone(path) {
            return None;
        }
        let here = self.case.join(below_case(path)?).canonicalize().ok()?;
        let meta = here.metadata().ok()?;
        (here.starts_with(&self.case)
            && meta.is_file()
            && written.size.is_none_or(|size| size == meta.len()))
        .then_some((here, written))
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

/// The file recorded at `path`, to be played or pictured from where it is
/// now. The first time it is read in full; a player asks for many parts.
pub(crate) fn to_show(case: &Path, path: &Path) -> Option<PathBuf> {
    /// The file and its stamp when it was found to be the recorded one.
    type Checked = Arc<Mutex<Option<(PathBuf, String)>>>;
    static CHECKED: LazyLock<Mutex<HashMap<(PathBuf, String), Checked>>> =
        LazyLock::new(Default::default);
    let recorded = path.to_str()?;
    if path.starts_with(case) || !is_gone(recorded) || below_case(recorded).is_none() {
        return None;
    }
    let stamp = |file: &Path| Some(crate::card_volume::file_stamp(file)?.0);
    let key = (case.to_owned(), recorded.to_owned());
    let slot = locked(&CHECKED).entry(key).or_default().clone();
    // Who asks for the same file waits for the answer.
    let mut slot = locked(&slot);
    if let Some((file, seen)) = &*slot
        && stamp(file).as_ref() == Some(seen)
    {
        return Some(file.clone());
    }
    *slot = None;
    let outputs = Outputs::of(case)?;
    let (file, written) = outputs.find(recorded)?;
    let before = stamp(&file)?;
    let checking = Checking::start();
    let digest = crate::audit::digest_file(&file).ok()?;
    drop(checking);
    if digest != written.sha256 || stamp(&file)? != before {
        return None;
    }
    let file = crate::util::strip_windows_extended_prefix(&file);
    *slot = Some((file.clone(), before));
    Some(file)
}

/// Says in the `read_outs` of the pages which of the files that are gone
/// from their recorded place can still be shown. What they state is kept.
pub(crate) fn explain(case: &Path, videos: &serde_json::Value, read_outs: &mut serde_json::Value) {
    const GONE: &str = "꺼낸 파일이 없음";
    let Some(states) = read_outs.as_object_mut() else {
        return;
    };
    let mut gone = states
        .iter()
        .filter(|(_, state)| state["unconfirmed"] == GONE)
        .peekable();
    if gone.peek().is_none() {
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
    let found: Vec<String> = gone
        .filter(|(name, _)| {
            let path = name.strip_prefix("path:");
            let path = path.or_else(|| rows.get(name.as_str()).copied());
            path.is_some_and(|path| outputs.place(path).is_some())
        })
        .map(|(name, _)| name.clone())
        .collect();
    for name in found {
        states[&name]["unconfirmed"] = format!(
            "기록된 자리에 {GONE} — 케이스 폴더를 옮긴 것으로 보임. 지금 폴더에 이름과 크기가 같은 파일이 있어, 재생할 때 기록된 해시와 같은지 확인하고 같을 때만 보여 줌"
        )
        .into();
    }
}

#[cfg(test)]
#[path = "tests_moved.rs"]
mod tests;
