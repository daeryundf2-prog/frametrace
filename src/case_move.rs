//! Files of a case whose folder was renamed, moved or copied.
//!
//! The index and the audit lanes name files by their full path. What lay in
//! the case is then no longer where its records say. This module does not
//! work out where the case used to be: another case may be there now, and a
//! list of former folders could be planted. One file at a time is found
//! again, and only by its content:
//!
//! **A recorded path is read as the same place in this case (from its
//! `artifacts` or `evidence` folder on) only when the file recorded there is
//! gone or is another one, and the file in the case has the SHA-256 that was
//! recorded for that path.** Without a recorded hash, or with another file
//! there, the record stays as it is written.
//!
//! One path names no file yet: the place kept for a video that is listed in
//! an image and was not read out. That is kept in this case.
//!
//! This is for readers. The records are not rewritten, and what a scan or a
//! merge carries over is carried over as it was written.

use crate::util::{canonicalize_display, strip_windows_extended_prefix};
use serde_json::Value;
use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

/// Fields of a record that name a file, each with those that have its hash.
const HASHED: [(&str, &[&str]); 5] = [
    ("output_path", &["sha256", "output_sha256"]),
    ("target_path", &["target_sha256"]),
    ("source_path", &["source_sha256"]),
    ("file_path", &["sha256"]),
    ("frametrace_target_path", &["frametrace_target_sha256"]),
];

/// The path as written stays beside the one it is read as.
fn recorded_field(field: &str) -> String {
    format!("recorded_{field}")
}

fn hash_of<'a>(entry: &'a Value, fields: &[&str]) -> Option<&'a str> {
    let mut hashes = fields.iter().filter_map(|field| entry[*field].as_str());
    hashes.find(|hash| hash.len() == 64)
}

/// The parts of a path of this or another system; `None` with `.` or `..`.
fn parts(path: &str) -> Option<Vec<&str>> {
    let drive = path.as_bytes().get(1) == Some(&b':');
    let windows = cfg!(windows) || drive || path.starts_with(r"\\") || !path.contains('/');
    let parts: Vec<_> = path
        .split(|c| c == '/' || windows && c == '\\')
        .filter(|part| !part.is_empty())
        .collect();
    let plain = !parts.iter().any(|part| matches!(*part, "." | ".."));
    (plain && !parts.is_empty()).then_some(parts)
}

fn absolute(path: &str) -> bool {
    path.starts_with(['/', '\\']) || path.as_bytes().get(1) == Some(&b':')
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

/// Where an extraction puts a file, from `artifacts` on.
fn extracted(path: &str) -> Option<Vec<&str>> {
    let parts = parts(path)?;
    let mut at = parts.windows(2).enumerate();
    let (at, _) = at.find(|(_, two)| *two == ["artifacts", "extracted"])?;
    let tail = parts[at..].to_vec();
    // Another one behind it: which of them is meant is not known.
    let one = !tail[2..]
        .windows(2)
        .any(|two| *two == ["artifacts", "extracted"]);
    (one && tail.len() > 2).then_some(tail)
}

/// The hashes the audit lanes have for paths, as written there.
#[derive(Default)]
struct Hashes {
    /// By path; `None` when there are several.
    of: HashMap<String, Option<String>>,
    /// The last read-out to a place of `artifacts/extracted`.
    read: HashMap<Vec<String>, String>,
    /// Files compared with their images: stamp and hash.
    compared: HashSet<(String, String)>,
}

impl Hashes {
    fn read(case: &Path) -> Arc<Self> {
        type Known = HashMap<PathBuf, (String, Arc<Hashes>)>;
        static KNOWN: LazyLock<Mutex<Known>> = LazyLock::new(Default::default);
        let lanes = || {
            let all = crate::audit::KNOWN_CHAIN_LANES.iter();
            all.map(|rel| crate::audit::join_rel(case, rel))
        };
        let mut state = crate::audit_key::verification_keys().map_or_else(
            |err| err,
            |keys| crate::audit_key::key_set_fingerprint(&keys),
        );
        for lane in lanes() {
            state.push_str(&format!("{:?}", crate::card_volume::file_stamp(&lane)));
        }
        let mut known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((seen, hashes)) = known.get(case)
            && *seen == state
        {
            return hashes.clone();
        }
        let mut hashes = Self::default();
        for lane in lanes() {
            // Entries that may not be used prove nothing.
            if let Ok(rows) = crate::audit::read_lane_rows_as_recorded(&lane) {
                rows.usable().for_each(|row| hashes.add(&row.value));
            }
        }
        let hashes = Arc::new(hashes);
        known.insert(case.to_owned(), (state, hashes.clone()));
        hashes
    }

    fn add(&mut self, entry: &Value) {
        for (field, hash) in HASHED {
            let (Some(path), Some(hash)) = (entry[field].as_str(), hash_of(entry, hash)) else {
                continue;
            };
            let hash = hash.to_ascii_lowercase();
            let of = self.of.entry(path.to_owned());
            let of = of.or_insert_with(|| Some(hash.clone()));
            if of.as_ref() != Some(&hash) {
                *of = None;
            }
        }
        let Some(sha256) = entry["sha256"].as_str() else {
            return;
        };
        match entry["event"].as_str() {
            Some("extract-inode" | "recover-inode") => {
                if let Some(tail) = entry["output_path"].as_str().and_then(extracted) {
                    let tail = tail.into_iter().map(str::to_owned).collect();
                    self.read.insert(tail, sha256.to_owned());
                }
            }
            Some("compare-read-out") => {
                if let Some(stamp) = entry["file_stamp"].as_str() {
                    let known = (stamp.to_owned(), sha256.to_ascii_lowercase());
                    self.compared.insert(known);
                }
            }
            _ => {}
        }
    }
}

/// Reads the file once while the system reports the same one.
fn digest(path: &Path, stamp: &str) -> Option<String> {
    type Read = HashMap<PathBuf, (String, String)>;
    // Held while reading: who asks for the same file waits for the answer.
    static READ: LazyLock<Mutex<Read>> = LazyLock::new(Default::default);
    let mut read = READ.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((seen, digest)) = read.get(path)
        && seen == stamp
    {
        return Some(digest.clone());
    }
    let digest = crate::audit::digest_file(path).ok()?;
    let (after, _) = crate::card_volume::file_stamp(path)?;
    if after != stamp {
        return None;
    }
    read.insert(path.to_owned(), (after, digest.clone()));
    Some(digest)
}

#[derive(Debug, PartialEq)]
enum Now {
    AsRecorded,
    At(PathBuf),
    /// A file is at that place in the case, and is not proven to be it.
    NotProven,
}

pub(crate) struct Files {
    case: PathBuf,
    /// Without the display spelling, to compare with other such paths.
    real: PathBuf,
    hashes: OnceCell<Arc<Hashes>>,
}

impl Files {
    /// `None` for a package: it speaks of the case it was made of.
    pub(crate) fn of(case: &Path) -> Option<Self> {
        let real = case.canonicalize().ok()?;
        (!real.join("package-manifest.json").exists()).then(|| Self {
            case: strip_windows_extended_prefix(&real),
            real,
            hashes: OnceCell::new(),
        })
    }

    fn hashes(&self) -> &Hashes {
        self.hashes.get_or_init(|| Hashes::read(&self.case))
    }

    /// The files at the place of `path` in the case; none for a path that is
    /// in the case as it is, or that a link leads out of it.
    fn candidates(&self, path: &str) -> Vec<PathBuf> {
        if Path::new(path).starts_with(&self.case) {
            return Vec::new();
        }
        let Some(parts) = parts(path) else {
            return Vec::new();
        };
        // A relative path begins with the name of the case folder, or in it.
        let relative = !absolute(path);
        let own = self.case.file_name().and_then(|name| name.to_str());
        (1..parts.len().saturating_sub(1))
            .filter(|at| matches!(parts[*at], "artifacts" | "evidence"))
            .filter(|at| !relative || *at == 1 && Some(parts[0]) != own)
            .filter(|_| !relative || !matches!(parts[0], "artifacts" | "evidence"))
            .filter_map(|at| join(&self.case, &parts[at..]))
            .filter(|path| {
                path.canonicalize()
                    .is_ok_and(|real| real.starts_with(&self.real) && real.is_file())
            })
            .collect()
    }

    /// What else the answer for a record of `path` depends on.
    pub(crate) fn watched(&self, path: &Path) -> Vec<PathBuf> {
        self.candidates(&path.to_string_lossy())
    }

    fn is(&self, path: &Path, sha256: &str) -> bool {
        let Some((stamp, strong)) = crate::card_volume::file_stamp(path) else {
            return false;
        };
        let sha256 = sha256.to_ascii_lowercase();
        // Compared before, and every change since would show in the stamp.
        let known = (stamp, sha256);
        strong && self.hashes().compared.contains(&known)
            || digest(path, &known.0).is_some_and(|digest| digest == known.1)
    }

    fn now(&self, path: &str, sha256: Option<&str>) -> Now {
        let candidates = self.candidates(path);
        if candidates.is_empty() {
            return Now::AsRecorded;
        }
        let there = absolute(path)
            .then(|| Path::new(path))
            .filter(|there| there.is_file());
        // Another name of the same folder.
        if there
            .and_then(|there| there.canonicalize().ok())
            .is_some_and(|there| {
                candidates
                    .iter()
                    .any(|here| here.canonicalize().is_ok_and(|here| here == there))
            })
        {
            return Now::AsRecorded;
        }
        let Some(sha256) = sha256 else {
            return if there.is_some() {
                Now::AsRecorded
            } else {
                Now::NotProven
            };
        };
        if there.is_some_and(|there| self.is(there, sha256)) {
            return Now::AsRecorded;
        }
        match candidates.into_iter().find(|here| self.is(here, sha256)) {
            Some(here) => Now::At(here),
            None => Now::NotProven,
        }
    }

    /// The new paths in an entry of a lane, or in a JSON result of the case.
    fn entry_now(&self, entry: &Value) -> Vec<(&'static str, PathBuf)> {
        let mut now = Vec::new();
        for (field, hash) in HASHED {
            // Its path is the id that marks are kept under.
            let id = match entry["event"].as_str() {
                Some("carve-file") => &entry["id"],
                Some("recover-inode") => &entry["inode"],
                _ => &Value::Bool(true),
            };
            if field == "output_path" && (id.is_null() || id == "") {
                continue;
            }
            if let (Some(path), Some(hash)) = (entry[field].as_str(), hash_of(entry, hash))
                && let Now::At(here) = self.now(path, Some(hash))
            {
                now.push((field, here));
            }
        }
        now
    }

    pub(crate) fn entry(&self, entry: &mut Value) {
        for (field, here) in self.entry_now(entry) {
            let now = crate::audit::path_string(&here).into();
            entry[recorded_field(field)] = std::mem::replace(&mut entry[field], now);
        }
    }

    /// Where an image is that was made in the case, while the system reports
    /// the file that was inspected: it is too large to be read for this.
    pub(crate) fn image(&self, image: &str, stamp: Option<&str>) -> PathBuf {
        let recorded = PathBuf::from(image);
        if stamp.is_none() || recorded.is_file() {
            return recorded;
        }
        self.candidates(image)
            .into_iter()
            .find(|here| crate::card_volume::known_image_stamp(here).as_deref() == stamp)
            .unwrap_or(recorded)
    }

    fn row_now(&self, row: &Value) -> Now {
        let Some(path) = row["source_path"].as_str() else {
            return Now::AsRecorded;
        };
        if row["source_path_raw_hex"].is_string() {
            return Now::AsRecorded;
        }
        let planned = (row["listed_source"].is_object() && row["merged_from"].is_null())
            .then(|| extracted(path))
            .flatten();
        if !self.outside(path) {
            return Now::AsRecorded;
        }
        let read = |tail: &Vec<&str>| {
            let tail: Vec<_> = tail.iter().map(|part| part.to_string()).collect();
            self.hashes().read.get(&tail).cloned()
        };
        let hash = row["sha256"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| planned.as_ref().and_then(read))
            .or_else(|| self.hashes().of.get(path).cloned().flatten());
        let now = self.now(path, hash.as_deref());
        if now != Now::AsRecorded || hash.is_some() {
            return now;
        }
        // Not read out yet: its place is in this case.
        match planned.and_then(|tail| join(&self.case, &tail)) {
            Some(place) if !Path::new(path).exists() && self.is_free(&place) => Now::At(place),
            _ => now,
        }
    }

    fn outside(&self, path: &str) -> bool {
        !Path::new(path).starts_with(&self.case)
    }

    fn is_free(&self, place: &Path) -> bool {
        place.symlink_metadata().is_err()
            && place
                .ancestors()
                .find(|folder| folder.symlink_metadata().is_ok())
                .and_then(|folder| folder.canonicalize().ok())
                .is_some_and(|folder| folder.starts_with(&self.real))
    }

    /// Where the file of each index row is, for those that are elsewhere. A
    /// row is left alone when another one is of that file already: the case
    /// was indexed again after it had been moved.
    pub(crate) fn rows<'a>(
        &self,
        rows: impl ExactSizeIterator<Item = &'a Value> + Clone,
    ) -> Vec<Option<PathBuf>> {
        let mut now: Vec<_> = rows
            .clone()
            .map(|row| match self.row_now(row) {
                Now::At(here) => Some(here),
                _ => None,
            })
            .collect();
        if now.iter().all(Option::is_none) {
            return now;
        }
        let mut taken: HashSet<String> = rows
            .clone()
            .zip(&now)
            .filter(|(_, now)| now.is_none())
            .filter_map(|(row, _)| crate::model::record_os_path(row))
            .map(|path| crate::lazy_extract::path_key(&path))
            .collect();
        for stale in [false, true] {
            for (row, now) in rows.clone().zip(&mut now) {
                if let Some(path) = &*now
                    && (row["index_status"] == "stale") == stale
                    && !taken.insert(crate::lazy_extract::path_key(path))
                {
                    *now = None;
                }
            }
        }
        now
    }

    /// Index rows as they are to be read; answers whether one was changed.
    fn place_rows(&self, rows: &mut [Value]) -> bool {
        let now = self.rows(rows.iter());
        let mut changed = false;
        for (row, now) in rows.iter_mut().zip(now) {
            let (Value::Object(row), Some(now)) = (row, now) else {
                continue;
            };
            changed = true;
            let path = crate::audit::path_string(&now).into();
            if let Some(recorded) = row.insert("source_path".into(), path) {
                row.insert(recorded_field("source_path"), recorded);
            }
            if row.contains_key("file_url") {
                let url = crate::util::path_to_file_url(&now);
                row.insert("file_url".into(), url.into());
            }
            // A scan after the move did not find it at the old place.
            if now.is_file() {
                row.shift_remove("index_status");
                row.shift_remove("stale_since_unix");
            }
        }
        changed
    }
}

/// The entries of a lane as they are to be read.
pub(crate) fn place_lane(case: &Path, lane: &mut Arc<crate::audit::LaneRows>) {
    let Some(files) = Files::of(case) else {
        return;
    };
    let now: Vec<_> = lane
        .usable()
        .filter(|row| !files.entry_now(&row.value).is_empty())
        .map(|row| row.index)
        .collect();
    if !now.is_empty() {
        let lane = Arc::make_mut(lane);
        now.iter()
            .for_each(|at| files.entry(&mut lane.rows[*at].value));
    }
}

/// The text of `db/videos.jsonl` or `db/video_index.json` as it is to be
/// read. Whatever writes the index reads the file itself.
pub(crate) fn read_index(case: &Path, rel: &str) -> std::io::Result<String> {
    let text = crate::util::read_to_string(&crate::audit::join_rel(case, rel))?;
    let Some(files) = Files::of(case) else {
        return Ok(text);
    };
    if rel.ends_with(".jsonl") {
        // A line that is no row stays what it is.
        let row = |line| serde_json::from_str(line).unwrap_or(Value::Null);
        let mut rows: Vec<Value> = text.lines().map(row).collect();
        if !files.place_rows(&mut rows) {
            return Ok(text);
        }
        let lines = text.lines().zip(rows);
        return Ok(lines
            .map(|(line, row)| match row {
                row if row[recorded_field("source_path")].is_string() => format!("{row}\n"),
                _ => format!("{line}\n"),
            })
            .collect());
    }
    let Ok(mut index) = serde_json::from_str::<Value>(&text) else {
        return Ok(text);
    };
    let changed = index["videos"]
        .as_array_mut()
        .is_some_and(|videos| files.place_rows(videos));
    Ok(if changed { index.to_string() } else { text })
}

/// Whether rows of the index are of files elsewhere that this case may have
/// a place for: what is read then depends on more than the index.
pub(crate) fn may_change(case: &Path, index: &Value) -> bool {
    let Ok(case) = canonicalize_display(case) else {
        return false;
    };
    let rows = index["videos"].as_array().into_iter().flatten();
    rows.filter_map(|row| {
        let recorded = row[recorded_field("source_path")].as_str();
        recorded.or_else(|| row["source_path"].as_str())
    })
    .any(|path| {
        !Path::new(path).starts_with(&case)
            && parts(path).is_some_and(|parts| {
                parts
                    .iter()
                    .any(|part| matches!(*part, "artifacts" | "evidence"))
            })
    })
}

/// Whether `entry` has `path` in `field`, now or as it was written.
pub(crate) fn names(entry: &Value, field: &str, path: &str) -> bool {
    entry[field] == path || entry[recorded_field(field)] == path
}

/// The paths the sources of the proxies had when these were made, by the
/// path they have now: a proxy is named after the former.
pub(crate) fn proxy_sources(case: &Path) -> HashMap<String, Vec<String>> {
    let lane = crate::audit::join_rel(case, "artifacts/proxies/proxy-log.jsonl");
    let mut sources: HashMap<String, Vec<String>> = HashMap::new();
    let Ok(lane) = crate::audit::read_lane_rows_cached(&lane) else {
        return sources;
    };
    for entry in lane.usable().map(|row| &row.value) {
        let was = entry[recorded_field("source_path")].as_str();
        if let (Some(now), Some(was)) = (entry["source_path"].as_str(), was) {
            let all = sources.entry(now.to_owned()).or_default();
            if !all.iter().any(|known| known == was) {
                all.push(was.to_owned());
            }
        }
    }
    sources
}

/// What the report says of it; without `paths` in a redacted one.
pub(crate) fn notes(case: &Path, paths: bool) -> Vec<String> {
    let index = crate::audit::join_rel(case, "db/videos.jsonl");
    let (Some(files), Ok(text)) = (Files::of(case), crate::util::read_to_string(&index)) else {
        return Vec::new();
    };
    let rows = text
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok());
    let (mut found, mut first, mut unproven) = (0, None, 0);
    for row in rows {
        match files.row_now(&row) {
            Now::At(here) if here.is_file() => {
                found += 1;
                first = first.or_else(|| Some((row["source_path"].clone(), here)));
            }
            Now::NotProven => unproven += 1,
            _ => {}
        }
    }
    let mut notes = Vec::new();
    if let Some((was, here)) = first {
        let example = if paths {
            let was = was.as_str().unwrap_or("-");
            format!(" (예: 기록 {was} → 지금 {})", here.display())
        } else {
            String::new()
        };
        notes.push(format!(
            "케이스 폴더가 옮겨짐: 영상 {found}개는 기록된 자리에 없어, 기록된 해시와 같은 것을 확인하고 지금 케이스 폴더의 파일을 읽음{example}. 기록 자체는 그대로 둠"
        ));
    }
    if unproven > 0 {
        notes.push(format!(
            "영상 {unproven}개는 기록된 자리의 파일이 없거나 다르고, 지금 케이스 폴더의 같은 자리에 있는 파일도 기록된 해시로 확인되지 않아 읽지 않음 — 바뀐 파일일 수 있으니 확인하십시오"
        ));
    }
    notes
}

#[cfg(test)]
#[path = "case_move_tests.rs"]
mod tests;
