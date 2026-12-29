//! The identity of a volume: a digest of what it holds.
//!
//! Two images of one card taken at different times agree in nearly
//! everything: size, boot sector, allocation table, and on recorders that
//! allocate every file at full size even the folder listing. So the digest
//! covers the directory of the file system (names, sizes, times and places,
//! deleted entries included) and bytes out of the recordings themselves. It
//! leaves out what mounting or reading a card changes (access times, dirty
//! flags), and it depends on the volume alone: a copy, an E01 version and
//! any listing tool give the same digest.

use crate::sha256::Sha256Stream;
use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

const PREFIX: &str = "v2:";
const SAMPLED: &str = "v2:sampled:";
/// Bytes read at each sampled place.
const SAMPLE: u64 = 4096;
/// Most places read out of the recordings of one volume.
const MAX_SAMPLES: usize = 4096;
/// A volume of an unknown file system up to this size is digested whole.
const WHOLE_BYTES: u64 = 4 << 30;
/// Start of a larger one: superblocks (their write times and counters).
const HEAD_BYTES: u64 = 8 << 20;

/// A stored digest, when it was made by these rules. The digest of earlier
/// builds saw neither the listing nor the recordings and proves nothing.
pub(crate) fn stored(key: Option<&str>) -> Option<String> {
    key.filter(|key| key.starts_with(PREFIX)).map(str::to_owned)
}

/// The digest of a large volume whose file system is not read here. Its
/// superblock changes when the volume is mounted for writing.
pub(crate) fn is_sampled(key: &str) -> bool {
    key.starts_with(SAMPLED)
}

/// The digest of the volume that starts at byte `base`; `None` when it
/// cannot be read well enough to tell it from another one.
pub(crate) fn volume_key(reader: &mut (impl Read + Seek), base: u64) -> Option<String> {
    let len = reader
        .seek(SeekFrom::End(0))
        .ok()?
        .checked_sub(base)
        .filter(|len| *len > 0)?;
    let mut digest = Sha256Stream::default();
    digest.update(&len.to_le_bytes());
    let mut boot = read_at(reader, base, 512).ok()?;
    boot.resize(512, 0);
    if crate::fatfs::probe(&boot).is_some() {
        fat(reader, base, boot, &mut digest, None).ok()?;
    } else if boot[3..11] == *b"NTFS    " {
        ntfs(reader, base, &boot, &mut digest, None).ok()?;
    } else if len <= WHOLE_BYTES {
        reader.seek(SeekFrom::Start(base)).ok()?;
        let mut buffer = vec![0; len.min(1 << 20) as usize];
        loop {
            match reader.read(&mut buffer).ok()? {
                0 => break,
                read => digest.update(&buffer[..read]),
            }
        }
    } else {
        digest.update(&read_at(reader, base, HEAD_BYTES).ok()?);
        let step = len / MAX_SAMPLES as u64;
        for at in 0..MAX_SAMPLES as u64 {
            sample(reader, base + step / 2 + at * step, &mut digest);
        }
        return Some(format!("{SAMPLED}{}", digest.finish()));
    }
    Some(format!("{PREFIX}{}", digest.finish()))
}

/// What the image file holds, as far as the digests of its volumes tell.
pub(crate) fn content(image: &Path) -> String {
    let mut digest = Sha256Stream::default();
    if let Ok(mut reader) = crate::ewf::open_image(image) {
        let ntfs = read_at(&mut reader, 0, 512)
            .is_ok_and(|boot| boot.get(3..11) == Some(b"NTFS    ".as_slice()));
        let mut starts: Vec<u64> = match crate::fatfs::partitions(&mut reader) {
            Ok(found) if !ntfs => found.iter().map(|partition| partition.start).collect(),
            _ => Vec::new(),
        };
        if starts.is_empty() {
            starts.push(0);
        }
        for start in starts {
            let key = volume_key(&mut reader, start);
            digest.update(key.as_deref().unwrap_or("unreadable").as_bytes());
        }
    }
    digest.finish()[..32].to_owned()
}

/// Byte runs of a volume.
type Runs = Vec<(u64, u64)>;

/// Every place of the volume that holds footage or may: the recordings and
/// the free space, where deleted ones are. All of it on a file system that
/// is not read here.
fn footage(reader: &mut (impl Read + Seek), base: u64) -> Result<Runs, String> {
    let end = reader.seek(SeekFrom::End(0)).map_err(|e| e.to_string())?;
    let mut boot = read_at(reader, base, 512).map_err(|e| e.to_string())?;
    boot.resize(512, 0);
    let (mut runs, mut unused) = (Runs::new(), Sha256Stream::default());
    if crate::fatfs::probe(&boot).is_some() {
        fat(reader, base, boot, &mut unused, Some(&mut runs))?;
    } else if boot[3..11] == *b"NTFS    " {
        ntfs(reader, base, &boot, &mut unused, Some(&mut runs))?;
    } else {
        runs.push((base, end.saturating_sub(base)));
    }
    runs.sort_unstable();
    let mut merged = Runs::new();
    for (start, bytes) in runs {
        let stop = start.saturating_add(bytes).min(end);
        match merged.last_mut() {
            Some(last) if start <= last.0 + last.1 => {
                last.1 = last.1.max(stop.saturating_sub(last.0))
            }
            _ if start < stop => merged.push((start, stop - start)),
            _ => {}
        }
    }
    Ok(merged)
}

/// Whether the volumes at `offset` (in sectors) of two images hold the same
/// footage, byte for byte. `progress(done, total)` counts bytes.
pub(crate) fn same_footage(
    a: &Path,
    b: &Path,
    offset: u64,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<bool, String> {
    const STEP: u64 = 8 << 20;
    let base = offset
        .checked_mul(512)
        .ok_or("partition offset overflows")?;
    let mut images = [crate::ewf::open_image(a)?, crate::ewf::open_image(b)?];
    let runs = footage(&mut images[0], base)?;
    if runs != footage(&mut images[1], base)? {
        return Ok(false);
    }
    let total = runs.iter().map(|run| run.1).sum();
    let mut done = 0;
    let [first, second] = &mut images;
    for (start, bytes) in runs {
        let mut at = 0;
        while at < bytes {
            let take = (bytes - at).min(STEP);
            // Two drives are read at once.
            let (one, two) = std::thread::scope(|scope| {
                let one = scope.spawn(|| read_at(first, start + at, take));
                let two = read_at(second, start + at, take);
                (one.join().expect("image reader"), two)
            });
            let (one, two) = (
                one.map_err(|e| e.to_string())?,
                two.map_err(|e| e.to_string())?,
            );
            if one != two {
                return Ok(false);
            }
            at += take;
            done += take;
            progress(done, total);
        }
    }
    Ok(true)
}

/// Up to `bytes` at `at`, less at the end of the image.
fn read_at(reader: &mut (impl Read + Seek), at: u64, bytes: u64) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    reader.seek(SeekFrom::Start(at))?;
    reader.take(bytes).read_to_end(&mut out)?;
    Ok(out)
}

fn sample(reader: &mut (impl Read + Seek), at: u64, digest: &mut Sha256Stream) {
    digest.update(&at.to_le_bytes());
    match read_at(reader, at, SAMPLE) {
        Ok(bytes) => digest.update(&bytes),
        Err(_) => digest.update(b"unreadable"),
    }
}

/// Reads places out of every recording: a quarter in, half way, the start
/// and three quarters in, as many of them as the bound allows.
fn sample_files(
    reader: &mut (impl Read + Seek),
    files: &[Vec<(u64, u64)>],
    digest: &mut Sha256Stream,
) {
    if files.is_empty() {
        return;
    }
    let each = (MAX_SAMPLES / files.len()).clamp(1, 4);
    let mut places: Vec<u64> = files
        .iter()
        .step_by(files.len().div_ceil(MAX_SAMPLES))
        .flat_map(|runs| {
            let bytes: u64 = runs.iter().map(|run| run.1).sum();
            [bytes / 4, bytes / 2, 0, bytes / 4 * 3]
                .into_iter()
                .take(each)
                .filter_map(move |mut skip| {
                    runs.iter().find_map(|&(start, bytes)| {
                        if skip < bytes {
                            return Some(start + skip);
                        }
                        skip -= bytes;
                        None
                    })
                })
        })
        .collect();
    // In the order of the disk: a spinning one then hardly seeks.
    places.sort_unstable();
    places.dedup();
    for at in places {
        sample(reader, at, digest);
    }
}

fn fat(
    reader: &mut (impl Read + Seek),
    base: u64,
    mut boot: Vec<u8>,
    digest: &mut Sha256Stream,
    footage: Option<&mut Runs>,
) -> Result<(), String> {
    use crate::fatfs::{FsKind, Volume};
    let mut volume = Volume::open(&mut *reader, base)?;
    // The dirty flag, and on exFAT the volume flags and the fill level.
    match volume.kind() {
        FsKind::Fat32 => boot[65] = 0,
        FsKind::Exfat => {
            boot[106..108].fill(0);
            boot[112] = 0;
        }
    }
    digest.update(&boot);
    let scan = volume.list()?;
    let mut recordings = Vec::new();
    for (live, entries) in [(true, &scan.live), (false, &scan.entries)] {
        for entry in entries {
            let runs = if live {
                volume.file_runs(entry)?
            } else {
                // Where a deleted file most likely was.
                volume
                    .cluster_offset(entry.first_cluster)
                    .map(|start| (start, entry.size.min(volume.cluster_bytes())))
                    .into_iter()
                    .collect()
            };
            digest.update(
                serde_json::json!([
                    live,
                    entry.card_path(),
                    entry.offset - base,
                    entry.size,
                    entry.valid_data_length,
                    entry.first_cluster,
                    entry.times.created,
                    entry.times.modified,
                ])
                .to_string()
                .as_bytes(),
            );
            if crate::tsk::path_has_video_extension(&entry.name) {
                recordings.push(runs);
            }
        }
    }
    let Some(footage) = footage else {
        drop(volume);
        sample_files(reader, &recordings, digest);
        return Ok(());
    };
    for entry in &scan.live {
        if crate::tsk::path_has_video_extension(&entry.name) {
            footage.extend(volume.file_runs(entry)?);
        }
    }
    let unit = volume.cluster_bytes();
    for cluster in (0..volume.cluster_count()).map(|index| (index + 2) as u32) {
        if volume.is_allocated(cluster) == Some(false)
            && let Some(start) = volume.cluster_offset(cluster)
        {
            match footage.last_mut() {
                Some(last) if last.0 + last.1 == start => last.1 += unit,
                _ => footage.push((start, unit)),
            }
        }
    }
    Ok(())
}

fn le16(bytes: &[u8], at: usize) -> Option<usize> {
    let part = bytes.get(at..at + 2)?;
    Some(u16::from_le_bytes(part.try_into().ok()?).into())
}

fn le32(bytes: &[u8], at: usize) -> Option<usize> {
    let part = bytes.get(at..at + 4)?;
    Some(u32::from_le_bytes(part.try_into().ok()?) as usize)
}

fn le64(bytes: &[u8], at: usize) -> Option<u64> {
    let part = bytes.get(at..at + 8)?;
    Some(u64::from_le_bytes(part.try_into().ok()?))
}

/// Records before this one are the file system's own files.
const FIRST_USER_RECORD: u64 = 24;
/// `$Bitmap`: a bit for every cluster in use.
const BITMAP_RECORD: u64 = 6;
/// The folder of the change journal and other bookkeeping.
const EXTEND_RECORD: u64 = 11;

/// The master file table names every file, deleted ones included.
fn ntfs(
    reader: &mut (impl Read + Seek),
    base: u64,
    boot: &[u8],
    digest: &mut Sha256Stream,
    mut footage: Option<&mut Runs>,
) -> Result<(), String> {
    let geometry = || {
        let sector = le16(boot, 11).filter(|n| (256..=4096).contains(n))? as u64;
        let cluster = sector
            * match boot[13] {
                0 => return None,
                n @ 1..=0x80 => u64::from(n),
                n => 1u64.checked_shl(256 - u32::from(n))?,
            };
        let record = match boot[64] as i8 {
            0 => return None,
            n @ 1.. => n as u64 * cluster,
            n => 1u64.checked_shl(u32::from(n.unsigned_abs()))?,
        };
        let table = le64(boot, 48)?.checked_mul(cluster)?.checked_add(base)?;
        (512..=1 << 16)
            .contains(&record)
            .then_some((cluster, record as usize, table))
    };
    let (cluster, record_bytes, table) = geometry().ok_or("invalid NTFS boot sector")?;
    digest.update(boot);
    let first = read_at(reader, table, record_bytes as u64).map_err(|e| e.to_string())?;
    let first = MftRecord::parse(first, base, cluster).ok_or("the first MFT record is damaged")?;

    // The table's own extents by their first cluster in the file. Further
    // ones are in extension records, which lie in the extents before them.
    let mut extents: BTreeMap<u64, Vec<(u64, u64)>> = first.data.into_iter().collect();
    let (mut next, mut number, mut files) = (0u64, 0u64, 0u64);
    let mut pending = Vec::new();
    let mut recordings = Vec::new();
    let mut bitmap = Runs::new();
    while let Some(runs) = extents.remove(&next) {
        for (start, bytes) in runs {
            next += bytes / cluster;
            let mut at = 0;
            while at < bytes {
                let take = (bytes - at).min(1 << 20);
                let read = read_at(reader, start + at, take).map_err(|e| e.to_string())?;
                let short = (read.len() as u64) < take;
                pending.extend(read);
                let whole = pending.len() / record_bytes * record_bytes;
                for raw in pending[..whole].chunks_exact(record_bytes) {
                    let this = number;
                    number += 1;
                    let Some(record) = MftRecord::parse(raw.to_vec(), base, cluster) else {
                        continue;
                    };
                    if record.base == Some(0) {
                        extents.extend(record.data);
                        continue;
                    }
                    if let Some(footage) = footage.as_deref_mut()
                        && let Some((_, runs)) = &record.data
                    {
                        if this == BITMAP_RECORD {
                            bitmap.extend(runs);
                        } else if this >= FIRST_USER_RECORD && record.video != Some(false) {
                            footage.extend(runs);
                        }
                    }
                    if this < FIRST_USER_RECORD
                        || record.base.is_some_and(|base| base < FIRST_USER_RECORD)
                        || record.parent == Some(EXTEND_RECORD)
                    {
                        continue;
                    }
                    files += 1;
                    digest.update(&this.to_le_bytes());
                    digest.update(&record.facts);
                    if record.is_live_file
                        && record.video != Some(false)
                        && let Some((0, runs)) = record.data
                    {
                        recordings.push(runs);
                    }
                }
                pending.drain(..whole);
                if short {
                    digest.update(b"image ends inside the file table");
                    break;
                }
                at += take;
            }
        }
    }
    if files == 0 && number <= FIRST_USER_RECORD {
        return Err("the MFT is outside the image".into());
    }
    if let Some(footage) = footage {
        let mut place = base;
        for (start, bytes) in bitmap {
            let map = read_at(reader, start, bytes).map_err(|e| e.to_string())?;
            for used in map
                .iter()
                .flat_map(|byte| (0..8).map(move |bit| byte >> bit & 1))
            {
                if used == 0 {
                    match footage.last_mut() {
                        Some(last) if last.0 + last.1 == place => last.1 += cluster,
                        _ => footage.push((place, cluster)),
                    }
                }
                place += cluster;
            }
        }
        return Ok(());
    }
    sample_files(reader, &recordings, digest);
    Ok(())
}

/// What the digest needs of one MFT record.
struct MftRecord {
    /// The record this one continues; `None` for a file's own record.
    base: Option<u64>,
    parent: Option<u64>,
    is_live_file: bool,
    /// Whether a name in this record is a video's; `None` without a name.
    video: Option<bool>,
    /// Unnamed data: its first cluster in the file and its byte runs.
    data: Option<(u64, Vec<(u64, u64)>)>,
    facts: Vec<u8>,
}

impl MftRecord {
    fn parse(mut raw: Vec<u8>, volume: u64, cluster: u64) -> Option<Self> {
        if !raw.starts_with(b"FILE") {
            return None;
        }
        // The last two bytes of every sector are kept in the header.
        let (fixups, count) = (le16(&raw, 4)?, le16(&raw, 6)?);
        for sector in 1..count {
            let (end, saved) = (sector * 512 - 2, fixups + sector * 2);
            if raw.get(end..end + 2)? != raw.get(fixups..fixups + 2)? {
                return None;
            }
            raw.copy_within(saved..saved + 2, end);
        }
        const NUMBER: u64 = (1 << 48) - 1;
        let base = le64(&raw, 32)?;
        let flags = le16(&raw, 22)?;
        let mut record = Self {
            base: (base != 0).then_some(base & NUMBER),
            parent: None,
            is_live_file: flags & 3 == 1,
            video: None,
            data: None,
            facts: Vec::new(),
        };
        // How often the record was used, whether it is in use, its base.
        record.facts.extend(&raw[16..18]);
        record.facts.extend(&raw[22..24]);
        record.facts.extend(&raw[32..40]);
        let mut at = le16(&raw, 20)?;
        while let (Some(kind), Some(len)) = (le32(&raw, at), le32(&raw, at + 4)) {
            let Some(attribute) = raw
                .get(at..at + len)
                .filter(|_| kind != 0xFFFF_FFFF && len >= 24)
            else {
                break;
            };
            record.attribute(kind, attribute, volume, cluster);
            at += len;
        }
        Some(record)
    }

    /// Adds one attribute; a damaged one adds nothing.
    fn attribute(&mut self, kind: usize, raw: &[u8], volume: u64, cluster: u64) -> Option<()> {
        let resident = raw[8] == 0;
        let value = || {
            let at = le16(raw, 20)?;
            raw.get(at..at + le32(raw, 16)?)
        };
        match kind {
            // Times: created and modified, not the access time.
            0x10 => self.facts.extend(value()?.get(..16)?),
            0x30 => {
                let value = value()?;
                let name = value.get(66..66 + usize::from(*value.get(64)?) * 2)?;
                self.parent = Some(le64(value, 0)? & ((1 << 48) - 1));
                self.facts.extend(&value[..8]);
                self.facts.extend(name);
                let units: Vec<u16> = name
                    .chunks_exact(2)
                    .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                    .collect();
                let video = crate::tsk::path_has_video_extension(&String::from_utf16_lossy(&units));
                self.video = Some(video || self.video == Some(true));
            }
            0x80 => {
                let name = le16(raw, 10)?;
                self.facts
                    .extend(raw.get(name..name + usize::from(raw[9]) * 2)?);
                if resident {
                    self.facts.extend(value()?);
                    return Some(());
                }
                let first = le64(raw, 16)?;
                let runs = raw.get(le16(raw, 32)?..)?;
                self.facts.extend(first.to_le_bytes());
                if first == 0 {
                    self.facts.extend(raw.get(48..64)?);
                }
                let (runs, used) = data_runs(runs, volume, cluster);
                self.facts.extend(used);
                if raw[9] == 0 {
                    self.data = Some((first, runs));
                }
            }
            _ => {}
        }
        Some(())
    }
}

/// The byte runs of a mapping pairs list, without its holes, and the part of
/// the list they were read from.
fn data_runs(list: &[u8], volume: u64, cluster: u64) -> (Vec<(u64, u64)>, &[u8]) {
    let mut runs = Vec::new();
    let (mut at, mut place) = (0, 0i64);
    while let Some(&head) = list.get(at).filter(|head| **head != 0) {
        let (count_bytes, place_bytes) = (usize::from(head & 15), usize::from(head >> 4));
        let end = at + 1 + count_bytes + place_bytes;
        let Some(fields) = list.get(at + 1..end) else {
            break;
        };
        if count_bytes > 8 || place_bytes > 8 {
            break;
        }
        at = end;
        let (count, step) = fields.split_at(count_bytes);
        let count = count
            .iter()
            .rev()
            .fold(0, |n, byte| n << 8 | u64::from(*byte));
        let Some(last) = step.last() else { continue };
        let sign = if last & 0x80 != 0 { -1 } else { 0 };
        place = place.wrapping_add(
            step.iter()
                .rev()
                .fold(sign, |n: i64, byte| n << 8 | i64::from(*byte)),
        );
        let run = u64::try_from(place)
            .ok()
            .and_then(|place| place.checked_mul(cluster)?.checked_add(volume))
            .zip(count.checked_mul(cluster));
        match run {
            Some((start, bytes)) if start.checked_add(bytes).is_some() => runs.push((start, bytes)),
            _ => break,
        }
    }
    (runs, &list[..at])
}

#[cfg(test)]
#[path = "volume_identity_tests.rs"]
mod tests;
