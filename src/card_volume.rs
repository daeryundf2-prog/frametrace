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
    pub stamp: Option<String>,
    /// Made by a version that records the digest at all.
    keyed: bool,
    inspected_unix: Option<u64>,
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
                inspected_unix: row["inspected_unix"].as_u64(),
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
    /// Its inspections, by their place in the history of the case.
    members: HashSet<usize>,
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
            .or_else(|| settled(case, Path::new(&image), offset));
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
                                                && settled(case, Path::new(&side.image), offset)
                                                    == key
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
            members: (0..member.len()).filter(|&i| member[i]).collect(),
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

/// Changes when the image file is replaced or written to. `None` for a
/// device and for a file that is not there.
///
/// A copy brings the modification time along and leaves the creation time of
/// the file it overwrites: only the time of change tells. FAT and exFAT have
/// none, nor do some network drives. The volumes in the image are then read,
/// as for their digest.
pub(crate) fn image_stamp(image: &Path) -> Option<String> {
    // One request asks many times.
    stamp_read_within(image, std::time::Duration::from_secs(2))
}

/// [`image_stamp`] to show what is recorded: an image that was read once is
/// not read again while the system reports the same file. Whatever reads
/// from the image asks [`image_stamp`].
pub(crate) fn known_image_stamp(image: &Path) -> Option<String> {
    stamp_read_within(image, std::time::Duration::MAX)
}

/// [`image_stamp`] read this moment, and whether the system would show every
/// change of the file by it. Where it would not, the stamp rests on the parts
/// of the image that were read.
pub(crate) fn image_stamp_now(image: &Path) -> Option<(String, bool)> {
    let (_, strong) = file_stamp(image)?;
    Some((stamp_read_within(image, std::time::Duration::ZERO)?, strong))
}

/// Whether the image is not the file an index of a version without stamps
/// was made from, as far as its times tell.
pub(crate) fn changed_since_old_inspection(case: &Path, image: &Path, offset: u64) -> bool {
    let path = norm(image);
    let inspected = history(case)
        .unwrap_or_default()
        .into_iter()
        .rev()
        .find(|seen| seen.stamp.is_none() && seen.image == path && seen.offset == offset)
        .and_then(|seen| seen.inspected_unix);
    let changed = crate::tsk::image_segments(image)
        .iter()
        .map(|path| crate::serve::file_identity(&std::fs::File::open(path).ok()?)?.changed_unix())
        .collect::<Option<Vec<_>>>()
        .and_then(|times| times.into_iter().max());
    inspected
        .zip(changed)
        .is_none_or(|(inspected, changed)| changed >= inspected)
}

/// What the system says of a file, for all segments of an E01 set, and
/// whether every change would show in it. `None` when it is not there.
pub(crate) fn file_stamp(path: &Path) -> Option<(String, bool)> {
    if !path.is_file() {
        return None;
    }
    let one = |path: &Path| {
        let identity = crate::serve::file_identity(&std::fs::File::open(path).ok()?)?;
        #[cfg(test)]
        let identity = tests::as_seen_by_the_system(identity);
        Some((identity.stamp(), identity.shows_every_change()))
    };
    let segments = crate::tsk::image_segments(path);
    if segments.len() < 2 {
        return one(path);
    }
    let stamps: Vec<_> = segments
        .iter()
        .map(|path| one(path))
        .collect::<Option<_>>()?;
    let strong = stamps.iter().all(|(_, strong)| *strong);
    let all: Vec<_> = stamps.into_iter().map(|(stamp, _)| stamp).collect();
    let digest = crate::sha256::digest_bytes(all.join("|").as_bytes());
    Some((format!("{}*{}", all.len(), &digest[..32]), strong))
}

fn stamp_read_within(image: &Path, age: std::time::Duration) -> Option<String> {
    use std::sync::{LazyLock, Mutex};
    use std::time::Instant;
    type Read = HashMap<PathBuf, (Instant, String, String)>;
    static READ: LazyLock<Mutex<Read>> = LazyLock::new(Default::default);
    let (stamp, strong) = file_stamp(image)?;
    if strong {
        return Some(stamp);
    }
    let read = || READ.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, seen, known)) = read().get(image)
        && at.elapsed() < age
        && *seen == stamp
    {
        return Some(known.clone());
    }
    let known = format!("{stamp}:{}", volume_identity::content(image));
    read().insert(image.to_owned(), (Instant::now(), stamp, known.clone()));
    Some(known)
}

/// The volume at `offset` of the image as it is now.
#[derive(Clone)]
pub(crate) struct Present {
    pub key: Option<String>,
    pub stamp: Option<String>,
}

/// What the audit lane says about image files whose volume was determined:
/// one [`IDENTIFY_EVENT`] each time another file is read.
struct Identified {
    lane: Option<std::sync::Arc<crate::audit::LaneRows>>,
}

pub(crate) const IDENTIFY_EVENT: &str = "identify-image-volume";
/// Nothing of this digest was known before.
const FIRST: &str = "first";
/// All footage equals an image of the volume that was `first` or `same`.
const SAME: &str = "same";
/// The file last read at this path, which was the volume, got another time:
/// there is nothing to compare it with, so nothing was.
const TOUCHED: &str = "touched";
/// Taken for the volume without comparing all footage.
const NOT_COMPARED: &str = "not-compared";

impl Identified {
    fn load(case: &Path) -> Self {
        let lane = crate::audit::read_lane_rows_cached(&case.join("evidence/logs/tsk-audit.jsonl"));
        Self {
            lane: lane
                .inspect_err(|err| eprintln!("warning: evidence/logs/tsk-audit.jsonl: {err}"))
                .ok(),
        }
    }

    fn rows(&self) -> impl DoubleEndedIterator<Item = &serde_json::Value> {
        self.lane
            .iter()
            .flat_map(|lane| lane.usable())
            .map(|row| &row.value)
    }

    fn events(&self, offset: u64) -> impl DoubleEndedIterator<Item = &serde_json::Value> {
        self.rows()
            .filter(move |row| row["event"] == IDENTIFY_EVENT && row["partition_offset"] == offset)
    }

    fn of(&self, offset: u64, stamp: Option<&str>) -> Option<&serde_json::Value> {
        let stamp = stamp?;
        self.events(offset)
            .rev()
            .find(|row| row["image_stamp"] == stamp)
    }

    /// Whether the image file with this stamp holds all footage of `key`.
    fn verified(&self, offset: u64, key: &str, stamp: Option<&str>) -> bool {
        self.of(offset, stamp).is_some_and(|row| {
            row["volume_key"] == key && (row["result"] == FIRST || row["result"] == SAME)
        })
    }
}

/// `image` as inspections name it.
fn spelled(image: &Path) -> String {
    norm(&crate::util::canonicalize_display(image).unwrap_or_else(|_| image.to_owned()))
}

/// The volume this image file was determined to hold.
fn determined(
    history: &[Inspection],
    identified: &Identified,
    path: &str,
    offset: u64,
    stamp: Option<&str>,
) -> Option<String> {
    let logged = || {
        Some(
            identified.of(offset, stamp)?["volume_key"]
                .as_str()?
                .to_owned(),
        )
    };
    history
        .iter()
        .rev()
        .filter(|seen| seen.image == path && seen.offset == offset)
        .filter(|seen| stamp.is_some() && seen.stamp.as_deref() == stamp)
        .find_map(|seen| seen.key.clone())
        .or_else(logged)
}

/// The volume at `offset` without comparing images: `None` when that would
/// be needed to say.
pub(crate) fn settled(case: &Path, image: &Path, offset: u64) -> Option<String> {
    let history = history(case).unwrap_or_default();
    let identified = Identified::load(case);
    let stamp = image_stamp(image);
    let path = spelled(image);
    determined(&history, &identified, &path, offset, stamp.as_deref()).or_else(|| {
        let digest = crate::recovery_scan::image_key(image, offset)?;
        known_keys(&history, &identified, offset, &digest)
            .is_empty()
            .then_some(digest)
    })
}

/// Reads the volume only when the image file is not one read before, or not
/// one whose footage could be compared then and can be now.
pub(crate) fn present(case: &Path, image: &Path, offset: u64) -> Present {
    identify(case, image, offset, true, false)
}

/// `older`: look at images of older versions as well. The first image of a
/// digest is logged when it is `inspected`; else what is read out of it
/// says as much.
fn identify(case: &Path, image: &Path, offset: u64, older: bool, inspected: bool) -> Present {
    let stamp = image_stamp(image);
    let history = history(case).unwrap_or_default();
    let identified = Identified::load(case);
    let path = spelled(image);
    let determined = determined(&history, &identified, &path, offset, stamp.as_deref());
    if let Some(key) = &determined
        && (identified.verified(offset, key, stamp.as_deref())
            || !at_hand(&history, &identified, offset, key, &path)
                .iter()
                .any(|other| other.verified))
    {
        return Present {
            key: determined,
            stamp,
        };
    }
    let Some(digest) = crate::recovery_scan::image_key(image, offset) else {
        return Present { key: None, stamp };
    };
    // Images an older version inspected have a name of their own first.
    let mut identified = identified;
    if older {
        let mut seen = HashSet::from([path.as_str()]);
        for old in history.iter().filter(|old| old.key.is_none()) {
            let image = Path::new(&old.image);
            let known = |stamp: String| identified.of(offset, Some(&stamp)).is_some();
            if old.offset == offset
                && seen.insert(&old.image)
                && image_stamp(image).is_some_and(|stamp| !known(stamp))
                && crate::recovery_scan::image_key(image, offset).as_ref() == Some(&digest)
            {
                identify(case, image, offset, false, true);
            }
        }
        identified = Identified::load(case);
    }
    let known = known_keys(&history, &identified, offset, &digest);
    let of_file = |key: &String| {
        let stamps = identified
            .rows()
            .filter(|row| row["partition_offset"] == offset && row["volume_key"] == key.as_str())
            .map(|row| row["image_stamp"].as_str())
            .chain(
                history
                    .iter()
                    .filter(|seen| seen.offset == offset && seen.key.as_ref() == Some(key))
                    .map(|seen| seen.stamp.as_deref()),
            );
        stamp.is_some() && stamps.into_iter().all(|seen| seen == stamp.as_deref())
    };
    // Known from this very file only.
    let own = known.iter().find(|key| of_file(key));
    let found = if known.is_empty() || own.is_some() {
        Found {
            key: own.cloned().unwrap_or(digest),
            event: serde_json::json!({"result": FIRST}),
        }
    } else {
        tell_apart(case, image, offset, digest, &known, &history, &identified)
    };
    if stamp.is_some() && (inspected || !known.is_empty() && own.is_none()) {
        let mut event = found.event;
        event["schema_version"] = 1.into();
        event["event"] = IDENTIFY_EVENT.into();
        event["identified_unix"] = crate::util::now_unix().unwrap_or_default().into();
        event["image_path"] = path.into();
        event["image_stamp"] = stamp.clone().into();
        event["partition_offset"] = offset.into();
        event["volume_key"] = found.key.as_str().into();
        if let Err(err) = crate::tsk::append_tsk_audit(case, &event.to_string()) {
            eprintln!("warning: {err}");
        }
    }
    Present {
        key: Some(found.key),
        stamp,
    }
}

/// The volumes with this digest, `<digest>` or `<digest>+<n>`.
fn known_keys(
    history: &[Inspection],
    identified: &Identified,
    offset: u64,
    digest: &str,
) -> Vec<String> {
    let mut known = Vec::new();
    let logged = identified
        .rows()
        .filter(|row| row["partition_offset"] == offset)
        .filter_map(|row| volume_identity::stored(row["volume_key"].as_str()));
    for key in history
        .iter()
        .filter(|seen| seen.offset == offset)
        .filter_map(|seen| seen.key.clone())
        .chain(logged)
    {
        if key.split('+').next() == Some(digest) && !known.contains(&key) {
            known.push(key);
        }
    }
    known
}

struct AtHand {
    image: String,
    verified: bool,
}

/// The other image files of volume `key` that are still where, and what,
/// they were.
fn at_hand(
    history: &[Inspection],
    identified: &Identified,
    offset: u64,
    key: &str,
    except: &str,
) -> Vec<AtHand> {
    let inspected = history
        .iter()
        .filter(|seen| seen.offset == offset && seen.key.as_deref() == Some(key))
        .filter_map(|seen| Some((seen.image.as_str(), seen.stamp.as_deref()?)));
    let logged = identified
        .rows()
        .filter(|row| row["partition_offset"] == offset && row["volume_key"] == key)
        .filter_map(|row| Some((row["image_path"].as_str()?, row["image_stamp"].as_str()?)));
    let mut now = HashMap::new();
    let mut seen = HashSet::new();
    let mut found: Vec<_> = inspected
        .chain(logged)
        .filter(|(image, _)| *image != except)
        .filter(|(image, stamp)| {
            let now = now
                .entry(*image)
                .or_insert_with(|| image_stamp(Path::new(image)));
            now.as_deref() == Some(stamp) && seen.insert(*image)
        })
        .map(|(image, stamp)| AtHand {
            image: image.to_owned(),
            verified: identified.verified(offset, key, Some(stamp)),
        })
        .collect();
    found.sort_by_key(|other| !other.verified);
    found
}

/// Whether the image file last read at `path` was `key` without a doubt
/// about another image.
fn was_verified(
    history: &[Inspection],
    identified: &Identified,
    offset: u64,
    key: &str,
    path: &str,
) -> bool {
    let logged = identified.rows().rev().find(|row| {
        row["partition_offset"] == offset
            && row["image_path"] == path
            && row["image_stamp"].is_string()
    });
    let last = match logged {
        Some(row) => (row["volume_key"].as_str(), row["image_stamp"].as_str()),
        None => match history
            .iter()
            .rev()
            .find(|seen| seen.offset == offset && seen.image == path)
        {
            Some(seen) => (seen.key.as_deref(), seen.stamp.as_deref()),
            None => return false,
        },
    };
    last.0 == Some(key)
        && identified
            .of(offset, last.1)
            .is_some_and(|row| row["volume_key"] == key && row["result"] != NOT_COMPARED)
}

struct Found {
    key: String,
    event: serde_json::Value,
}

/// The digest samples the recordings, so two images can differ in a place it
/// did not read. An image is another image's volume only when all footage of
/// the two is equal. With no other image at hand, what was read out of the
/// volume is compared; a difference makes it a volume of its own,
/// `<digest>+<n>`, and equality is recorded as not compared in full.
fn tell_apart(
    case: &Path,
    image: &Path,
    offset: u64,
    digest: String,
    known: &[String],
    history: &[Inspection],
    identified: &Identified,
) -> Found {
    let path = spelled(image);
    // The best of what was not ruled out: `(read-outs that are equal, key)`.
    let mut likely: Option<(Vec<&str>, &String)> = None;
    for key in known {
        if let Some(other) = at_hand(history, identified, offset, key, &path).first() {
            match compare(case, Path::new(&other.image), image, offset) {
                Ok(true) => {
                    let result = if other.verified { SAME } else { NOT_COMPARED };
                    return Found {
                        key: key.clone(),
                        event: serde_json::json!({"result": result, "compared_with": other.image}),
                    };
                }
                Ok(false) => continue,
                Err(err) => eprintln!(
                    "warning: {} and {} were not compared: {err}",
                    image.display(),
                    other.image
                ),
            }
        }
        let of_key = || {
            identified.rows().filter(move |row| {
                row["volume_key"] == *key
                    && row["partition_offset"] == offset
                    && row["event"] != IDENTIFY_EVENT
                    && row["sha256"].is_string()
            })
        };
        let from_verified = |row: &&serde_json::Value| {
            identified.verified(offset, key, row["image_stamp"].as_str())
        };
        let any = of_key().any(|row| from_verified(&row));
        // Read-outs of one place (a second copy) are compared once.
        let read: HashMap<String, &serde_json::Value> = of_key()
            .filter(|row| !any || from_verified(row))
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
        let mut equal = Vec::new();
        let differs = read.values().any(|row| {
            match crate::tsk::recorded_digest(image, row) {
                Ok(now) if row["sha256"] == now => equal.extend(row["sha256"].as_str()),
                Ok(_) => return true,
                Err(_) => {}
            }
            false
        });
        if !differs
            && equal.len() == read.len()
            && was_verified(history, identified, offset, key, &path)
        {
            return Found {
                key: key.clone(),
                event: serde_json::json!({"result": TOUCHED, "read_outs": equal}),
            };
        }
        if !differs
            && likely
                .as_ref()
                .is_none_or(|best| best.0.len() < equal.len())
        {
            likely = Some((equal, key));
        }
    }
    match likely {
        Some((equal, key)) => Found {
            key: key.clone(),
            event: serde_json::json!({"result": NOT_COMPARED, "read_outs": equal}),
        },
        None => {
            let free = (2..).map(|n| format!("{digest}+{n}"));
            let key = if known.contains(&digest) {
                free.into_iter().find(|key| !known.contains(key))
            } else {
                Some(digest)
            };
            Found {
                key: key.expect("a free number"),
                event: serde_json::json!({"result": FIRST}),
            }
        }
    }
}

/// [`volume_identity::same_footage`], shown as a job when it takes a while.
fn compare(case: &Path, a: &Path, b: &Path, offset: u64) -> Result<bool, String> {
    use crate::case_db;
    let began = std::time::Instant::now();
    let mut shown = began;
    let mut job = None;
    let result = volume_identity::same_footage(a, b, offset, &mut |done, total| {
        if shown.elapsed() < std::time::Duration::from_secs(2) {
            return;
        }
        shown = std::time::Instant::now();
        let (done, total) = (done >> 20, total.div_ceil(1 << 20));
        println!("comparing the footage of two images: {done} of {total} MB");
        let job = job.get_or_insert_with(|| {
            case_db::start_job(case, "compare-images", b, Some(total), "{}").ok()
        });
        if let Some(job) = job {
            let _ = case_db::report_job_progress(case, &job.job_id, Some(total), done);
        }
    });
    if let Some(job) = job.flatten() {
        let _ = match &result {
            Ok(_) => case_db::complete_job(case, &job.job_id, 1, "compare-images completed"),
            Err(err) => case_db::fail_job(case, &job.job_id, err),
        };
    }
    result
}

/// One line for every image taken for the same card as another one although
/// their footage was not compared in full.
pub(crate) fn not_compared(case: &Path) -> Vec<String> {
    let history = history(case).unwrap_or_default();
    let identified = Identified::load(case);
    let mut done = HashSet::new();
    let mut lines = Vec::new();
    for seen in history.iter().rev() {
        if !done.insert((&seen.image, seen.offset)) {
            continue;
        }
        let Ok(volume) =
            CardVolume::load(case, Path::new(&seen.image), seen.offset, seen.key.clone())
        else {
            continue;
        };
        let event = identified.of(seen.offset, seen.stamp.as_deref());
        // In full, with an image that has a line of its own if it needs one.
        let compared = event.is_some_and(|row| row["compared_with"].is_string());
        let verified = event.is_some_and(|row| row["result"] == FIRST || row["result"] == SAME);
        let other = history.iter().enumerate().find(|(i, other)| {
            volume.members.contains(i)
                && other.image != seen.image
                && !compared
                && identified
                    .of(other.offset, other.stamp.as_deref())
                    .is_none_or(|row| row["compared_with"] != seen.image.as_str())
                && match (&other.stamp, &seen.stamp) {
                    (Some(a), Some(b)) => a != b && !verified,
                    // By an older version: which bytes it saw is not known.
                    _ => true,
                }
        });
        if let Some((_, other)) = other {
            lines.push(format!(
                "{} — 같은 카드({})로 보았지만 영상 전체를 비교하지 않음",
                seen.image, other.image
            ));
        }
    }
    lines
}

/// Refuses to read for a listing or search of another volume than the image
/// holds now: another card's image was saved over it.
pub(crate) fn require_same(
    image: &Path,
    listed: Option<&str>,
    present: &Present,
) -> Result<(), String> {
    match (volume_identity::stored(listed), &present.key) {
        (Some(listed), now) if now.as_ref() != Some(&listed) => Err(format!(
            "{}: the image at this path is no longer the one that was inspected; inspect it again",
            image.display()
        )),
        _ => Ok(()),
    }
}

/// [`require_same`] for the newest inspection of `image`, if there is one.
pub(crate) fn require_inspected(case: &Path, image: &Path, offset: u64) -> Result<(), String> {
    let path = spelled(image);
    let listed = history(case)?
        .into_iter()
        .rev()
        .find(|seen| seen.image == path && seen.offset == offset)
        .and_then(|seen| seen.key);
    if listed.is_none() {
        return Ok(());
    }
    require_same(image, listed.as_deref(), &present(case, image, offset))
}

/// `volume_key`, `image_stamp` and `unscoped_ids` of a new inspection
/// summary. `listed` is the stamp from before the listing. The owner of the ids without a scope is settled once and then
/// copied on, so it cannot change while marks point at them.
pub(crate) fn summary_fields(
    case: &Path,
    image: &Path,
    offset: u64,
    listed: Option<(String, bool)>,
) -> Result<serde_json::Value, String> {
    let Present { key, stamp } = identify(case, image, offset, true, true);
    if stamp != listed.map(|(stamp, _)| stamp) {
        return Err(format!(
            "{}: the image changed while it was inspected; inspect it again",
            image.display()
        ));
    }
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
pub(crate) mod tests;
