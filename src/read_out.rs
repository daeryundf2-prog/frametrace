//! Whether the file at an image video's path was read out of that video's
//! own image.
//!
//! An index row of a video that lives in an image names a path; anything can
//! lie there, also what an earlier build read out of another image of the
//! card. Hash, length, codec, pictures and checks of the file belong to the
//! row only when its read-out record names the row's volume and file, and
//! the image, when it is at hand, holds the same bytes. Every reader that
//! would join the two by path asks here.

use crate::card_volume::Identified;
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ReadOut {
    /// SHA-256 of the row's own bytes.
    Confirmed(String),
    /// Why the file, or its record, is not shown to be the row's.
    Unconfirmed(String),
}

impl ReadOut {
    pub(crate) fn sha256(&self) -> Option<&str> {
        match self {
            Self::Confirmed(sha256) => Some(sha256),
            Self::Unconfirmed(_) => None,
        }
    }
}

/// `hash_status` of such a row on the pages.
const UNCONFIRMED: &str = "unconfirmed";

/// The videos of images whose file was read out, by index id and by path. A
/// row without an answer lives in no image or was not read out yet.
#[derive(Default)]
pub(crate) struct ReadOuts {
    by_id: HashMap<String, ReadOut>,
    ids: HashMap<String, String>,
    images: Vec<String>,
}

impl ReadOuts {
    pub(crate) fn of(&self, id: &str) -> Option<&ReadOut> {
        self.by_id.get(id)
    }

    pub(crate) fn at(&self, path: &Path) -> Option<&ReadOut> {
        self.of(self.ids.get(&key(path))?)
    }

    pub(crate) fn unconfirmed(&self, id: &str) -> bool {
        matches!(self.of(id), Some(ReadOut::Unconfirmed(_)))
    }

    /// The index as the pages show it: rows with the hash of their own file,
    /// or without any fact taken from a file that is not shown to be theirs,
    /// and `read_outs`, which says which.
    pub(crate) fn annotate(&self, index: &mut serde_json::Value) {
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
                Some(ReadOut::Unconfirmed(_)) => {
                    for fact in FACTS {
                        row[fact] = serde_json::Value::Null;
                    }
                    row["hash_status"] = UNCONFIRMED.into();
                }
                None => {}
            }
        }
        index["read_outs"] = self.to_json();
    }

    /// `{id: {"sha256": …} | {"unconfirmed": <why>}}` for the pages.
    pub(crate) fn to_json(&self) -> serde_json::Value {
        self.by_id
            .iter()
            .map(|(id, state)| {
                let state = match state {
                    ReadOut::Confirmed(sha256) => serde_json::json!({ "sha256": sha256 }),
                    ReadOut::Unconfirmed(why) => serde_json::json!({ "unconfirmed": why }),
                };
                (id.clone(), state)
            })
            .collect::<serde_json::Map<_, _>>()
            .into()
    }

    /// The hash of an index row, given the one the row itself has.
    pub(crate) fn hash_of(&self, id: &str, own: Option<String>) -> Option<String> {
        match self.of(id) {
            Some(state) => state.sha256().map(str::to_owned),
            None => own,
        }
    }

    /// Of a case or a package. Read again only when the index, the audit
    /// lane or an image file has changed.
    pub(crate) fn load(root: &Path) -> Arc<Self> {
        type Known = HashMap<std::path::PathBuf, (String, Arc<ReadOuts>)>;
        static KNOWN: LazyLock<Mutex<Known>> = LazyLock::new(Default::default);
        let known = || KNOWN.lock().unwrap_or_else(|e| e.into_inner());
        let state_of = |images: &[String]| {
            let file = |rel: &str| crate::media_receipt::stamp(&root.join(rel));
            let images: Vec<_> = images
                .iter()
                .map(|image| crate::card_volume::image_stamp(Path::new(image)))
                .collect();
            format!(
                "{:?}{:?}{images:?}",
                file("db/videos.jsonl"),
                file("evidence/logs/tsk-audit.jsonl")
            )
        };
        let before = known().get(root).cloned();
        if let Some((state, read)) = before
            && state == state_of(&read.images)
        {
            return read;
        }
        let read = Arc::new(Self::read(root));
        let state = state_of(&read.images);
        known().insert(root.to_owned(), (state, read.clone()));
        read
    }

    fn read(root: &Path) -> Self {
        let mut out = Self::default();
        let Ok((rows, _)) = crate::scan::index_values(root) else {
            return out;
        };
        let rows: Vec<_> = rows
            .iter()
            .filter(|row| row["listed_source"].is_object())
            .collect();
        if rows.is_empty() {
            return out;
        }
        let records: HashMap<String, serde_json::Value> =
            crate::cli::handlers::forensic::inode_output_records(root)
                .into_iter()
                .map(|record| (key(&record.output_path), record.audit))
                .collect();
        let identified = Identified::load(root);
        for row in rows {
            let (Some(id), Some(path)) = (row["id"].as_str(), crate::model::record_os_path(row))
            else {
                continue;
            };
            let owner = &row["listed_source"];
            if let Some(image) = owner["image_path"].as_str()
                && !out.images.iter().any(|known| known == image)
            {
                out.images.push(image.to_owned());
            }
            let place = key(&path);
            let state = match records.get(&place) {
                Some(record) => match belongs(root, owner, record, &identified) {
                    Ok(sha256) if row["sha256"].as_str().is_none_or(|own| own == sha256) => {
                        ReadOut::Confirmed(sha256)
                    }
                    Ok(_) => ReadOut::Unconfirmed("이미지에서 꺼낸 뒤 파일이 바뀜".into()),
                    Err(why) => ReadOut::Unconfirmed(why),
                },
                None if path.is_file() || row["sha256"].is_string() => {
                    ReadOut::Unconfirmed("이미지에서 꺼낸 기록이 없음".into())
                }
                None => continue,
            };
            out.ids.insert(place, id.to_owned());
            out.by_id.insert(id.to_owned(), state);
        }
        out
    }
}

fn key(path: &Path) -> String {
    crate::lazy_extract::path_key(&crate::util::strip_windows_extended_prefix(path))
}

/// The hash of a read-out when it is of the listed file.
fn belongs(
    root: &Path,
    owner: &serde_json::Value,
    record: &serde_json::Value,
    identified: &Identified,
) -> Result<String, String> {
    let volume =
        |row: &serde_json::Value| crate::volume_identity::stored(row["volume_key"].as_str());
    let (Some(volume), Some(read)) = (volume(owner), volume(record)) else {
        return Err("이전 판의 기록이라 어느 카드에서 꺼냈는지 확인할 수 없음".into());
    };
    let same_file = record["inode"] == owner["inode"]
        || record["original_path"].is_string() && record["original_path"] == owner["card_path"];
    if volume != read || record["partition_offset"] != owner["partition_offset"] || !same_file {
        return Err(format!(
            "이 자리의 파일은 다른 이미지에서 꺼낸 것({})",
            record["image_path"].as_str().unwrap_or("-")
        ));
    }
    let sha256 = record["sha256"].as_str().ok_or("꺼낸 기록에 해시가 없음")?;
    let (Some(image), Some(offset)) = (
        owner["image_path"].as_str().map(Path::new),
        owner["partition_offset"].as_u64(),
    ) else {
        return Err("색인에 이미지 경로가 없음".into());
    };
    // Detached: the record is what there is.
    let Some(now) = crate::card_volume::image_stamp(image) else {
        return Ok(sha256.to_owned());
    };
    let then = record["image_stamp"].as_str();
    let verified = |stamp| identified.verified(offset, &volume, stamp);
    if then == Some(&now)
        || verified(then) && verified(Some(&now))
        || identified.compared(offset, &volume, &now, sha256)
    {
        return Ok(sha256.to_owned());
    }
    // Another card's image was saved over it: detached as well.
    if crate::card_volume::settled(root, image, offset).is_some_and(|key| key != volume) {
        return Ok(sha256.to_owned());
    }
    match crate::tsk::recorded_digest(image, record) {
        Ok(digest) if digest == sha256 => Ok(digest),
        Ok(_) => Err(format!(
            "꺼낸 파일이 이미지({})의 내용과 다름",
            image.display()
        )),
        Err(err) => Err(format!("이미지와 비교하지 못함: {err}")),
    }
}
