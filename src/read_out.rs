//! Which hash a file read out of an image has on the pages, in the report,
//! in a sign-off and in the lists: the one way for it.
//!
//! What was read out lies at a path; what it is said to be is a file of an
//! image: this image, this name, size and inode. Every earlier rule inferred
//! the second from the first (same path, same card digest, an extraction
//! record, an earlier verdict on the images) and was wrong when two cards
//! were nearly the same. So nothing is inferred here:
//!
//! **A hash is stated only when the bytes the image holds for this name,
//! size and inode were read and equal the bytes of the file, and neither
//! the image, since it was indexed, nor the file has changed. No image, no
//! hash.**
//!
//! [`compare`] does that and logs a `compare-read-out` entry; [`ReadOuts`]
//! only looks for one that fits. A report compares what has none first
//! ([`settle`]); where the file system does not show every change it
//! compares again.
//!
//! What is not confirmed is still shown and played, with its reason. Only
//! what was made of a file known to be another one is left out.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ReadOut {
    /// SHA-256 of what the image holds and of the file, which are equal.
    Confirmed(String),
    /// The file is not the one that was compared any more; SHA-256 of what
    /// the image holds.
    Changed(String),
    /// Why nothing can be said.
    Unconfirmed(String),
    /// The same until the image is indexed again.
    Stale(String),
    /// Why the file is not what the image holds.
    Foreign(String),
}

const CHANGED: &str = "이미지와 견준 뒤 꺼낸 파일이 바뀜";

impl ReadOut {
    pub(crate) fn sha256(&self) -> Option<&str> {
        match self {
            Self::Confirmed(sha256) => Some(sha256),
            _ => None,
        }
    }

    fn why(&self) -> Option<&str> {
        match self {
            Self::Confirmed(_) => None,
            Self::Changed(_) => Some(CHANGED),
            Self::Unconfirmed(why) | Self::Stale(why) | Self::Foreign(why) => Some(why),
        }
    }
}

/// `hash_status` of such a row on the pages.
const UNCONFIRMED: &str = "unconfirmed";

/// Audit event of one comparison.
const COMPARE_EVENT: &str = "compare-read-out";
const EQUAL: &str = "equal";
const DIFFERS: &str = "differs";
/// Not equal, and the image may be the wrong one as well as the file.
const REPLACED: &str = "image-replaced";
/// The image has no such file now.
const NOT_LISTED: &str = "not-listed";
const NO_RECORD: &str = "이 파일을 꺼낸 기록을 찾지 못해 견줄 수 없음";
/// Set in an entry of an image file that was not as indexed any more.
const AFTER: &str = "image_file_changed";

/// A file of the case and what it is said to be.
struct Claim {
    ids: Vec<String>,
    /// The image as recorded, and where that file is now.
    image: String,
    image_at: PathBuf,
    offset: u64,
    path: PathBuf,
    /// The image file the record was made from.
    made_of: MadeOf,
    what: What,
}

enum MadeOf {
    /// Its stamp when it was listed or searched.
    Stamp(String),
    /// By a version without stamps, which the image is older than, or not.
    Older { changed: bool },
    /// The read-out itself is the record.
    ReadOut,
}

enum What {
    /// A listed file of the image: a row of the index.
    Live {
        inode: String,
        /// The name the image gives it; rows of older versions only have the
        /// path it was read out to.
        name: Option<String>,
        relative: String,
        size: Option<u64>,
        volume: Option<String>,
        own_sha256: Option<String>,
    },
    /// A deleted or free-space find, as its read-out recorded it.
    Find {
        record: serde_json::Value,
        /// The playable file made of the read-out.
        rebuilt: Option<serde_json::Value>,
    },
}

impl Claim {
    /// What is compared, apart from the image: an entry of another subject
    /// says nothing about this claim.
    fn subject(&self) -> serde_json::Value {
        match &self.what {
            What::Live {
                inode,
                name,
                relative,
                size,
                ..
            } => serde_json::json!({
                "inode": inode, "size": size, "name": name.as_ref().unwrap_or(relative),
            }),
            What::Find { record, rebuilt } => {
                let mut subject = serde_json::json!({
                    "event": record["event"], "name": find_name(record),
                    "read_sha256": record["sha256"],
                });
                for place in ["inode", "byte_runs", "unit_runs", "stream_offset"] {
                    if !record[place].is_null() {
                        subject[place] = record[place].clone();
                    }
                }
                if let Some(rebuilt) = rebuilt {
                    subject["rebuilt_sha256"] = rebuilt["sha256"].clone();
                }
                subject
            }
        }
    }

    /// Whether the image file is not as it was when the record was made. A
    /// copy or another attribute does that as well as another content.
    fn stale(&self, stamp: &str) -> bool {
        match &self.made_of {
            MadeOf::Stamp(made_of) => made_of != stamp,
            MadeOf::Older { changed } => *changed,
            MadeOf::ReadOut => false,
        }
    }

    fn only_times(&self) -> String {
        format!(
            "이미지 파일의 기록 시각이 색인 때와 다름, 내용이 바뀌었는지는 모름({})",
            self.image
        )
    }

    /// Hashes the file had when it was what the image held as indexed.
    fn as_indexed(&self, lane: &Lane) -> Vec<String> {
        let subject = self.subject();
        let of_index = |entry: &serde_json::Value| match &self.made_of {
            MadeOf::Stamp(made_of) => entry["image_stamp"] == made_of.as_str(),
            MadeOf::Older { .. } => entry["event"] == COMPARE_EVENT && entry[AFTER].is_null(),
            MadeOf::ReadOut => false,
        };
        let equal = lane
            .compared(self)
            .filter(|entry| entry["result"] == EQUAL && entry["subject"] == subject);
        let read = match &self.what {
            What::Live { .. } => lane.reads.get(&key(&self.path)).map(|read| (read, read)),
            What::Find { record, rebuilt } => Some((record, rebuilt.as_ref().unwrap_or(record))),
        };
        equal
            .map(|entry| (entry, entry))
            .chain(read)
            .filter(|(from, _)| of_index(from))
            .filter_map(|(_, file)| file["sha256"].as_str().map(str::to_owned))
            .collect()
    }

    /// The answer for an image file that is not as it was when the record was
    /// made: equal only if the file is what both hold, and the image called
    /// changed only if bytes showed it.
    fn after_change(&self, lane: &Lane, outcome: Outcome) -> Outcome {
        let before = self.as_indexed(lane);
        let as_before = outcome.file_sha256.as_ref().is_some_and(|file| {
            before
                .iter()
                .any(|sha256| sha256.eq_ignore_ascii_case(file))
        });
        let other_card = match &self.what {
            What::Live {
                volume: Some(volume),
                ..
            } => crate::recovery_scan::image_key(&self.image_at, self.offset)
                .is_some_and(|now| volume.split('+').next() != Some(&now)),
            _ => false,
        };
        let equal = outcome.result == EQUAL;
        if equal && as_before && !other_card {
            return outcome;
        }
        let why = if other_card || outcome.result == NOT_LISTED || as_before && !equal {
            format!("색인한 뒤 이미지가 바뀜({})", self.image)
        } else if equal {
            self.only_times()
        } else {
            format!("{}. {}", outcome.why, self.only_times())
        };
        Outcome {
            result: REPLACED,
            sha256: None,
            why,
            ..outcome
        }
    }

    fn native(&self) -> bool {
        match &self.what {
            What::Live { inode, .. } => crate::native_image::is_native_inode(inode),
            What::Find { record, .. } => {
                record["event"] == "recover-fat-entry"
                    || record["inode"]
                        .as_str()
                        .is_some_and(crate::native_image::is_native_inode)
            }
        }
    }
}

fn find_name(record: &serde_json::Value) -> Option<&str> {
    // The name of a free-space find is a guess about who wrote there.
    if record["event"] == "recover-unallocated" {
        return None;
    }
    ["original_path", "card_path"]
        .iter()
        .find_map(|field| record[*field].as_str())
        .filter(|name| !name.is_empty())
}

/// The same for every way to name the folder of a file: a case may be opened
/// through a link or, on Windows, by a short name (`RUNNER~1`).
fn key(path: &Path) -> String {
    use std::time::{Duration, Instant};
    type Folders = HashMap<PathBuf, (Instant, PathBuf)>;
    // One request asks many times.
    static FOLDERS: LazyLock<Mutex<Folders>> = LazyLock::new(Default::default);
    let folder = |parent: &Path| {
        let mut known = FOLDERS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((seen, folder)) = known.get(parent)
            && seen.elapsed() < Duration::from_secs(2)
        {
            return Some(folder.clone());
        }
        let folder = crate::util::canonicalize_display(parent).ok()?;
        known.insert(parent.to_owned(), (Instant::now(), folder.clone()));
        Some(folder)
    };
    let named = path
        .parent()
        .and_then(folder)
        .zip(path.file_name())
        .map(|(folder, name)| folder.join(name));
    crate::lazy_extract::path_key(
        &named.unwrap_or_else(|| crate::util::strip_windows_extended_prefix(path)),
    )
}

fn image_name(image: &str) -> String {
    crate::scan::source_key(Path::new(image))
}

type Records = HashMap<String, serde_json::Value>;

/// The lane as this module needs it: the last read-out of each path, and the
/// comparisons.
struct Lane {
    reads: Records,
    /// By the path of the file, oldest first.
    compared: HashMap<String, Vec<serde_json::Value>>,
    inspections: Vec<crate::card_volume::Inspection>,
}

impl Lane {
    fn load(root: &Path) -> Self {
        let mut lane = Self {
            reads: HashMap::new(),
            compared: HashMap::new(),
            inspections: crate::card_volume::history(root).unwrap_or_default(),
        };
        let Ok(rows) =
            crate::audit::read_lane_rows_cached(&root.join("evidence/logs/tsk-audit.jsonl"))
        else {
            return lane;
        };
        for row in rows.usable().map(|row| &row.value) {
            match row["event"].as_str() {
                Some(COMPARE_EVENT) => {
                    if let Some(path) = row["file_path"].as_str() {
                        let at = lane.compared.entry(key(Path::new(path))).or_default();
                        at.push(row.clone());
                    }
                }
                Some(
                    "extract-inode"
                    | "recover-inode"
                    | "recover-fat-entry"
                    | "recover-unallocated"
                    | "repair-video",
                ) => {
                    if let Some(path) = row["output_path"].as_str() {
                        let path = crate::util::resolve_case_artifact_path(root, path);
                        lane.reads.insert(key(&path), row.clone());
                    }
                }
                _ => {}
            }
        }
        lane
    }

    /// Whether the image file as it is now was inspected.
    fn inspected(&self, claim: &Claim, stamp: &str) -> bool {
        let names = [
            image_name(&claim.image),
            image_name(&claim.image_at.to_string_lossy()),
        ];
        self.inspections.iter().any(|seen| {
            names.contains(&seen.image)
                && seen.offset == claim.offset
                && seen.stamp.as_deref() == Some(stamp)
        })
    }

    /// The comparisons of this file with this image.
    fn compared<'a>(
        &'a self,
        claim: &'a Claim,
    ) -> impl DoubleEndedIterator<Item = &'a serde_json::Value> {
        let name = image_name(&claim.image);
        self.compared
            .get(&key(&claim.path))
            .into_iter()
            .flatten()
            .filter(move |entry| {
                entry["partition_offset"] == claim.offset
                    && entry["image_path"].as_str().map(image_name).as_deref() == Some(&name)
            })
    }
}

/// Everything in the case that is said to be a file of an image.
fn claims(root: &Path, lane: &Lane) -> Vec<Claim> {
    // An image may lie in the case, and is moved with it.
    let files = crate::case_move::Files::of(root);
    let now_at = |image: &str, stamp: &serde_json::Value| match &files {
        Some(files) => files.image(image, stamp.as_str()),
        None => PathBuf::from(image),
    };
    let mut claims = Vec::new();
    let mut taken = HashSet::new();
    let mut older = HashMap::new();
    let mut made_of = |stamp: &serde_json::Value, image: &str, offset: u64| {
        if let Some(stamp) = stamp.as_str() {
            return MadeOf::Stamp(stamp.to_owned());
        }
        let changed = *older.entry((image.to_owned(), offset)).or_insert_with(|| {
            crate::card_volume::changed_since_old_inspection(root, Path::new(image), offset)
        });
        MadeOf::Older { changed }
    };
    let (rows, _) = crate::scan::index_values(root).unwrap_or_default();
    for row in &rows {
        let owner = &row["listed_source"];
        let (Some(id), Some(path)) = (row["id"].as_str(), crate::model::record_os_path(row)) else {
            continue;
        };
        if !owner.is_object() {
            continue;
        }
        taken.insert(key(&path));
        let text = |value: &serde_json::Value| value.as_str().map(str::to_owned);
        let image = text(&owner["image_path"]).unwrap_or_default();
        let offset = owner["partition_offset"].as_u64().unwrap_or(0);
        claims.push(Claim {
            ids: vec![id.to_owned()],
            made_of: made_of(&owner["image_stamp"], &image, offset),
            image_at: now_at(&image, &owner["image_stamp"]),
            image,
            offset,
            path,
            what: What::Live {
                inode: text(&owner["inode"]).unwrap_or_default(),
                name: text(&owner["card_path"]).filter(|name| !name.is_empty()),
                relative: text(&row["relative_path"]).unwrap_or_default(),
                size: row["size_bytes"].as_u64().filter(|size| *size > 0),
                volume: crate::volume_identity::stored(owner["volume_key"].as_str()),
                own_sha256: text(&row["sha256"]),
            },
        });
    }
    let find = |path: &Path| {
        let last = lane.reads.get(&key(path))?;
        if last["event"] != "repair-video" {
            return Some((last.clone(), None));
        }
        let raw = lane.reads.get(&key(&path.with_extension("raw")))?;
        (raw["sha256"].is_string() && raw["sha256"] == last["source_sha256"])
            .then(|| (raw.clone(), Some(last.clone())))
    };
    let candidates = crate::recovery_scan::viewer_candidates(root);
    for row in &candidates {
        let (Some(id), Some(image), Some(preview)) = (
            row["id"].as_str(),
            row["image_path"].as_str(),
            row["preview_path"].as_str(),
        ) else {
            continue;
        };
        let path = root.join(preview);
        // A card was read while it was plugged in; it is no image.
        if image.starts_with(crate::card_recovery::CARD_PREFIX) || !taken.insert(key(&path)) {
            continue;
        }
        // A file nothing is recorded of cannot be compared, and says so.
        let Some((record, rebuilt)) =
            find(&path).or_else(|| path.is_file().then_some((serde_json::Value::Null, None)))
        else {
            continue;
        };
        let mut ids = vec![id.to_owned()];
        ids.extend(
            ["id", "candidate_id"]
                .iter()
                .filter_map(|field| record[*field].as_str())
                .filter(|other| *other != id)
                .map(str::to_owned),
        );
        claims.push(Claim {
            ids,
            image: image.to_owned(),
            image_at: now_at(image, &row["image_stamp"]),
            offset: row["partition_offset"].as_u64().unwrap_or(0),
            path,
            made_of: made_of(
                &row["image_stamp"],
                image,
                row["partition_offset"].as_u64().unwrap_or(0),
            ),
            what: What::Find { record, rebuilt },
        });
    }
    let mut others: Vec<_> = lane.reads.iter().collect();
    others.sort_by_key(|(at, _)| *at);
    for (at, record) in others {
        let (Some(image), Some(path)) = (
            record["image_path"].as_str(),
            record["output_path"].as_str(),
        ) else {
            continue;
        };
        if record["event"] == "repair-video"
            || image.starts_with(crate::card_recovery::CARD_PREFIX)
            || taken.contains(at)
        {
            continue;
        }
        claims.push(Claim {
            ids: (record["event"] == "recover-inode")
                .then(|| crate::tsk::recovered_record_id(record))
                .into_iter()
                .collect(),
            image: image.to_owned(),
            image_at: now_at(image, &record["image_stamp"]),
            offset: record["partition_offset"].as_u64().unwrap_or(0),
            path: crate::util::resolve_case_artifact_path(root, path),
            made_of: MadeOf::ReadOut,
            what: What::Find {
                record: record.clone(),
                rebuilt: None,
            },
        });
    }
    claims
}

/// The state of a claim, and whether a comparison has answered it for the
/// image and the file as they are.
fn state_of(claim: &Claim, lane: &Lane, image: Option<&str>) -> Option<(ReadOut, bool)> {
    let file = crate::card_volume::file_stamp(&claim.path).map(|(stamp, _)| stamp);
    let unconfirmed = |why: String| Some((ReadOut::Unconfirmed(why), false));
    if file.is_none() {
        return match &claim.what {
            What::Live {
                own_sha256: None, ..
            } if !lane.reads.contains_key(&key(&claim.path)) => None,
            _ => unconfirmed("꺼낸 파일이 없음".into()),
        };
    }
    if matches!(&claim.what, What::Find { record, .. } if record.is_null()) {
        return Some((ReadOut::Unconfirmed(NO_RECORD.into()), true));
    }
    let Some(image) = image else {
        return unconfirmed(format!("이미지가 제자리에 없음({})", claim.image));
    };
    let stale = claim.stale(image);
    let (subject, path) = (claim.subject(), key(&claim.path));
    let entry = lane
        .compared(claim)
        .rev()
        .filter(|entry| entry["image_stamp"] == image && entry["subject"] == subject)
        // What was said before the image was indexed again.
        .find(|entry| stale || entry[AFTER].is_null() || entry["result"] == EQUAL);
    let same_file = entry.is_some_and(|entry| entry["file_stamp"].as_str() == file.as_deref());
    if let Some(entry) = entry {
        let sha256 = entry["sha256"].as_str().map(str::to_owned);
        match (entry["result"].as_str(), sha256) {
            (Some(EQUAL), Some(sha256)) => {
                let own = match &claim.what {
                    What::Live { own_sha256, .. } => own_sha256.as_ref(),
                    What::Find { .. } => None,
                };
                let same = same_file && own.is_none_or(|own| own.eq_ignore_ascii_case(&sha256));
                return Some(if same {
                    (ReadOut::Confirmed(sha256), true)
                } else {
                    (ReadOut::Changed(sha256), same_file)
                });
            }
            (Some(result), _) if same_file => {
                let why = entry["why"].as_str().unwrap_or("-").to_owned();
                return Some(match result {
                    // Indexed again already: the image's videos have records
                    // of their own, and this one stays what it was.
                    _ if stale && lane.inspected(claim, image) => (
                        ReadOut::Unconfirmed(format!(
                            "{why} — 이 기록은 앞서 색인한 내용의 것이고, 지금 이미지의 영상은 따로 색인됨"
                        )),
                        true,
                    ),
                    _ if stale => (
                        ReadOut::Stale(format!(
                            "{why} — 화면에서 [이미지 다시 색인]을 누르거나 이미지를 다시 검사하고 색인하세요"
                        )),
                        true,
                    ),
                    DIFFERS => (ReadOut::Foreign(why), true),
                    _ => (ReadOut::Unconfirmed(why), true),
                });
            }
            _ => {}
        }
    }
    // Not compared yet. What its extraction wrote down can still show that
    // the file is another one's.
    if let What::Live {
        inode,
        name,
        volume: Some(volume),
        ..
    } = &claim.what
        && let Some(record) = lane.reads.get(&path)
        && let Some(read) = crate::volume_identity::stored(record["volume_key"].as_str())
        && (read != *volume
            || record["partition_offset"] != claim.offset
            || record["inode"] != inode.as_str()
                && record["original_path"].as_str() != name.as_deref())
    {
        let why = format!(
            "이 자리의 파일은 다른 이미지에서 꺼낸 것({})",
            record["image_path"].as_str().unwrap_or("-")
        );
        return Some((ReadOut::Foreign(why), false));
    }
    if stale {
        return unconfirmed(claim.only_times());
    }
    unconfirmed("이미지의 원본과 아직 견주지 않음".into())
}

/// The files read out of images, by record id and by path. A record without
/// an answer is of no image or was not read out yet.
#[derive(Default)]
pub(crate) struct ReadOuts {
    states: Vec<ReadOut>,
    ids: HashMap<String, usize>,
    paths: HashMap<String, usize>,
    /// Case paths of finds as the lane spells them, for the pages.
    spelled: Vec<(String, usize)>,
    /// Hashes that were confirmed for a record at any time.
    proven: HashSet<(String, String)>,
    /// By id: the hash confirmed last, and the one its read-out wrote down.
    last: HashMap<String, (String, Option<String>)>,
    images: Vec<PathBuf>,
    files: Vec<PathBuf>,
}

impl ReadOuts {
    fn of(&self, id: &str) -> Option<&ReadOut> {
        self.ids.get(id).map(|at| &self.states[*at])
    }

    pub(crate) fn at(&self, path: &Path) -> Option<&ReadOut> {
        self.paths.get(&key(path)).map(|at| &self.states[*at])
    }

    #[cfg(test)]
    pub(crate) fn sha256(&self, id: &str) -> Option<&str> {
        self.of(id)?.sha256()
    }

    /// Whether what was made of the file at the record's path is another's.
    pub(crate) fn foreign(&self, id: &str) -> bool {
        matches!(self.of(id), Some(ReadOut::Foreign(_)))
    }

    /// The hash of a record, given the one the record itself has.
    pub(crate) fn hash_of(&self, id: &str, own: Option<String>) -> Option<String> {
        match self.of(id) {
            Some(state) => state.sha256().map(str::to_owned),
            None => own,
        }
    }

    /// What the file of a record should hash to: also when it does not any
    /// more, which a re-hash is to find.
    pub(crate) fn expected(&self, id: &str, own: Option<String>) -> Option<String> {
        match self.of(id) {
            Some(ReadOut::Confirmed(sha256) | ReadOut::Changed(sha256)) => Some(sha256.clone()),
            Some(_) => None,
            None => own,
        }
    }

    /// The hash that was confirmed last, when `now` shows that the file was
    /// changed since: it is neither that one nor what was read out later.
    /// This needs no image: it speaks of the file.
    pub(crate) fn changed_from(&self, id: &str, now: &str) -> Option<&str> {
        let (confirmed, read) = self.last.get(id)?;
        let same = |hash: &str| hash.eq_ignore_ascii_case(now);
        (!same(confirmed) && !read.as_deref().is_some_and(same)).then_some(confirmed)
    }

    /// Whether this hash was confirmed for the record once. It says nothing
    /// about the image now: a sealed package is checked without it.
    pub(crate) fn was_confirmed(&self, id: &str, sha256: &str) -> bool {
        self.proven
            .contains(&(id.to_owned(), sha256.to_ascii_lowercase()))
    }

    /// The index as the pages show it: rows with the hash of their own file,
    /// or without any fact taken from another's, and `read_outs`, which says
    /// which. A `report` states no fact of a file that is not confirmed.
    pub(crate) fn annotate(&self, index: &mut serde_json::Value, report: bool) {
        const FACTS: [&str; 10] = [
            "sha256",
            "duration_seconds",
            "format_name",
            "video_codec",
            "audio_codec",
            "width",
            "height",
            "fps",
            "ffprobe",
            "ffprobe_ok",
        ];
        if !index.is_object() {
            return;
        }
        for row in index["videos"].as_array_mut().into_iter().flatten() {
            match row["id"].as_str().and_then(|id| self.of(id)) {
                Some(ReadOut::Confirmed(sha256)) => row["sha256"] = sha256.as_str().into(),
                Some(state) => {
                    let all = report || matches!(state, ReadOut::Foreign(_));
                    for fact in &FACTS[..if all { FACTS.len() } else { 1 }] {
                        row[*fact] = serde_json::Value::Null;
                    }
                    row["hash_status"] = UNCONFIRMED.into();
                }
                None => {}
            }
        }
        index["read_outs"] = self.to_json();
    }

    /// `{<id> or "path:<output path>": {"sha256": …} | {"unconfirmed": <why>,
    /// "foreign": …}}` for the pages.
    pub(crate) fn to_json(&self) -> serde_json::Value {
        let json = |state: &ReadOut| match state {
            ReadOut::Confirmed(sha256) => serde_json::json!({ "sha256": sha256 }),
            ReadOut::Foreign(why) => serde_json::json!({ "unconfirmed": why, "foreign": true }),
            ReadOut::Stale(why) => serde_json::json!({ "unconfirmed": why, "stale": true }),
            other => serde_json::json!({ "unconfirmed": other.why() }),
        };
        let ids = self.ids.iter().map(|(id, at)| (id.clone(), *at));
        let paths = self
            .spelled
            .iter()
            .map(|(path, at)| (format!("path:{path}"), *at));
        ids.chain(paths)
            .map(|(name, at)| (name, json(&self.states[at])))
            .collect::<serde_json::Map<_, _>>()
            .into()
    }

    /// Of a case or a package. Looks up only; read again when the index, the
    /// lanes, an image or a file has changed.
    pub(crate) fn load(root: &Path) -> Arc<Self> {
        type Known = HashMap<PathBuf, (String, Arc<ReadOuts>)>;
        static KNOWN: LazyLock<Mutex<Known>> = LazyLock::new(Default::default);
        let known = || KNOWN.lock().unwrap_or_else(|e| e.into_inner());
        let state_of = |read: &Self| {
            let file = |rel: &str| crate::media_receipt::stamp(&root.join(rel));
            let images: Vec<_> = read
                .images
                .iter()
                .map(|image| crate::card_volume::known_image_stamp(image))
                .collect();
            let files: Vec<_> = read
                .files
                .iter()
                .map(|file| crate::card_volume::file_stamp(file))
                .collect();
            let scan = crate::recovery_scan::newest_named(root, "recovery-candidates-", ".jsonl");
            let state = format!(
                "{:?}{:?}{scan:?}{images:?}{files:?}",
                file("db/videos.jsonl"),
                file("evidence/logs/tsk-audit.jsonl")
            );
            crate::sha256::digest_bytes(state.as_bytes())
        };
        let before = known().get(root).cloned();
        if let Some((state, read)) = before
            && state == state_of(&read)
        {
            return read;
        }
        let read = Arc::new(Self::read(root));
        let state = state_of(&read);
        known().insert(root.to_owned(), (state, read.clone()));
        read
    }

    fn read(root: &Path) -> Self {
        let lane = Lane::load(root);
        let mut out = Self::default();
        let mut stamps: HashMap<PathBuf, Option<String>> = HashMap::new();
        let files = crate::case_move::Files::of(root);
        for claim in claims(root, &lane) {
            let stamp = stamps.entry(claim.image_at.clone()).or_insert_with(|| {
                out.images.push(claim.image_at.clone());
                crate::card_volume::known_image_stamp(&claim.image_at)
            });
            if let Some(files) = &files {
                out.files.extend(files.watched(&claim.path));
            }
            let Some((state, _)) = state_of(&claim, &lane, stamp.as_deref()) else {
                continue;
            };
            out.files.push(claim.path.clone());
            let at = out.states.len();
            out.states.push(state);
            out.paths.insert(key(&claim.path), at);
            if let What::Find { record, rebuilt } = &claim.what {
                let spelled = [Some(record), rebuilt.as_ref()].into_iter().flatten();
                out.spelled.extend(
                    spelled
                        .filter_map(|record| record["output_path"].as_str())
                        .map(|path| (path.to_owned(), at)),
                );
            } else {
                let read = lane.reads.get(&key(&claim.path));
                let logged = read.and_then(|record| record["output_path"].as_str());
                out.spelled.extend(logged.map(|path| (path.to_owned(), at)));
            }
            out.spelled
                .push((crate::audit::path_string(&claim.path), at));
            let subject = claim.subject();
            let compared = lane.compared.get(&key(&claim.path));
            for entry in compared.into_iter().flatten() {
                if entry["result"] == EQUAL
                    && entry["subject"] == subject
                    && let Some(sha256) = entry["sha256"].as_str()
                {
                    let read = match lane.reads.get(&key(&claim.path)) {
                        Some(record) => record["sha256"].as_str().map(str::to_owned),
                        None => None,
                    };
                    for id in &claim.ids {
                        let last = (sha256.to_owned(), read.clone());
                        out.last.insert(id.clone(), last);
                    }
                    out.proven.extend(
                        claim
                            .ids
                            .iter()
                            .map(|id| (id.clone(), sha256.to_ascii_lowercase())),
                    );
                }
            }
            out.ids.extend(claim.ids.into_iter().map(|id| (id, at)));
        }
        out
    }
}

struct Outcome {
    result: &'static str,
    sha256: Option<String>,
    file_stamp: String,
    file_sha256: Option<String>,
    why: String,
}

/// Reads what the image holds for the claim, and the file, now.
fn compare_one(
    case: &Path,
    claim: &Claim,
    listing: &Result<Vec<crate::tsk::ListedNow>, String>,
) -> Result<Outcome, String> {
    if matches!(&claim.what, What::Find { record, .. } if record.is_null()) {
        return Err(NO_RECORD.into());
    }
    let image = &*claim.image_at;
    let stamp = || {
        crate::card_volume::file_stamp(&claim.path)
            .map(|(stamp, _)| stamp)
            .ok_or("꺼낸 파일이 없음")
    };
    let file_stamp = stamp()?;
    let outcome = |result, file_sha256: Option<String>, why: String| {
        Ok(Outcome {
            result,
            sha256: file_sha256.clone().filter(|_| result == EQUAL),
            file_stamp: file_stamp.clone(),
            file_sha256,
            why,
        })
    };
    let not_listed = || {
        outcome(
            NOT_LISTED,
            None,
            format!(
                "지금 이미지({})에 이 이름·크기·번호의 파일이 없음 — 이미지를 다시 검사하십시오",
                image.display()
            ),
        )
    };
    let compared = |err| format!("이미지와 견주지 못함: {err}");
    let listed = || listing.as_ref().map_err(|err| compared(err.clone()));
    let held = match &claim.what {
        What::Live {
            inode,
            name,
            relative,
            size,
            ..
        } => {
            let named = |file: &crate::tsk::ListedNow| match name {
                Some(name) => file.path == *name,
                None => {
                    let relative = Path::new(relative);
                    crate::lazy_extract::extracted_relative_path(&file.path) == relative
                        || crate::lazy_extract::legacy_extracted_relative_path(&file.path)
                            == relative
                }
            };
            let Some(file) = listed()?.iter().find(|file| {
                !file.deleted
                    && file.inode == *inode
                    && named(file)
                    && size.is_none_or(|size| file.size.is_none_or(|now| now == size))
            }) else {
                return not_listed();
            };
            if crate::native_image::is_native_inode(inode) {
                crate::tsk::runs_digest(image, &file.runs, u64::MAX)
            } else {
                crate::tsk::inode_digest(
                    image,
                    &crate::tsk::TskRecoverOptions {
                        partition_offset: claim.offset,
                        inode: inode.clone(),
                        output_path: None,
                        recover_deleted: false,
                        include_slack: false,
                        skip_sparse_holes: true,
                        icat_bin: "icat".to_owned(),
                        timeout_secs: None,
                        extract: true,
                    },
                )
            }
        }
        What::Find { record, .. } => {
            if let Some(name) = find_name(record) {
                let bare = |name: &str| name.trim_end_matches(" (deleted)").to_owned();
                let size = record["declared_size"].as_u64();
                let inode = record["inode"].as_str();
                if !listed()?.iter().any(|file| {
                    bare(&file.path) == bare(name)
                        && inode.is_none_or(|inode| inode == file.inode)
                        && size.is_none_or(|size| file.size == Some(size))
                }) {
                    return not_listed();
                }
            }
            crate::tsk::recorded_digest(image, record)
        }
    }
    .map_err(compared)?;
    let file = crate::audit::digest_file(&claim.path)?;
    if stamp()? != file_stamp {
        return Err("견주는 동안 꺼낸 파일이 바뀜".into());
    }
    let equal = match &claim.what {
        What::Find {
            record,
            rebuilt: Some(rebuilt),
        } => record["sha256"] == held && rebuilt["sha256"] == file,
        _ => held == file,
    };
    if equal {
        return outcome(EQUAL, Some(file), String::new());
    }
    let volume = match &claim.what {
        What::Live { volume, .. } => volume.clone(),
        What::Find { record, .. } => crate::volume_identity::stored(record["volume_key"].as_str()),
    };
    // Another card's image may have been saved over the one it was read from.
    if volume.is_none()
        || crate::card_volume::settled(case, image, claim.offset)
            .is_some_and(|now| volume.as_ref() != Some(&now))
    {
        return outcome(
            REPLACED,
            Some(file),
            format!(
                "꺼낸 파일이 지금 이미지({})의 내용과 다름 — 이미지를 다시 검사하십시오",
                image.display()
            ),
        );
    }
    outcome(
        DIFFERS,
        Some(file),
        format!("꺼낸 파일이 이미지({})의 내용과 다름", image.display()),
    )
}

/// Compares `claims` with their images and logs each answer. What could not
/// be read is returned with the reason.
fn compare(
    case: &Path,
    mut claims: Vec<Claim>,
    progress: &mut dyn FnMut(usize, usize),
) -> Vec<(Claim, Result<&'static str, String>)> {
    let place = |claim: &Claim| (claim.image_at.clone(), claim.offset, claim.native());
    claims.sort_by_key(&place);
    let total = claims.len();
    let lane = Lane::load(case);
    let mut done = Vec::with_capacity(total);
    let mut rest = claims.into_iter().peekable();
    while let Some(first) = rest.next() {
        let at = place(&first);
        let image = first.image_at.clone();
        let mut group = vec![first];
        while let Some(next) = rest.next_if(|claim| place(claim) == at) {
            group.push(next);
        }
        let image = &*image;
        let Some((stamp, _)) = crate::card_volume::image_stamp_now(image) else {
            done.extend(group.into_iter().map(|claim| {
                let why = format!("이미지가 제자리에 없음({})", claim.image);
                (claim, Err(why))
            }));
            progress(done.len(), total);
            continue;
        };
        let listing = if at.2 {
            crate::native_image::list_now(image, at.1)
        } else {
            crate::tsk::list_now(image, at.1)
        };
        let mut outcomes = Vec::with_capacity(group.len());
        for claim in &group {
            progress(done.len() + outcomes.len(), total);
            let mut outcome = compare_one(case, claim, &listing);
            if claim.stale(&stamp) {
                outcome = outcome.map(|outcome| claim.after_change(&lane, outcome));
            }
            outcomes.push(outcome);
        }
        // All of it was read from one and the same image.
        let still = crate::card_volume::image_stamp_now(image).map(|(stamp, _)| stamp);
        for (claim, outcome) in group.into_iter().zip(outcomes) {
            let result = if still.as_ref() == Some(&stamp) {
                outcome.and_then(|outcome| log(case, &lane, &claim, &stamp, &outcome))
            } else {
                Err("견주는 동안 이미지가 바뀜".into())
            };
            done.push((claim, result));
        }
        progress(done.len(), total);
    }
    done
}

fn log(
    case: &Path,
    lane: &Lane,
    claim: &Claim,
    image_stamp: &str,
    outcome: &Outcome,
) -> Result<&'static str, String> {
    let mut entry = serde_json::json!({
        "schema_version": 1,
        "event": COMPARE_EVENT,
        "compared_unix": crate::util::now_unix()?,
        "record_id": claim.ids.first(),
        "image_path": claim.image,
        "image_stamp": image_stamp,
        "partition_offset": claim.offset,
        "subject": claim.subject(),
        "file_path": crate::audit::path_string(&claim.path),
        "file_stamp": outcome.file_stamp,
        "result": outcome.result,
        "sha256": outcome.sha256,
    });
    if claim.stale(image_stamp) {
        entry[AFTER] = true.into();
    }
    if !outcome.why.is_empty() {
        entry["why"] = outcome.why.as_str().into();
    }
    // The same answer again is no news.
    let known = lane
        .compared(claim)
        .rev()
        .find(|old| old["subject"] == entry["subject"]);
    if known.is_none_or(|old| {
        ["image_stamp", "file_stamp", "result", "sha256", AFTER]
            .iter()
            .any(|field| old[*field] != entry[*field])
    }) {
        crate::tsk::append_tsk_audit(case, &entry.to_string())?;
    }
    Ok(outcome.result)
}

/// The claims a comparison has not answered for the image and the file as
/// they are; with `strict` also those where a change might not show.
fn open_claims(case: &Path, strict: bool) -> Vec<Claim> {
    let lane = Lane::load(case);
    let mut stamps = HashMap::new();
    claims(case, &lane)
        .into_iter()
        .filter(|claim| {
            let stamp: &Option<(String, bool)> = stamps
                .entry(claim.image_at.clone())
                .or_insert_with(|| crate::card_volume::image_stamp_now(&claim.image_at));
            let Some((stamp, strong)) = stamp else {
                return false;
            };
            let weak = strict
                && !(*strong
                    && crate::card_volume::file_stamp(&claim.path)
                        .is_some_and(|(_, strong)| strong));
            state_of(claim, &lane, Some(stamp)).is_some_and(|(state, answered)| {
                claim.path.is_file() && (weak || !answered && state.sha256().is_none())
            })
        })
        .collect()
}

/// Before a page or list states hashes: compares what no comparison has
/// answered yet. `strict` for a report.
pub(crate) fn settle(case: &Path, strict: bool) {
    let open = open_claims(case, strict);
    if open.is_empty() {
        return;
    }
    let mut job = Progress::new(case);
    let done = compare(case, open, &mut |done, total| job.show(done, total));
    job.finish();
    let equal = done
        .iter()
        .filter(|(_, result)| *result == Ok(EQUAL))
        .count();
    println!(
        "read-outs compared with their images: {} ({equal} equal)",
        done.len()
    );
    for (claim, result) in done {
        if let Err(err) = result {
            eprintln!("warning: {}: {err}", claim.path.display());
        }
    }
}

/// Off the caller's thread, after `path` was read out: its hash is then
/// known when the page asks again.
pub(crate) fn compare_in_background(case: &Path, path: &Path) {
    let (case, path) = (case.to_owned(), key(path));
    let _ = std::thread::Builder::new()
        .name("ft-compare-read-out".into())
        .spawn(move || {
            let open: Vec<_> = open_claims(&case, false)
                .into_iter()
                .filter(|claim| key(&claim.path) == path)
                .collect();
            compare(&case, open, &mut |_, _| {});
        });
}

/// A job once it takes a while.
struct Progress<'a> {
    case: &'a Path,
    shown: std::time::Instant,
    job: Option<Option<String>>,
    total: usize,
}

impl<'a> Progress<'a> {
    fn new(case: &'a Path) -> Self {
        Self {
            case,
            shown: std::time::Instant::now(),
            job: None,
            total: 0,
        }
    }

    fn show(&mut self, done: usize, total: usize) {
        use crate::case_db;
        self.total = total;
        if self.shown.elapsed() < std::time::Duration::from_secs(2) {
            return;
        }
        self.shown = std::time::Instant::now();
        println!("comparing read-outs with their images: {done} of {total}");
        let job = self.job.get_or_insert_with(|| {
            let total = Some(total as u64);
            case_db::start_job(self.case, "compare-read-outs", self.case, total, "{}")
                .ok()
                .map(|job| job.job_id)
        });
        if let Some(job) = job {
            let _ = case_db::report_job_progress(self.case, job, Some(total as u64), done as u64);
        }
    }

    fn finish(self) {
        if let Some(Some(job)) = self.job {
            let done = "compare-read-outs completed";
            let _ = crate::case_db::complete_job(self.case, &job, self.total as u64, done);
        }
    }
}

/// What [`confirm`] did, by record id.
#[derive(Debug, Default)]
pub(crate) struct Confirmation {
    pub confirmed: Vec<String>,
    /// The file at the path was another's; it was set aside and the video
    /// read out of its own image.
    pub read_again: Vec<String>,
    pub left: Vec<(String, String)>,
}

/// On request: compares everything that is not confirmed, all of the case or
/// `ids`, and reads a video again whose file is another's.
pub(crate) fn confirm(
    case: &Path,
    ids: &[String],
    progress: &mut dyn FnMut(usize, usize),
) -> Result<Confirmation, String> {
    let open = |only: Option<&HashSet<String>>| -> Vec<Claim> {
        let lane = Lane::load(case);
        claims(case, &lane)
            .into_iter()
            .filter(|claim| {
                let stamp = crate::card_volume::image_stamp(&claim.image_at);
                state_of(claim, &lane, stamp.as_deref())
                    .is_some_and(|(state, _)| state.sha256().is_none())
                    && (ids.is_empty() || claim.ids.iter().any(|id| ids.contains(id)))
                    && only.is_none_or(|only| claim.ids.iter().any(|id| only.contains(id)))
            })
            .collect()
    };
    let mut done = Confirmation::default();
    let name = |claim: &Claim| {
        claim
            .ids
            .first()
            .cloned()
            .unwrap_or_else(|| claim.path.display().to_string())
    };
    let mut again = HashSet::new();
    let (missing, present): (Vec<_>, Vec<_>) = open(None)
        .into_iter()
        .partition(|claim| !claim.path.is_file());
    for claim in missing {
        match crate::lazy_extract::ensure_materialized(case, &claim.path) {
            Ok(true) => {
                again.insert(name(&claim));
            }
            Ok(false) => done.left.push((name(&claim), "꺼낸 파일이 없음".into())),
            Err(err) => done.left.push((name(&claim), err)),
        }
    }
    for (claim, result) in compare(case, present, progress) {
        let id = name(&claim);
        match result {
            Ok(EQUAL) => done.confirmed.push(id),
            Ok(DIFFERS) if matches!(claim.what, What::Live { .. }) => {
                match read_again(case, &claim) {
                    Ok(()) => {
                        again.insert(id);
                    }
                    Err(err) => done.left.push((id, err)),
                }
            }
            Ok(_) => {
                let lane = Lane::load(case);
                let stamp = crate::card_volume::image_stamp(&claim.image_at);
                let state = state_of(&claim, &lane, stamp.as_deref());
                let why = state.and_then(|(state, _)| state.why().map(str::to_owned));
                done.left.push((id, why.unwrap_or_default()));
            }
            Err(err) => done.left.push((id, err)),
        }
    }
    if !again.is_empty() {
        for (claim, result) in compare(case, open(Some(&again)), &mut |_, _| {}) {
            match result {
                Ok(EQUAL) => done.read_again.push(name(&claim)),
                Ok(other) => done.left.push((name(&claim), other.to_owned())),
                Err(err) => done.left.push((name(&claim), err)),
            }
        }
    }
    Ok(done)
}

/// An image that records wait for to be indexed again.
pub(crate) struct StaleImage {
    pub image: PathBuf,
    pub offset: u64,
    /// Listed by the built-in reader.
    pub native: bool,
    /// Deleted finds are among the records.
    pub finds: bool,
}

/// The one listed last comes last: the pages show the newest listing.
pub(crate) fn stale_images(case: &Path) -> Vec<StaleImage> {
    let lane = Lane::load(case);
    let mut images: Vec<StaleImage> = Vec::new();
    for claim in claims(case, &lane) {
        let image = claim.image_at.clone();
        if !crate::card_volume::image_stamp(&claim.image_at)
            .is_some_and(|stamp| claim.stale(&stamp) && !lane.inspected(&claim, &stamp))
        {
            continue;
        }
        let (native, finds) = (claim.native(), matches!(claim.what, What::Find { .. }));
        match images
            .iter_mut()
            .find(|known| known.image == image && known.offset == claim.offset)
        {
            Some(known) => {
                known.native |= native;
                known.finds |= finds;
            }
            None => images.push(StaleImage {
                image,
                offset: claim.offset,
                native,
                finds,
            }),
        }
    }
    let newest = lane.inspections.last();
    images.sort_by_key(|stale| {
        let last = newest.is_some_and(|seen| {
            seen.image == image_name(&stale.image.to_string_lossy()) && seen.offset == stale.offset
        });
        (last, stale.finds)
    });
    images
}

/// Sets the file aside and reads the video out of its image.
fn read_again(case: &Path, claim: &Claim) -> Result<(), String> {
    let path = &claim.path;
    let file = crate::audit::digest_file(path)?;
    let suffix = format!("__aside_{}", &file[..8]);
    let aside = crate::util::unique_available_path(
        &crate::cli::handlers::forensic::with_name_suffix(path, &suffix),
    );
    let moved = |from: &Path, to: &Path| {
        std::fs::rename(from, to).map_err(|err| format!("{}: {err}", from.display()))
    };
    moved(path, &aside)?;
    match crate::lazy_extract::ensure_materialized(case, path) {
        Ok(true) => {
            let event = serde_json::json!({
                "schema_version": 1, "event": "set-aside-read-out", "record_id": claim.ids.first(),
                "set_aside_unix": crate::util::now_unix()?, "from": crate::audit::path_string(path),
                "aside_path": crate::audit::path_string(&aside), "sha256": file,
                "reason": "not what the image holds for the record",
            });
            crate::tsk::append_tsk_audit(case, &event.to_string())
        }
        other => {
            moved(&aside, path)?;
            Err(other
                .err()
                .unwrap_or_else(|| "새 검사 목록에 없음 — 이미지를 다시 검사하십시오".into()))
        }
    }
}

#[cfg(test)]
#[path = "read_out_tests.rs"]
mod tests;
