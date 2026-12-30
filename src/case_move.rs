//! A case whose folder was renamed, moved or copied.
//!
//! The index and the audit lanes name files by their full path, so what lies
//! in the case was looked for where the case used to be. The records stay as
//! they are written; here a recorded path below a former folder of the case
//! is read as the same path below the folder it has now.
//!
//! Former folders are taken from the case itself, never guessed from a path:
//! an inspection names its own listing, which lies in the case, a lane names
//! outputs, one of which must be found at the same place in the case, and an
//! entry made after a move names the folder ([`CASE_FIELD`]).
//! What a path leads to is still judged by its hash like any other file.
//! Nothing outside the case is reached by it: a path with `..`, or one a
//! link leads out of the case, stays as recorded.
//!
//! The path of an image stays as recorded too: it is part of record ids.

use crate::util::{canonicalize_display, json_escape, strip_windows_extended_prefix};
use serde_json::Value;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{LazyLock, Mutex};

pub(crate) struct Moved {
    case: PathBuf,
    /// Without the display spelling, to compare with other such paths.
    real: PathBuf,
    /// Former folders of the case, as recorded.
    roots: Vec<String>,
    /// Folders that were looked at, and whether they are in the case.
    folders: RefCell<HashMap<PathBuf, bool>>,
}

/// A recorded full path of this or another system.
struct Recorded<'a> {
    windows: bool,
    text: &'a str,
    /// Where each part begins, and the part.
    parts: Vec<(usize, &'a str)>,
}

impl<'a> Recorded<'a> {
    /// `None` for a relative path and for one with `.` or `..`.
    fn new(text: &'a str) -> Option<Self> {
        // `\\?\C:\x` and `\\?\UNC\server\share` name `C:\x` and
        // `\\server\share`.
        let prefix = [r"\\?\UNC\", r"\\?\"]
            .iter()
            .find(|prefix| text.starts_with(**prefix))
            .map_or(0, |prefix| prefix.len());
        let bytes = text.as_bytes();
        let drive = bytes.len() > 2
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'\\' | b'/');
        let windows = drive || text.starts_with(r"\\") || cfg!(windows) && text.starts_with("//");
        if !windows && !text.starts_with('/') {
            return None;
        }
        let mut parts = Vec::new();
        let mut at = prefix;
        for part in text[prefix..].split(|c| c == '/' || windows && c == '\\') {
            if matches!(part, "." | "..") {
                return None;
            }
            if !part.is_empty() {
                parts.push((at, part));
            }
            at += part.len() + 1;
        }
        Some(Self {
            windows,
            text,
            parts,
        })
    }

    /// The parts below `root`.
    fn below(&self, root: &Recorded) -> Option<Vec<&'a str>> {
        let same =
            |a: &str, b: &str| a == b || self.windows && a.to_lowercase() == b.to_lowercase();
        (self.windows == root.windows
            && !root.parts.is_empty()
            && self.parts.len() > root.parts.len()
            && self
                .parts
                .iter()
                .zip(&root.parts)
                .all(|((_, a), (_, b))| same(a, b)))
        .then(|| {
            let rest = &self.parts[root.parts.len()..];
            rest.iter().map(|(_, part)| *part).collect()
        })
    }

    /// The folder that holds part `at`.
    fn before(&self, at: usize) -> &'a str {
        self.text[..self.parts[at].0].trim_end_matches(['/', '\\'])
    }
}

/// `parts` below `folder`; `None` when one of them is no plain name here.
fn join(folder: &Path, parts: &[&str]) -> Option<PathBuf> {
    let mut path = folder.to_owned();
    for part in parts {
        let mut all = Path::new(part).components();
        let plain = matches!(all.next(), Some(Component::Normal(name)) if name == *part)
            && all.next().is_none()
            && !(cfg!(windows) && part.contains(':'));
        if !plain {
            return None;
        }
        path.push(part);
    }
    Some(path)
}

impl Moved {
    /// `None` for a case that is where it was made, and for a package: it
    /// speaks of the case it was made of.
    pub(crate) fn of(case: &Path) -> Option<Self> {
        let real = case.canonicalize().ok()?;
        if real.join("package-manifest.json").exists() {
            return None;
        }
        let case = strip_windows_extended_prefix(&real);
        // Asked with every entry that is read or written.
        static KNOWN: LazyLock<Mutex<HashMap<PathBuf, Former>>> = LazyLock::new(Default::default);
        let mut known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
        let former = known
            .entry(case.clone())
            .or_insert_with(|| Former::new(&case));
        former.update();
        let roots = former.roots.clone();
        drop(known);
        (!roots.is_empty()).then(|| Self {
            case,
            real,
            roots,
            folders: RefCell::default(),
        })
    }

    /// Where the file is now that was recorded at `path`; `None` when the
    /// record holds as it is.
    pub(crate) fn path(&self, path: &str) -> Option<PathBuf> {
        let path = Recorded::new(path)?;
        let here = self.case.to_string_lossy();
        let roots = self.roots.iter().map(String::as_str).chain([&*here]);
        let (_, root, below) = roots
            .filter_map(|root| {
                let of = Recorded::new(root)?;
                Some((of.parts.len(), root, path.below(&of)?))
            })
            .max_by_key(|(depth, ..)| *depth)?;
        if root == here {
            return None;
        }
        self.inside(join(&self.case, &below)?)
    }

    /// `path`, unless a link leads it out of the case.
    fn inside(&self, path: PathBuf) -> Option<PathBuf> {
        let linked = path
            .symlink_metadata()
            .is_ok_and(|meta| !meta.is_file() && !meta.is_dir());
        let resolves = |path: &Path| {
            path.canonicalize()
                .is_ok_and(|real| real.starts_with(&self.real))
        };
        if linked && !resolves(&path) {
            return None;
        }
        let folder = path.parent()?.to_owned();
        let known = self.folders.borrow().get(&folder).copied();
        let inside = known.unwrap_or_else(|| {
            // What is not there yet will be made in the last one that is.
            let inside = folder
                .ancestors()
                .find(|folder| folder.symlink_metadata().is_ok())
                .is_some_and(resolves);
            self.folders.borrow_mut().insert(folder, inside);
            inside
        });
        inside.then_some(path)
    }

    /// The paths a file of the case was recorded at.
    pub(crate) fn former(&self, path: &Path) -> Vec<String> {
        let Ok(below) = path.strip_prefix(&self.case) else {
            return Vec::new();
        };
        let parts: Vec<_> = below
            .components()
            .map(|part| part.as_os_str().to_string_lossy())
            .collect();
        self.roots
            .iter()
            .map(|root| {
                let root = strip_windows_extended_prefix(Path::new(root));
                let root = root.to_string_lossy();
                let windows = Recorded::new(&root).is_some_and(|root| root.windows);
                let mark = if windows { r"\" } else { "/" };
                format!("{root}{mark}{}", parts.join(mark))
            })
            .collect()
    }

    /// What a report says of it; without `paths` in a redacted one.
    pub(crate) fn notes(&self, paths: bool) -> Vec<String> {
        const MOVED: &str = "케이스 폴더가 옮겨짐";
        const KEPT: &str = "기록 자체는 그대로 둠";
        if !paths {
            return vec![format!(
                "{MOVED}: 기록에 적힌 예전 폴더 아래의 파일을 지금 폴더에서 읽음 ({KEPT})"
            )];
        }
        let case = self.case.display();
        let note = |root| {
            format!("{MOVED}: 기록에 적힌 {root} 아래의 파일을 지금 위치 {case} 에서 읽음 ({KEPT})")
        };
        self.roots.iter().map(note).collect()
    }

    /// The paths in an entry of a lane, or in a JSON result of the case.
    pub(crate) fn entry(&self, entry: &mut Value) {
        // Its path is the id that marks are kept under.
        let id = match entry["event"].as_str() {
            Some("carve-file") => &entry["id"],
            Some("recover-inode") => &entry["inode"],
            _ => &Value::Bool(true),
        };
        if id.is_null() || id == "" {
            return;
        }
        for (key, value) in entry.as_object_mut().into_iter().flatten() {
            if (key.ends_with("_path") && key != "image_path" || key == "from")
                && let Some(to) = value.as_str().and_then(|path| self.path(path))
            {
                *value = crate::audit::path_string(&to).into();
            }
        }
    }

    /// Where the file of each index row is now. A row is left alone when
    /// another one is of that file already: the case was indexed again after
    /// it had been moved.
    fn destinations(&self, rows: &[Option<Value>]) -> Vec<Option<PathBuf>> {
        let mut to: Vec<_> = rows
            .iter()
            .map(|row| {
                let row = row.as_ref()?;
                let path = row["source_path"].as_str()?;
                // A row of another case is of the file there.
                let other = row["merged_from"].as_str().and_then(Recorded::new);
                if other.is_some_and(|other| {
                    Recorded::new(path).is_some_and(|path| path.below(&other).is_some())
                }) {
                    return None;
                }
                if !row["source_path_raw_hex"].is_string() {
                    return self.path(path);
                }
                let path = crate::model::record_os_path(row)?;
                let below = self.roots.iter().find_map(|root| {
                    let below = path.strip_prefix(root).ok()?;
                    below
                        .components()
                        .all(|part| matches!(part, Component::Normal(_)))
                        .then_some(below)
                })?;
                self.inside(self.case.join(below))
            })
            .collect();
        let mut taken: HashSet<String> = rows
            .iter()
            .zip(&to)
            .filter(|(_, to)| to.is_none())
            .filter_map(|(row, _)| crate::model::record_os_path(row.as_ref()?))
            .map(|path| crate::lazy_extract::path_key(&path))
            .collect();
        for stale in [false, true] {
            for (row, to) in rows.iter().zip(&mut to) {
                if let (Some(row), Some(path)) = (row, &*to)
                    && (row["index_status"] == "stale") == stale
                    && !taken.insert(crate::lazy_extract::path_key(path))
                {
                    *to = None;
                }
            }
        }
        to
    }

    /// Index rows, one of them a line; what is no row stays as it is.
    pub(crate) fn index_lines(&self, lines: Vec<String>) -> Vec<String> {
        let mut rows: Vec<Option<Value>> = lines
            .iter()
            .map(|line| serde_json::from_str(line).ok().filter(Value::is_object))
            .collect();
        let moved = self.index_rows(&mut rows);
        lines
            .into_iter()
            .zip(rows)
            .zip(moved)
            .map(|((line, row), moved)| match row {
                Some(row) if moved => row.to_string(),
                _ => line,
            })
            .collect()
    }

    /// Answers which rows were changed.
    fn index_rows(&self, rows: &mut [Option<Value>]) -> Vec<bool> {
        let to = self.destinations(rows);
        rows.iter_mut()
            .zip(to)
            .map(|(row, to)| {
                let (Some(Value::Object(row)), Some(to)) = (row, to) else {
                    return false;
                };
                row.insert("source_path".into(), crate::audit::path_string(&to).into());
                match crate::model::path_raw_hex(&to) {
                    Some(raw) => row.insert("source_path_raw_hex".into(), raw.into()),
                    None => row.shift_remove("source_path_raw_hex"),
                };
                if row.contains_key("file_url") {
                    let url = crate::util::path_to_file_url(&to);
                    row.insert("file_url".into(), url.into());
                }
                // A scan after the move did not find it at the old place.
                if to.is_file() {
                    row.shift_remove("index_status");
                    row.shift_remove("stale_since_unix");
                }
                true
            })
            .collect()
    }
}

/// The text of `db/videos.jsonl` or `db/video_index.json` with the paths the
/// files of the case have now.
pub(crate) fn read_index(case: &Path, rel: &str) -> std::io::Result<String> {
    let text = crate::util::read_to_string(&crate::audit::join_rel(case, rel))?;
    let Some(moved) = Moved::of(case) else {
        return Ok(text);
    };
    if rel.ends_with(".jsonl") {
        let lines = text.lines().map(str::to_owned).collect();
        let mut text = moved.index_lines(lines).join("\n");
        text.push('\n');
        return Ok(text);
    }
    let Ok(mut index) = serde_json::from_str::<Value>(&text) else {
        return Ok(text);
    };
    let Some(videos) = index.get_mut("videos").and_then(Value::as_array_mut) else {
        return Ok(text);
    };
    let mut rows: Vec<_> = std::mem::take(videos).into_iter().map(Some).collect();
    moved.index_rows(&mut rows);
    videos.extend(rows.into_iter().flatten());
    Ok(index.to_string())
}

/// In an entry of a lane: the folder the case was at then. Written once the
/// case was moved, so that entries of any kind are understood after the next
/// move as well.
const CASE_FIELD: &str = "case_folder";

/// `body`, to be appended to `lane`, with [`CASE_FIELD`] in a moved case.
pub(crate) fn placed<'a>(lane: &Path, body: &'a str) -> std::borrow::Cow<'a, str> {
    let moved = crate::audit::lane_binding_of(lane).and_then(|at| Moved::of(&at.root));
    if let Some(moved) = moved
        && let Ok(Value::Object(mut entry)) = serde_json::from_str(body)
    {
        let folder = crate::audit::path_string(&moved.case);
        entry.insert(CASE_FIELD.into(), folder.into());
        return Value::Object(entry).to_string().into();
    }
    body.into()
}

/// A path given to select a record may be the recorded one.
pub(crate) fn selector<'a>(case: &Path, given: &'a str) -> std::borrow::Cow<'a, str> {
    if Recorded::new(given).is_some()
        && let Some(path) = Moved::of(case).and_then(|moved| moved.path(given))
    {
        return crate::audit::path_string(&path).into();
    }
    given.into()
}

/// The folders the case was at when its records were written. The records
/// are only added to, so each part of them is read once.
struct Former {
    case: PathBuf,
    roots: Vec<String>,
    /// How a recorded path below a folder that is known begins in JSON.
    known: Vec<String>,
    /// Outputs that were not found, by the folder they speak for.
    missed: HashMap<String, u8>,
    inspections: HashSet<PathBuf>,
    /// How much of each lane was read.
    lanes: HashMap<&'static str, u64>,
}

impl Former {
    fn new(case: &Path) -> Self {
        let mut former = Self {
            case: case.to_owned(),
            roots: Vec::new(),
            known: Vec::new(),
            missed: HashMap::new(),
            inspections: HashSet::new(),
            lanes: HashMap::new(),
        };
        former.add(&case.to_string_lossy());
        former
    }

    fn update(&mut self) {
        let lanes = crate::audit::KNOWN_CHAIN_LANES;
        let size = |rel| {
            crate::audit::join_rel(&self.case, rel)
                .metadata()
                .map_or(0, |meta| meta.len())
        };
        let sizes: Vec<_> = lanes.iter().map(|rel| (*rel, size(rel))).collect();
        // Another case, or a repaired one, is there now.
        if sizes.iter().any(|(rel, size)| *size < self.read_of(rel))
            || self.inspections.iter().any(|path| !path.exists())
        {
            *self = Self::new(&self.case);
        }
        let folder = self.case.join("db").join("filesystem");
        for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
            let name = entry.file_name();
            let summary = name
                .to_str()
                .is_some_and(|name| name.starts_with("tsk-inspection-") && name.ends_with(".json"));
            if summary && !self.inspections.contains(&entry.path()) {
                self.inspection(&entry.path());
            }
        }
        for (rel, size) in sizes {
            let read = self.read_of(rel);
            if size > read
                && let Ok(text) = added(&crate::audit::join_rel(&self.case, rel), read)
            {
                text.lines().for_each(|line| self.line(line));
                self.lanes.insert(rel, read + text.len() as u64);
            }
        }
    }

    fn read_of(&self, rel: &str) -> u64 {
        self.lanes.get(rel).copied().unwrap_or(0)
    }

    fn add(&mut self, root: &str) {
        let mark = if root.contains('\\') { r"\" } else { "/" };
        let begins = json_escape(&format!("{root}{mark}"));
        if root.is_empty() || self.known.contains(&begins) {
            return;
        }
        self.known.push(begins);
        // Another name of the folder it is in: a link, a short name.
        if !canonicalize_display(Path::new(root)).is_ok_and(|real| real == self.case) {
            self.roots.push(root.to_owned());
        }
    }

    /// An inspection names its listing, which is beside it.
    fn inspection(&mut self, summary: &Path) {
        let Some(value) = std::fs::read(summary)
            .ok()
            .and_then(|text| serde_json::from_slice::<Value>(&text).ok())
        else {
            return;
        };
        self.inspections.insert(summary.to_owned());
        if let Some(path) = value["entries_jsonl_path"].as_str().and_then(Recorded::new)
            && let [.., (_, "db"), (_, "filesystem"), (_, name)] = path.parts[..]
            && path.parts.len() > 3
            && summary.with_file_name(name).is_file()
        {
            self.add(path.before(path.parts.len() - 3));
        }
    }

    /// A line of a lane.
    fn line(&mut self, line: &str) {
        if let Some((_, value)) = line.split_once("\"output_path\":")
            && let Some(begins) = value.strip_prefix('"')
            && !self.known.iter().any(|root| begins.starts_with(root))
            && let Some(Ok(path)) = serde_json::Deserializer::from_str(value)
                .into_iter::<String>()
                .next()
        {
            self.output(&path);
        }
        if line.contains(CASE_FIELD)
            && let Ok(entry) = serde_json::from_str::<Value>(line)
            && let Some(folder) = entry[CASE_FIELD].as_str()
        {
            self.add(folder);
        }
    }

    /// The case was at the folder above `artifacts`, when the same output is
    /// in the case now.
    fn output(&mut self, path: &str) {
        const TRIES: u8 = 64;
        let Some(path) = Recorded::new(path) else {
            return;
        };
        for at in 1..path.parts.len().saturating_sub(1) {
            if path.parts[at].1 != "artifacts" {
                continue;
            }
            let root = path.before(at);
            let missed = self.missed.entry(root.to_owned()).or_default();
            if *missed >= TRIES {
                continue;
            }
            let parts: Vec<_> = path.parts[at..].iter().map(|(_, part)| *part).collect();
            if join(&self.case, &parts).is_some_and(|here| here.is_file()) {
                return self.add(root);
            }
            *missed += 1;
        }
    }
}

/// The whole lines of `lane` from byte `read` on.
fn added(lane: &Path, read: u64) -> std::io::Result<String> {
    use std::io::{Read, Seek};
    let mut file = std::fs::File::open(lane)?;
    // An entry may be being written; a disk that takes no lock has no writer.
    let _ = fs2::FileExt::lock_shared(&file);
    file.seek(std::io::SeekFrom::Start(read))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    bytes.truncate(
        bytes
            .iter()
            .rposition(|b| *b == b'\n')
            .map_or(0, |at| at + 1),
    );
    String::from_utf8(bytes).map_err(std::io::Error::other)
}

#[cfg(test)]
#[path = "case_move_tests.rs"]
mod tests;
