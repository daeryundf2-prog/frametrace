//! Which volume of which card a listed file belongs to. One rule serves
//! record ids, extraction paths, camera pairs and recovered previews.
//!
//! A volume is its content: the digest of [`crate::volume_identity`], taken
//! when it is inspected. So it stays the same volume when its image is
//! moved, copied or read by another tool, and another card with the same
//! names, a later image of the same card, or one saved over the same path,
//! is not mistaken for it. Inspections of older versions carry no such
//! digest; those go by path, or by an identical listing when the image is
//! no longer at the path. A file is its volume and its inode, or its path
//! on the card when another reader names inodes differently.

use crate::scan::source_key;
use crate::volume_identity;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// One published filesystem inspection of the case, oldest first.
pub(crate) struct Inspection {
    pub image: String,
    pub offset: u64,
    /// The volume digest; `None` when it could not be read.
    pub key: Option<String>,
    /// [`image_stamp`] of the image when it was inspected.
    stamp: Option<String>,
    /// Made by a version that records the digest at all.
    keyed: bool,
    pub listing: Option<PathBuf>,
    /// The volume whose deleted entries have ids without a scope.
    unscoped: serde_json::Value,
}

pub(crate) fn history(case: &Path) -> Result<Vec<Inspection>, String> {
    let entries = match std::fs::read_dir(case.join("db/filesystem")) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        other => other.map_err(|e| e.to_string())?,
    };
    let mut paths = Vec::new();
    for entry in entries {
        let path = entry.map_err(|e| e.to_string())?.path();
        if path
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.starts_with("tsk-inspection-") && s.ends_with(".json"))
        {
            paths.push(path);
        }
    }
    paths.sort();
    let origin = scan_origin(case);
    // An unreadable old inspection proves nothing and stops nothing.
    Ok(paths
        .into_iter()
        .filter_map(|summary| {
            let text = crate::util::read_to_string(&summary).ok()?;
            let row: serde_json::Value = serde_json::from_str(&text).ok()?;
            let image = norm(Path::new(row["image_path"].as_str()?));
            let offset = row["partition_offset"].as_u64()?;
            let known = origin
                .as_ref()
                .filter(|o| o.image == image && o.offset == offset)
                .and_then(|o| o.key.clone());
            Some(Inspection {
                key: volume_identity::stored(row["volume_key"].as_str()).or(known),
                stamp: row["image_stamp"].as_str().map(str::to_owned),
                keyed: row.get("volume_key").is_some(),
                listing: crate::lazy_extract::inspection_entries(&summary, &row),
                unscoped: row["unscoped_ids"].clone(),
                image,
                offset,
            })
        })
        .collect())
}

struct Origin {
    image: String,
    offset: u64,
    key: Option<String>,
}

/// The first volume whose deleted videos were searched.
fn scan_origin(case: &Path) -> Option<Origin> {
    let bytes = std::fs::read(case.join("db/filesystem/recovery-origin.json")).ok()?;
    let row: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    Some(Origin {
        image: norm(Path::new(row[0].as_str()?)),
        offset: row[1].as_u64()?,
        key: volume_identity::stored(row[2].as_str()),
    })
}

fn norm(image: &Path) -> String {
    source_key(image)
}

/// What the reader said about each file. What this program concludes from
/// it (deleted, a video) may differ between versions.
fn listed_facts(listing: Option<&PathBuf>) -> Option<Vec<serde_json::Value>> {
    let text = crate::util::read_to_string(listing?).ok()?;
    let facts: Vec<_> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let row = serde_json::from_str::<serde_json::Value>(line).unwrap_or_default();
            if row["raw_line"].is_string() {
                serde_json::json!([
                    row["raw_line"],
                    row["size_bytes"],
                    row["byte_runs"],
                    row["modified"]
                ])
            } else {
                line.into()
            }
        })
        .collect();
    (!facts.is_empty()).then_some(facts)
}

pub(crate) struct CardVolume {
    pub offset: u64,
    /// Every path the volume was inspected at, the first one first.
    images: Vec<String>,
    keys: HashSet<String>,
    /// `None`: ids of deleted entries are `fls:<inode>`.
    pub scope: Option<String>,
    scopes: HashSet<String>,
    /// Ids an earlier deleted-video search gave entries of this volume.
    searched: HashMap<String, String>,
}

impl CardVolume {
    /// The volume at `offset` of an image as it is now.
    pub(crate) fn open(case: &Path, image: &Path, offset: u64) -> Result<Self, String> {
        Self::load(case, image, offset, present(case, image, offset).key)
    }

    /// The volume inspected at `image`; `key` when the caller knows it.
    pub(crate) fn load(
        case: &Path,
        image: &Path,
        offset: u64,
        key: Option<String>,
    ) -> Result<Self, String> {
        let image =
            norm(&crate::util::canonicalize_display(image).unwrap_or_else(|_| image.to_owned()));
        let history = history(case)?;
        let current = history.iter().rposition(|seen| {
            seen.image == image
                && seen.offset == offset
                && (key.is_none() || seen.key.is_none() || seen.key == key)
        });
        let key = key
            .or_else(|| history[current?].key.clone())
            .or_else(|| present(case, Path::new(&image), offset).key);
        let mut facts = HashMap::new();
        let mut same_listing = |a: usize, b: usize| {
            for i in [a, b] {
                facts
                    .entry(i)
                    .or_insert_with(|| listed_facts(history[i].listing.as_ref()));
            }
            facts[&a].is_some() && facts[&a] == facts[&b]
        };
        let mut member = vec![false; history.len()];
        for (i, seen) in history.iter().enumerate() {
            member[i] = seen.offset == offset
                && match (&seen.key, &key) {
                    (Some(a), Some(b)) => a == b,
                    _ => seen.image == image,
                };
        }
        if let Some(current) = current {
            member[current] = true;
        }
        // Follow the volume from each inspection to the ones it proves.
        let mut next: Vec<usize> = (0..member.len()).filter(|&i| member[i]).collect();
        while let Some(at) = next.pop() {
            for (i, seen) in history.iter().enumerate() {
                if member[i] || seen.offset != offset {
                    continue;
                }
                let known = &history[at];
                member[i] = match (&seen.key, &known.key) {
                    (Some(a), Some(b)) if a == b => true,
                    // Mounted for writing: that changes the superblock the
                    // digest of an unknown file system rests on.
                    (Some(a), Some(b)) => {
                        volume_identity::is_sampled(a)
                            && volume_identity::is_sampled(b)
                            && seen.image == known.image
                            && same_listing(i, at)
                    }
                    _ if seen.image == known.image => true,
                    _ => {
                        same_listing(i, at)
                            && [seen, known].iter().any(|side| {
                                side.key.is_none()
                                    && match Path::new(&side.image).try_exists() {
                                        Ok(false) => true,
                                        _ => {
                                            key.is_some()
                                                && crate::recovery_scan::image_key(
                                                    Path::new(&side.image),
                                                    offset,
                                                ) == key
                                        }
                                    }
                            })
                    }
                };
                if member[i] {
                    next.push(i);
                }
            }
        }
        let mut images: Vec<String> = Vec::new();
        let mut keys: HashSet<String> = key.iter().cloned().collect();
        for seen in history
            .iter()
            .zip(&member)
            .filter_map(|(seen, member)| member.then_some(seen))
        {
            if !images.contains(&seen.image) {
                images.push(seen.image.clone());
            }
            keys.extend(seen.key.clone());
        }
        if !images.contains(&image) {
            images.push(image);
        }
        // A path another volume was inspected at before names that one.
        let scopes: Vec<String> = images
            .iter()
            .map(|image| {
                let taken = history
                    .iter()
                    .position(|seen| seen.offset == offset && seen.image == *image)
                    .is_some_and(|first| !member[first]);
                scope_key(image, offset, key.as_deref().filter(|_| taken))
            })
            .collect();
        let mut volume = Self {
            offset,
            images,
            keys,
            scope: Some(scopes[0].clone()),
            scopes: scopes.into_iter().collect(),
            searched: HashMap::new(),
        };
        if volume.owns(&unscoped_owner(case, &history)) {
            volume.scope = None;
        }
        for (image, at, inode, id) in crate::recovery_scan::searched_ids(case) {
            if at == offset && volume.has_image(&image) {
                volume.searched.insert(inode, id);
            }
        }
        Ok(volume)
    }

    pub(crate) fn has_image(&self, image: &str) -> bool {
        self.images.contains(&norm(Path::new(image)))
    }

    /// Whether `owner` (an index row's `listed_source`) names this volume.
    pub(crate) fn owns(&self, owner: &serde_json::Value) -> bool {
        owner["partition_offset"] == self.offset
            && owner["image_path"]
                .as_str()
                .is_some_and(|image| self.holds(image, owner["volume_key"].as_str()))
    }

    /// Whether something read out of `image` came from this volume; `key` is
    /// the volume it was read from, when that was recorded.
    pub(crate) fn holds(&self, image: &str, key: Option<&str>) -> bool {
        match volume_identity::stored(key) {
            Some(key) if !self.keys.is_empty() => self.keys.contains(&key),
            _ => self.has_image(image),
        }
    }

    pub(crate) fn keys(&self) -> &HashSet<String> {
        &self.keys
    }

    pub(crate) fn images(&self) -> &[String] {
        &self.images
    }

    /// The newest listing, when it is this volume's. The path that was
    /// checked is returned: a concurrent inspection must not swap another
    /// card's files into a batch.
    pub(crate) fn newest_listing(&self, case: &Path) -> Result<PathBuf, String> {
        let newest = history(case)?.pop().and_then(|seen| {
            let owner = owner(&seen.image, seen.offset, seen.key.as_deref());
            Some((seen.listing?, owner))
        });
        let (path, owner) = newest.ok_or(
            "no filesystem inspection entries found; run inspect-image or inspect-e01 --filesystem first",
        )?;
        if self.owns(&owner) {
            return Ok(path);
        }
        Err(format!(
            "latest inspection is of another image or partition ({}, offset {}); inspect this one first",
            owner["image_path"].as_str().unwrap_or_default(),
            owner["partition_offset"]
        ))
    }

    pub(crate) fn record_id(&self, inode: &str) -> String {
        match (self.searched.get(inode), &self.scope) {
            (Some(id), _) => id.clone(),
            (None, None) => format!("fls:{inode}"),
            (None, Some(scope)) => format!("fls:{scope}:{inode}"),
        }
    }

    /// The inode a selector names. A bare inode or `fls:<inode>` means the
    /// image it is used with; a scoped id must belong to it.
    pub(crate) fn inode<'a>(&self, selector: &'a str) -> Result<&'a str, String> {
        let raw = selector.trim();
        let value = raw.strip_prefix("fls:").unwrap_or(raw);
        let inode = match value.split_once(':') {
            None => value,
            Some((inode, _)) if self.searched.get(inode).is_some_and(|id| id == raw) => inode,
            Some((scope, inode)) if raw.starts_with("fls:") && self.scopes.contains(scope) => inode,
            Some(_) => {
                return Err(format!(
                    "selector {selector} does not match the image and partition"
                ));
            }
        };
        if inode.is_empty() || inode.contains(':') {
            return Err(format!("invalid inode selector: {selector}"));
        }
        Ok(inode)
    }
}

pub(crate) fn owner(image: &str, offset: u64, key: Option<&str>) -> serde_json::Value {
    serde_json::json!({"image_path": image, "partition_offset": offset, "volume_key": key})
}

fn scope_key(image: &str, offset: u64, key: Option<&str>) -> String {
    let name = match key {
        None => serde_json::json!([image, offset]),
        Some(key) => serde_json::json!([image, offset, key]),
    };
    crate::sha256::digest_bytes(name.to_string().as_bytes())
}

/// Changes when the image file is replaced or written to; no proof of what
/// it holds. `None` for a device.
pub(crate) fn image_stamp(image: &Path) -> Option<String> {
    let meta = image.metadata().ok().filter(|meta| meta.is_file())?;
    let modified = crate::audit::modified_nanos(&meta)?;
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::MetadataExt;
        format!("{}:{}.{}", meta.ino(), meta.ctime(), meta.ctime_nsec())
    };
    #[cfg(not(unix))]
    let file = format!("{:?}", meta.created().ok()?);
    Some(format!("{}:{modified}:{file}", meta.len()))
}

/// The volume at `offset` of the image as it is now.
#[derive(Clone)]
pub(crate) struct Present {
    pub key: Option<String>,
    pub stamp: Option<String>,
}

/// Reads the volume only when the image file is not the one inspected.
pub(crate) fn present(case: &Path, image: &Path, offset: u64) -> Present {
    let stamp = image_stamp(image);
    let path = norm(&crate::util::canonicalize_display(image).unwrap_or_else(|_| image.to_owned()));
    let history = history(case).unwrap_or_default();
    let inspected = history
        .iter()
        .rev()
        .filter(|seen| seen.image == path && seen.offset == offset)
        .filter(|seen| stamp.is_some() && seen.stamp == stamp)
        .find_map(|seen| seen.key.clone());
    let read = || {
        let key = crate::recovery_scan::image_key(image, offset)?;
        Some(tell_apart(case, image, offset, key, &history))
    };
    Present {
        key: inspected.or_else(read),
        stamp,
    }
}

/// The digest samples the recordings, so two images can differ in a place it
/// did not read. What was already read out of a volume of this digest is
/// compared in full: an image that gives other bytes there is another
/// volume, `<digest>+<n>`.
fn tell_apart(
    case: &Path,
    image: &Path,
    offset: u64,
    digest: String,
    history: &[Inspection],
) -> String {
    let mut known: Vec<&str> = Vec::new();
    for seen in history.iter().filter(|seen| seen.offset == offset) {
        if let Some(key) = seen.key.as_deref()
            && key.split('+').next() == Some(&digest)
            && !known.contains(&key)
        {
            known.push(key);
        }
    }
    if known.is_empty() {
        return digest;
    }
    let lane = crate::audit::read_lane_rows(&case.join("evidence/logs/tsk-audit.jsonl"))
        .map(|lane| lane.usable_values())
        .unwrap_or_default();
    let mut untested = None;
    for &key in &known {
        // Read-outs of one place (a second copy) are compared once.
        let read: HashMap<String, &serde_json::Value> = lane
            .iter()
            .filter(|row| row["volume_key"] == key && row["partition_offset"] == offset)
            .filter(|row| row["sha256"].is_string())
            .map(|row| {
                let place = [
                    &row["event"],
                    &row["inode"],
                    &row["id"],
                    &row["command_args"],
                ];
                (serde_json::json!(place).to_string(), row)
            })
            .collect();
        let mut same = 0;
        let differs = read.values().any(|row| {
            match crate::tsk::recorded_digest(image, row) {
                Ok(now) if row["sha256"] == now => same += 1,
                Ok(_) => return true,
                Err(_) => {}
            }
            false
        });
        match (differs, same) {
            (true, _) => {}
            (false, 0) => untested = untested.or(Some(key)),
            (false, _) => return key.to_owned(),
        }
    }
    untested.map_or_else(|| format!("{digest}+{}", known.len() + 1), str::to_owned)
}

/// Refuses to read for a listing or search of another volume than the image
/// holds now: another card's image was saved over it.
pub(crate) fn require_same(
    image: &Path,
    listed: Option<&str>,
    present: &Present,
) -> Result<(), String> {
    match (volume_identity::stored(listed), &present.key) {
        (Some(listed), Some(now)) if listed != *now => Err(format!(
            "{}: the image at this path is no longer the one that was inspected; inspect it again",
            image.display()
        )),
        _ => Ok(()),
    }
}

/// `volume_key`, `image_stamp` and `unscoped_ids` of a new inspection
/// summary. The owner of the ids without a scope is settled once and then
/// copied on, so it cannot change while marks point at them.
pub(crate) fn summary_fields(
    case: &Path,
    image: &Path,
    offset: u64,
) -> Result<serde_json::Value, String> {
    let Present { key, stamp } = present(case, image, offset);
    let mut unscoped = unscoped_owner(case, &history(case)?);
    if unscoped.is_null() {
        unscoped = owner(&norm(image), offset, key.as_deref());
    }
    Ok(serde_json::json!({"volume_key": key, "image_stamp": stamp, "unscoped_ids": unscoped}))
}

/// The volume whose deleted entries are `fls:<inode>`. In a case of an
/// older version every volume's were while it was shown: they stay with the
/// one searched first, which kept them, else with the one shown last.
fn unscoped_owner(case: &Path, history: &[Inspection]) -> serde_json::Value {
    if let Some(settled) = history.iter().find(|seen| seen.unscoped.is_object()) {
        return settled.unscoped.clone();
    }
    let old = || history.iter().filter(|seen| !seen.keyed);
    let of = |seen: &Inspection| owner(&seen.image, seen.offset, seen.key.as_deref());
    let scoped_before = crate::scan::index_values(case)
        .is_ok_and(|(rows, _)| rows.iter().any(|row| row.get("listed_source").is_some()));
    if scoped_before {
        return old().next().map(of).unwrap_or_default();
    }
    scan_origin(case)
        .map(|o| owner(&o.image, o.offset, o.key.as_deref()))
        .or_else(|| old().next_back().map(of))
        .unwrap_or_default()
}

#[cfg(test)]
#[path = "card_volume_tests.rs"]
mod tests;
