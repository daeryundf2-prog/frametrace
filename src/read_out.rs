//! Whether the file at an image video's path was read out of that video's
//! own image.
//!
//! An index row of a video that lives in an image names a path; anything can
//! lie there, also what an earlier build read out of another image of the
//! card. Hash, length, codec, pictures and checks of the file belong to the
//! row only when its read-out record names the row's volume and file, and
//! the image, when it is at hand, holds the same bytes. Every reader that
//! would join the two by path asks here.
//!
//! A record of an older version does not name the volume. Such a file is
//! shown and played as before; only its hash and what a report says of it
//! wait until [`confirm`] has compared it with the image.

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
    /// Why the file is known not to be the row's.
    Foreign(String),
}

impl ReadOut {
    pub(crate) fn sha256(&self) -> Option<&str> {
        match self {
            Self::Confirmed(sha256) => Some(sha256),
            Self::Unconfirmed(_) | Self::Foreign(_) => None,
        }
    }

    fn why(&self) -> Option<&str> {
        match self {
            Self::Confirmed(_) => None,
            Self::Unconfirmed(why) | Self::Foreign(why) => Some(why),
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

    #[cfg(test)]
    pub(crate) fn sha256(&self, id: &str) -> Option<&str> {
        self.of(id)?.sha256()
    }

    /// Whether what was made of the file at the row's path is another's.
    pub(crate) fn foreign(&self, id: &str) -> bool {
        matches!(self.of(id), Some(ReadOut::Foreign(_)))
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

    /// `{id: {"sha256": …} | {"unconfirmed": <why>, "foreign": …}}` for the
    /// pages.
    pub(crate) fn to_json(&self) -> serde_json::Value {
        self.by_id
            .iter()
            .map(|(id, state)| {
                let state = match state {
                    ReadOut::Confirmed(sha256) => serde_json::json!({ "sha256": sha256 }),
                    ReadOut::Unconfirmed(why) => serde_json::json!({ "unconfirmed": why }),
                    ReadOut::Foreign(why) => {
                        serde_json::json!({ "unconfirmed": why, "foreign": true })
                    }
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
                .map(|image| crate::card_volume::known_image_stamp(Path::new(image)))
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
                    Err(state) => state,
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
) -> Result<String, ReadOut> {
    let unconfirmed = |why: &str| ReadOut::Unconfirmed(why.to_owned());
    let volume =
        |row: &serde_json::Value| crate::volume_identity::stored(row["volume_key"].as_str());
    let Some(read) = volume(record) else {
        return Err(unconfirmed(
            "이전 판의 기록이라 어느 카드에서 꺼냈는지 적혀 있지 않음",
        ));
    };
    let same_volume = match volume(owner) {
        Some(volume) => volume == read,
        // The row of an older version names its image only.
        None => match (record["image_path"].as_str(), owner["image_path"].as_str()) {
            (Some(a), Some(b)) => {
                crate::scan::source_key(Path::new(a)) == crate::scan::source_key(Path::new(b))
            }
            _ => false,
        },
    };
    let same_file = record["inode"] == owner["inode"]
        || record["original_path"].is_string() && record["original_path"] == owner["card_path"];
    if !same_volume || record["partition_offset"] != owner["partition_offset"] || !same_file {
        return Err(ReadOut::Foreign(format!(
            "이 자리의 파일은 다른 이미지에서 꺼낸 것({})",
            record["image_path"].as_str().unwrap_or("-")
        )));
    }
    let volume = read;
    let sha256 = record["sha256"]
        .as_str()
        .ok_or_else(|| unconfirmed("꺼낸 기록에 해시가 없음"))?;
    let (Some(image), Some(offset)) = (
        owner["image_path"].as_str().map(Path::new),
        owner["partition_offset"].as_u64(),
    ) else {
        return Err(unconfirmed("색인에 이미지 경로가 없음"));
    };
    // Detached: the record is what there is.
    let Some(now) = crate::card_volume::known_image_stamp(image) else {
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
        Ok(_) => Err(ReadOut::Foreign(format!(
            "꺼낸 파일이 이미지({})의 내용과 다름",
            image.display()
        ))),
        Err(err) => Err(unconfirmed(&format!("이미지와 비교하지 못함: {err}"))),
    }
}

/// Audit event of a file that was found to hold what the image holds: the
/// read-out record its extraction would write today.
pub(crate) const CONFIRM_EVENT: &str = "confirm-read-out";

/// A file at `path` equal to what `image` (`present`) holds for `inode`.
/// `record` is what is known about its extraction.
pub(crate) fn log_confirmed(
    case: &Path,
    record: Option<&serde_json::Value>,
    owner: &serde_json::Value,
    present: &crate::card_volume::Present,
    path: &Path,
    sha256: &str,
) -> Result<(), String> {
    let mut event = record
        .cloned()
        .unwrap_or_else(|| serde_json::json!({"inode": owner["inode"], "skip_sparse_holes": true}));
    for field in [
        "previous_entry_sha256",
        "entry_sha256",
        "entry_hmac_sha256",
        "entry_hmac_key_id",
    ] {
        event.as_object_mut().expect("an object").remove(field);
    }
    let size = std::fs::metadata(path).map_err(|err| format!("{}: {err}", path.display()))?;
    event["schema_version"] = 1.into();
    event["event"] = CONFIRM_EVENT.into();
    event["confirmed_unix"] = crate::util::now_unix()?.into();
    event["image_path"] = owner["image_path"].clone();
    event["partition_offset"] = owner["partition_offset"].clone();
    if owner["card_path"].is_string() {
        event["original_path"] = owner["card_path"].clone();
    }
    event["output_path"] = crate::audit::path_string(
        &crate::util::canonicalize_display(path).unwrap_or_else(|_| path.to_owned()),
    )
    .into();
    event["size_bytes"] = size.len().into();
    event["sha256"] = sha256.into();
    event["volume_key"] = present.key.clone().into();
    event["image_stamp"] = present.stamp.clone().into();
    crate::tsk::append_tsk_audit(case, &event.to_string())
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

/// Compares the files that are not confirmed with their images: all of the
/// case, or those of `ids`.
pub(crate) fn confirm(
    case: &Path,
    ids: &[String],
    progress: &mut dyn FnMut(usize, usize),
) -> Result<Confirmation, String> {
    let read_outs = ReadOuts::load(case);
    let (rows, _) = crate::scan::index_values(case)?;
    let open: Vec<_> = rows
        .iter()
        .filter_map(|row| {
            let id = row["id"].as_str()?;
            read_outs.of(id)?.why()?;
            (ids.is_empty() || ids.iter().any(|wanted| wanted == id)).then_some((id, row))
        })
        .collect();
    let records: HashMap<String, serde_json::Value> =
        crate::cli::handlers::forensic::inode_output_records(case)
            .into_iter()
            .map(|record| (key(&record.output_path), record.audit))
            .collect();
    let mut images: HashMap<(String, u64), Image> = HashMap::new();
    let mut done = Confirmation::default();
    for (at, (id, row)) in open.iter().enumerate() {
        progress(at, open.len());
        let id = (*id).to_owned();
        match confirm_one(case, row, &records, &mut images) {
            Ok(false) => done.confirmed.push(id),
            Ok(true) => done.read_again.push(id),
            Err(why) => done.left.push((id, why)),
        }
    }
    progress(open.len(), open.len());
    Ok(done)
}

struct Image {
    context: crate::tsk::RecoverContext,
    present: crate::card_volume::Present,
}

/// `Ok(true)` when the video had to be read again.
fn confirm_one(
    case: &Path,
    row: &serde_json::Value,
    records: &HashMap<String, serde_json::Value>,
    images: &mut HashMap<(String, u64), Image>,
) -> Result<bool, String> {
    let owner = &row["listed_source"];
    let path = crate::model::record_os_path(row).ok_or("색인에 파일 경로가 없음")?;
    let (Some(image), Some(offset), Some(inode)) = (
        owner["image_path"].as_str(),
        owner["partition_offset"].as_u64(),
        owner["inode"].as_str(),
    ) else {
        return Err("색인에 이미지 경로가 없음".into());
    };
    if !Path::new(image).is_file() {
        return Err(format!("이미지가 제자리에 없음({image})"));
    }
    let place = (image.to_owned(), offset);
    if !images.contains_key(&place) {
        let context = crate::tsk::RecoverContext::new(Path::new(image), "icat")?;
        let present = context.present(case, offset);
        images.insert(place.clone(), Image { context, present });
    }
    let Image { context, present } = &images[&place];
    crate::card_volume::require_same(Path::new(image), owner["volume_key"].as_str(), present)
        .map_err(|_| format!("이미지({image})가 검사한 뒤 바뀜 — 이미지를 다시 검사하십시오"))?;
    if !path.is_file() {
        return match crate::lazy_extract::ensure_materialized(case, &path)? {
            true => Ok(true),
            false => Err("꺼낸 파일이 없고 새 검사 목록에도 없음".into()),
        };
    }
    let file = crate::media_receipt::review_digest(&path)?;
    let record = records.get(&key(&path)).filter(|record| {
        record["partition_offset"] == offset
            && (record["inode"] == inode
                || record["original_path"].is_string()
                    && record["original_path"] == owner["card_path"])
    });
    let held = record
        .ok_or_else(String::new)
        .and_then(|record| crate::tsk::recorded_digest(Path::new(image), record))
        .or_else(|_| {
            let options = crate::tsk::TskRecoverOptions {
                partition_offset: offset,
                inode: inode.to_owned(),
                output_path: None,
                recover_deleted: false,
                include_slack: false,
                skip_sparse_holes: true,
                icat_bin: "icat".to_owned(),
                timeout_secs: None,
                extract: true,
            };
            context.digest(case, &options)
        })
        .map_err(|err| format!("이미지와 비교하지 못함: {err}"))?;
    if held == file {
        log_confirmed(case, record, owner, present, &path, &file)?;
        return Ok(false);
    }
    // Only an image that was inspected with its digest is known to be the
    // row's: else the file could be right and the image another card's.
    if owner["volume_key"].is_null() {
        return Err(format!(
            "꺼낸 파일이 이미지({image})의 내용과 다름 — 이미지를 다시 검사한 뒤 확인하십시오"
        ));
    }
    let aside =
        crate::util::unique_available_path(&crate::cli::handlers::forensic::with_name_suffix(
            &path,
            &format!("__aside_{}", &file[..8]),
        ));
    let moved = |from: &Path, to: &Path| {
        std::fs::rename(from, to).map_err(|err| format!("{}: {err}", from.display()))
    };
    moved(&path, &aside)?;
    match crate::lazy_extract::ensure_materialized(case, &path) {
        Ok(true) => {
            let event = serde_json::json!({
                "schema_version": 1, "event": "set-aside-read-out", "record_id": row["id"],
                "set_aside_unix": crate::util::now_unix()?, "from": crate::audit::path_string(&path),
                "aside_path": crate::audit::path_string(&aside), "sha256": file,
                "reason": "not what the image holds for the record",
            });
            crate::tsk::append_tsk_audit(case, &event.to_string())?;
            Ok(true)
        }
        other => {
            moved(&aside, &path)?;
            Err(other
                .err()
                .unwrap_or_else(|| "새 검사 목록에 없음 — 이미지를 다시 검사하십시오".into()))
        }
    }
}
