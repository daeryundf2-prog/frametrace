//! Read-only FAT32 / exFAT reader for deleted-video triage without Sleuth
//! Kit: the directory entries of a volume (live, deleted, and the ones left
//! behind in free clusters), their sizes and times as the entry states
//! them, and the clusters a deleted file most likely occupied, graded
//! against the allocation state now.
//!
//! The reader works on any `Read + Seek` at a volume byte offset — a raw
//! image file, one partition of it ([`partitions`] / [`find_volumes`]), or
//! a volume handle a later caller opens — through [`Volume::open`].
//! Nothing is ever written.
//!
//! Every on-disk field is hostile: all arithmetic is checked, allocations
//! are bounded by the image size and fixed caps, chains and walks are
//! bounded, and every bound that bites is reported in [`Volume::limits`] /
//! [`Scan::limits`] instead of being applied silently.
//!
//! Specifications: Microsoft "FAT32 File System Specification" (v1.03) and
//! Microsoft "exFAT file system specification" (2019).

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::{Read, Seek, SeekFrom, Write};

/// Deepest folder nesting the walk follows.
pub const MAX_DEPTH: usize = 64;
/// Most directory entries parsed in one scan (all folders together).
pub const MAX_ENTRIES: usize = 2_000_000;
/// Most clusters one directory is followed through (a FAT32 directory
/// holds at most 65 536 entries; this bounds hostile chains).
const MAX_DIR_CLUSTERS: u64 = 65_536;
/// Most data clusters a volume is read for (bounds the allocation bitset
/// to 128 MiB; a volume this large is still read up to the cap).
const MAX_CLUSTERS: u64 = 1 << 30;
/// Most free-cluster directories (formatted card, deleted folders) parsed.
const MAX_ORPHAN_DIRS: usize = 100_000;
/// Most first-cluster aliases tried for a FAT32 entry whose high word was
/// zeroed (2^28 clusters / 2^16).
const MAX_ALIASES: usize = 4096;
/// Most LFN entries one long name may use (255 chars / 13).
const MAX_LFN_ENTRIES: usize = 20;
/// Most GPT entries read.
const MAX_GPT_ENTRIES: u64 = 1024;
/// Most EBR links followed for MBR logical partitions.
const MAX_EBR_LINKS: usize = 64;
/// Sector size the partition tables are read with.
const TABLE_SECTOR: u64 = 512;
/// Bytes read per free-space chunk while looking for orphan directories.
const FREE_CHUNK: u64 = 4 * 1024 * 1024;
/// Bytes handed to a header check from a candidate's first cluster.
const HEAD_BYTES: u64 = 512;

/// Which filesystem a boot sector describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsKind {
    Fat32,
    Exfat,
}

impl FsKind {
    pub fn label(self) -> &'static str {
        match self {
            FsKind::Fat32 => "FAT32",
            FsKind::Exfat => "exFAT",
        }
    }
}

/// One partition of a raw image, in bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Partition {
    pub start: u64,
    pub bytes: u64,
    /// `mbr`, `gpt`, or `none` (the image is a bare volume).
    pub table: &'static str,
    /// Table type label (MBR type byte / GPT type GUID name).
    pub kind: String,
}

/// Times exactly as the directory entry states them. FAT32 times carry no
/// zone (they are whatever clock the recorder had); exFAT times carry the
/// recorder's UTC offset when the entry marks it valid (`+09:00` suffix).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntryTimes {
    pub created: Option<String>,
    pub modified: Option<String>,
    pub accessed: Option<String>,
}

/// One file entry the scan reports: deleted, left after the directory's
/// end marker, or found in a free cluster.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    /// Folder path of the known parents, `/`-separated without a leading
    /// slash (empty = the root, or the orphan directory itself).
    pub folder: String,
    /// Set when the entry was found in a directory cluster that is free now
    /// (its parents are unknown): the cluster the folder path starts at.
    pub orphan_cluster: Option<u32>,
    /// FAT32 `0xE5` / exFAT InUse bit clear.
    pub deleted: bool,
    /// Not marked deleted but placed after the directory's end marker.
    pub stale: bool,
    /// A parent folder is deleted or unreachable, so the entry is too even
    /// when it is not marked.
    pub lost_parent: bool,
    pub is_dir: bool,
    pub size: u64,
    /// exFAT: bytes actually written (`ValidDataLength`); `None` on FAT32.
    pub valid_data_length: Option<u64>,
    pub first_cluster: u32,
    /// FAT32: the high word of the first cluster is zero (the driver zeroes
    /// it on delete, so the true cluster may be an alias).
    pub hi_word_zero: bool,
    /// exFAT NoFatChain: the data is one contiguous run from `first_cluster`.
    pub no_fat_chain: bool,
    pub times: EntryTimes,
    /// Byte offset in the reader of the entry (FAT32 8.3 entry / exFAT 0x85).
    pub offset: u64,
    /// The long name (FAT32) or the entry set (exFAT) verified its checksum.
    pub checksum_ok: bool,
}

impl Entry {
    pub(crate) fn written_bytes(&self) -> u64 {
        self.valid_data_length.unwrap_or(self.size).min(self.size)
    }

    /// Folder and name, `/`-separated.
    pub fn card_path(&self) -> String {
        if self.folder.is_empty() {
            self.name.clone()
        } else {
            format!("{}/{}", self.folder, self.name)
        }
    }
}

/// What a scan found.
#[derive(Debug, Default, Clone)]
pub struct Scan {
    /// Deleted / stale / orphan file entries (no directories).
    pub entries: Vec<Entry>,
    /// Live file entries of the tree.
    pub live: Vec<Entry>,
    /// Directories walked (live and deleted, from the root).
    pub directories: usize,
    /// Directory clusters found in free space.
    pub orphan_dirs: usize,
    pub free_clusters: u64,
    /// Every bound that bit, in words.
    pub limits: Vec<String>,
}

/// Why a zero high cluster word was not resolved to another cluster.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AliasRefusal {
    /// Another file states the cluster found as its own start: the recorded
    /// cluster is taken as it stands.
    Owned,
    /// Several clusters hold the header, or several files can claim the only
    /// one and their times do not tell the last. Nothing is read.
    Contested,
    /// A file written later claims the cluster found. Nothing is read.
    Superseded,
}

/// What tells one file from another among entries that name the same start:
/// a rename or a finished temporary file leaves a second entry with the same
/// size and times. Entries without a time are never taken for one file.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct FileKey {
    size: u64,
    created: Option<String>,
    modified: Option<String>,
    /// The entry's own offset when it has no time.
    undated: Option<u64>,
}

impl FileKey {
    fn of(entry: &Entry) -> Self {
        FileKey {
            size: entry.size,
            created: entry.times.created.clone(),
            modified: entry.times.modified.clone(),
            undated: entry.times.modified.is_none().then_some(entry.offset),
        }
    }

    /// When it was last written on this volume: a copied file keeps an older
    /// modification time than its creation here.
    fn written(&self) -> Option<&String> {
        self.modified.as_ref()?;
        self.modified.as_ref().max(self.created.as_ref())
    }
}

/// Whether bytes start like the container a file extension implies (`None` =
/// no rule for the extension).
pub type HeaderRule<'a> = dyn Fn(&str, &[u8]) -> Option<bool> + 'a;

fn extension(name: &str) -> String {
    std::path::Path::new(name)
        .extension()
        .map(|ext| ext.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

/// [`HeaderRule`] for one file under all its names.
fn starts_like(extensions: &[String], head: &[u8], header_ok: &HeaderRule<'_>) -> Option<bool> {
    extensions
        .iter()
        .filter_map(|ext| header_ok(ext, head))
        .max()
}

/// Where a deleted entry's bytes are, graded against the allocation now.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Layout {
    /// `(reader byte offset, bytes)` runs in file order; they sum to at
    /// most the entry's size.
    pub runs: Vec<(u64, u64)>,
    /// Clusters the file occupied.
    pub total_units: u64,
    /// Clusters not read: allocated to something else now, or past the
    /// image end.
    pub overwritten_units: u64,
    /// Of the unread clusters, those outside the addressable volume.
    /// Their allocation is unknown, not evidence of another file.
    pub outside_units: u64,
    /// Of those, clusters the volume has but the image ends before.
    pub beyond_image_units: u64,
    /// The extents are known (exFAT NoFatChain), not assumed contiguous.
    pub exact: bool,
    pub first_cluster: u32,
    /// FAT32 alias test of a zeroed high word: `(aliases tried, how many of
    /// them are free and hold the container header)`. Only a single match
    /// decides the location.
    pub alias: Option<(usize, usize)>,
    pub alias_refused: Option<AliasRefusal>,
    /// Other files name the cluster too; this one was written last.
    pub last_of_several: bool,
    /// The run stopped at a cluster allocated now (assumed layout).
    pub stopped_at_allocated: bool,
    /// The run reached the end of the volume or image.
    pub truncated: bool,
    /// First bytes of the first run (at most 512) for header checks.
    pub head: Vec<u8>,
}

impl Layout {
    /// Nothing is read: whose the footage found is cannot be told, or it is
    /// a later file's.
    pub fn unplaced(&self) -> bool {
        matches!(
            self.alias_refused,
            Some(AliasRefusal::Contested | AliasRefusal::Superseded)
        )
    }

    /// The recorded cluster was taken although the high word may be missing.
    pub fn doubtful(&self) -> bool {
        matches!(self.alias, Some((_, 0)))
    }
}

/// A FAT32 / exFAT volume open for reading at `base` bytes into a reader.
pub struct Volume<R> {
    reader: R,
    base: u64,
    /// Bytes of the reader from `base` on.
    len: u64,
    kind: FsKind,
    sector_bytes: u64,
    cluster_bytes: u64,
    fat_offset: u64,
    fat_bytes: u64,
    heap_offset: u64,
    /// Data clusters addressable (cluster `2 .. 2 + cluster_count`), bounded
    /// by the image and the FAT.
    cluster_count: u64,
    /// Data clusters the boot sector states, in the image or not.
    declared_clusters: u64,
    /// Data clusters the image holds, whatever the volume states.
    image_clusters: u64,
    root_cluster: u32,
    /// FAT32, from the last walk: the files whose start cluster is stated in
    /// full, by that cluster (deleted or lost ones).
    stated_starts: BTreeMap<u32, BTreeSet<FileKey>>,
    /// FAT32, from the last walk: the deleted files with a zero high word, by
    /// the low word, with the extensions of their names.
    zeroed_starts: BTreeMap<u32, BTreeMap<FileKey, Vec<String>>>,
    /// One bit per data cluster: allocated now.
    alloc: Vec<u64>,
    limits: Vec<String>,
    fat_cache: Option<(u64, Vec<u8>)>,
}

impl<R> std::fmt::Debug for Volume<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Volume")
            .field("kind", &self.kind)
            .field("base", &self.base)
            .field("cluster_bytes", &self.cluster_bytes)
            .field("cluster_count", &self.cluster_count)
            .field("root_cluster", &self.root_cluster)
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

/// `Volume::open` reports every geometry problem as text.
type Res<T> = Result<T, String>;

/// One directory still to parse: its clusters, folder path, orphan root,
/// depth, and whether a parent is deleted or unreachable.
struct Pending {
    clusters: Vec<u32>,
    folder: String,
    orphan: Option<u32>,
    depth: usize,
    lost: bool,
}

/// The directory walk's state: directories still to parse, the clusters
/// already parsed, and the bounds that bit.
#[derive(Default)]
struct WalkState {
    /// Directories of the live tree; all of them are walked before any of
    /// `lost`, so a deleted entry never claims a live folder's clusters.
    stack: Vec<Pending>,
    /// Directories of deleted, stale or lost entries.
    lost: Vec<Pending>,
    visited: HashSet<u32>,
    /// First clusters of the directories queued or walked (`live_starts`:
    /// of the live tree). Many entries can name one directory, which is
    /// then read and held once.
    starts: HashSet<u32>,
    live_starts: HashSet<u32>,
    parsed_entries: usize,
    depth_limited: bool,
    entry_limited: bool,
}

fn le16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn le64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().expect("8 bytes"))
}

/// Whether `sector` (512+ bytes) is a FAT32 or exFAT boot sector.
pub fn probe(sector: &[u8]) -> Option<FsKind> {
    if sector.len() < 512 || sector[510] != 0x55 || sector[511] != 0xAA {
        return None;
    }
    if &sector[3..11] == b"EXFAT   " && sector[11..64].iter().all(|b| *b == 0) {
        return Some(FsKind::Exfat);
    }
    let bytes_per_sector = le16(sector, 11);
    let sectors_per_cluster = sector[13];
    let reserved = le16(sector, 14);
    let fats = sector[16];
    let root_entries = le16(sector, 17);
    let fat_size_16 = le16(sector, 22);
    let total_32 = le32(sector, 32);
    let fat_size_32 = le32(sector, 36);
    let fat32 = matches!(bytes_per_sector, 512 | 1024 | 2048 | 4096)
        && sectors_per_cluster != 0
        && sectors_per_cluster.is_power_of_two()
        && reserved != 0
        && (1..=4).contains(&fats)
        && root_entries == 0
        && fat_size_16 == 0
        && fat_size_32 != 0
        && total_32 != 0;
    fat32.then_some(FsKind::Fat32)
}

fn read_sector<R: Read + Seek>(reader: &mut R, offset: u64) -> Res<Vec<u8>> {
    reader
        .seek(SeekFrom::Start(offset))
        .map_err(|err| format!("seek to {offset} failed: {err}"))?;
    let mut sector = vec![0u8; TABLE_SECTOR as usize];
    let mut got = 0;
    while got < sector.len() {
        let n = reader
            .read(&mut sector[got..])
            .map_err(|err| format!("read at {offset} failed: {err}"))?;
        if n == 0 {
            break;
        }
        got += n;
    }
    sector.truncate(got);
    Ok(sector)
}

fn mbr_type_label(kind: u8) -> String {
    match kind {
        0x01 | 0x04 | 0x06 | 0x0E => "FAT12/16".to_string(),
        0x0B | 0x0C => "FAT32".to_string(),
        0x07 => "NTFS/exFAT".to_string(),
        0x05 | 0x0F | 0x85 => "extended".to_string(),
        0xEE => "GPT protective".to_string(),
        0xEF => "EFI System".to_string(),
        0x83 => "Linux".to_string(),
        other => format!("0x{other:02X}"),
    }
}

fn gpt_type_label(guid: &[u8]) -> String {
    const BASIC_DATA: [u8; 16] = [
        0xA2, 0xA0, 0xD0, 0xEB, 0xE5, 0xB9, 0x33, 0x44, 0x87, 0xC0, 0x68, 0xB6, 0xB7, 0x26, 0x99,
        0xC7,
    ];
    const EFI_SYSTEM: [u8; 16] = [
        0x28, 0x73, 0x2A, 0xC1, 0x1F, 0xF8, 0xD2, 0x11, 0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E, 0xC9,
        0x3B,
    ];
    const MS_RESERVED: [u8; 16] = [
        0x16, 0xE3, 0xC9, 0xE3, 0x5C, 0x0B, 0xB8, 0x4D, 0x81, 0x7D, 0xF9, 0x2D, 0xF0, 0x02, 0x15,
        0xAE,
    ];
    if guid == BASIC_DATA {
        "Basic data".to_string()
    } else if guid == EFI_SYSTEM {
        "EFI System".to_string()
    } else if guid == MS_RESERVED {
        "Microsoft reserved".to_string()
    } else {
        format!(
            "{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{}",
            le32(guid, 0),
            le16(guid, 4),
            le16(guid, 6),
            guid[8],
            guid[9],
            guid[10..16]
                .iter()
                .map(|b| format!("{b:02X}"))
                .collect::<String>()
        )
    }
}

fn mbr_entries(sector: &[u8]) -> Vec<(u8, u64, u64)> {
    (0..4)
        .filter_map(|slot| {
            let at = 0x1BE + slot * 16;
            let entry = &sector[at..at + 16];
            let kind = entry[4];
            let start = u64::from(le32(entry, 8));
            let sectors = u64::from(le32(entry, 12));
            (matches!(entry[0], 0x00 | 0x80) && kind != 0 && sectors != 0)
                .then_some((kind, start, sectors))
        })
        .collect()
}

/// The partitions of a raw image: GPT (behind a protective MBR), MBR with
/// its logical partitions, or the image itself when sector 0 is already a
/// FAT32 / exFAT boot sector. Sectors are taken as 512 bytes.
pub fn partitions<R: Read + Seek>(reader: &mut R) -> Res<Vec<Partition>> {
    let len = reader
        .seek(SeekFrom::End(0))
        .map_err(|err| format!("failed to size the image: {err}"))?;
    let sector0 = read_sector(reader, 0)?;
    if sector0.len() < 512 {
        return Err(format!(
            "the image is {} bytes: shorter than one sector",
            sector0.len()
        ));
    }
    if let Some(kind) = probe(&sector0) {
        return Ok(vec![Partition {
            start: 0,
            bytes: len,
            table: "none",
            kind: kind.label().to_string(),
        }]);
    }
    if sector0[510] != 0x55 || sector0[511] != 0xAA {
        return Err("no partition table and no FAT32/exFAT boot sector at offset 0".to_string());
    }
    let entries = mbr_entries(&sector0);
    if entries.iter().any(|(kind, ..)| *kind == 0xEE) {
        return gpt_partitions(reader, len);
    }
    if entries.is_empty() {
        return Err("the MBR lists no partition".to_string());
    }
    let mut out = Vec::new();
    for (kind, start, sectors) in entries {
        let Some(bytes) = sectors.checked_mul(TABLE_SECTOR) else {
            continue;
        };
        if matches!(kind, 0x05 | 0x0F | 0x85) {
            out.extend(logical_partitions(reader, start)?);
            continue;
        }
        out.push(Partition {
            start: start.saturating_mul(TABLE_SECTOR),
            bytes,
            table: "mbr",
            kind: mbr_type_label(kind),
        });
    }
    Ok(out)
}

/// Logical partitions of an extended partition starting at sector
/// `extended`: each EBR names one partition (relative to itself) and the
/// next EBR (relative to the extended partition).
fn logical_partitions<R: Read + Seek>(reader: &mut R, extended: u64) -> Res<Vec<Partition>> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut ebr = extended;
    for _ in 0..MAX_EBR_LINKS {
        if !seen.insert(ebr) {
            break;
        }
        let Some(offset) = ebr.checked_mul(TABLE_SECTOR) else {
            break;
        };
        let sector = read_sector(reader, offset)?;
        if sector.len() < 512 || sector[510] != 0x55 || sector[511] != 0xAA {
            break;
        }
        let entries = mbr_entries(&sector);
        let Some((kind, start, sectors)) = entries.first().copied() else {
            break;
        };
        if let (Some(start), Some(bytes)) = (
            ebr.checked_add(start)
                .and_then(|s| s.checked_mul(TABLE_SECTOR)),
            sectors.checked_mul(TABLE_SECTOR),
        ) {
            out.push(Partition {
                start,
                bytes,
                table: "mbr",
                kind: mbr_type_label(kind),
            });
        }
        match entries.get(1) {
            Some((0x05 | 0x0F | 0x85, next, _)) => {
                let Some(next) = extended.checked_add(*next) else {
                    break;
                };
                ebr = next;
            }
            _ => break,
        }
    }
    Ok(out)
}

fn gpt_partitions<R: Read + Seek>(reader: &mut R, len: u64) -> Res<Vec<Partition>> {
    let header = read_sector(reader, TABLE_SECTOR)?;
    if header.len() < 512 || &header[0..8] != b"EFI PART" {
        return Err("protective MBR without a GPT header at sector 1".to_string());
    }
    let entries_lba = le64(&header, 0x48);
    let count = u64::from(le32(&header, 0x50));
    let entry_size = u64::from(le32(&header, 0x54));
    if !(128..=4096).contains(&entry_size) {
        return Err(format!("GPT entry size {entry_size} is out of range"));
    }
    let count = count.min(MAX_GPT_ENTRIES);
    let Some(table_offset) = entries_lba.checked_mul(TABLE_SECTOR) else {
        return Err("GPT entry array offset overflows".to_string());
    };
    let Some(table_bytes) = count.checked_mul(entry_size) else {
        return Err("GPT entry array size overflows".to_string());
    };
    if table_offset
        .checked_add(table_bytes)
        .is_none_or(|end| end > len)
    {
        return Err(format!(
            "GPT entry array ({count} entries at sector {entries_lba}) lies beyond the image"
        ));
    }
    reader
        .seek(SeekFrom::Start(table_offset))
        .map_err(|err| format!("seek to the GPT entries failed: {err}"))?;
    let mut table = vec![0u8; table_bytes as usize];
    reader
        .read_exact(&mut table)
        .map_err(|err| format!("reading the GPT entries failed: {err}"))?;
    let mut out = Vec::new();
    for entry in table.chunks_exact(entry_size as usize) {
        if entry[..16].iter().all(|b| *b == 0) {
            continue;
        }
        let first = le64(entry, 32);
        let last = le64(entry, 40);
        if last < first {
            continue;
        }
        let (Some(start), Some(bytes)) = (
            first.checked_mul(TABLE_SECTOR),
            (last - first)
                .checked_add(1)
                .and_then(|n| n.checked_mul(TABLE_SECTOR)),
        ) else {
            continue;
        };
        out.push(Partition {
            start,
            bytes,
            table: "gpt",
            kind: gpt_type_label(&entry[..16]),
        });
    }
    if out.is_empty() {
        return Err("the GPT lists no partition".to_string());
    }
    Ok(out)
}

/// The FAT32 / exFAT volumes of a raw image with their partition, in table
/// order. Partitions whose first sector is no such boot sector (NTFS, an
/// empty slot) are left out.
pub fn find_volumes<R: Read + Seek>(reader: &mut R) -> Res<Vec<(Partition, FsKind)>> {
    let mut out = Vec::new();
    for partition in partitions(reader)? {
        let sector = read_sector(reader, partition.start)?;
        if let Some(kind) = probe(&sector) {
            out.push((partition, kind));
        }
    }
    Ok(out)
}

/// What one FAT entry says about the next cluster.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Next {
    Cluster(u32),
    End,
    Free,
    Bad,
}

/// The raw fields of one directory entry (FAT32 8.3 + LFN set, or exFAT
/// entry set) before the walk assigns it a folder.
#[derive(Debug, Clone)]
struct RawEntry {
    name: String,
    deleted: bool,
    is_dir: bool,
    /// `.` / `..` — never a candidate.
    dot: bool,
    size: u64,
    valid_data_length: Option<u64>,
    first_cluster: u32,
    hi_word_zero: bool,
    no_fat_chain: bool,
    times: EntryTimes,
    offset: u64,
    checksum_ok: bool,
    stale: bool,
}

/// 8.3 name checksum of the FAT32 specification (`ChkSum`).
fn short_checksum(name: &[u8; 11]) -> u8 {
    name.iter().fold(0u8, |sum, byte| {
        (if sum & 1 != 0 { 0x80u8 } else { 0u8 })
            .wrapping_add(sum >> 1)
            .wrapping_add(*byte)
    })
}

/// exFAT `EntrySetChecksum` over the whole set with the InUse bit forced on
/// (a deleted set keeps the checksum it was given while in use).
fn set_checksum(entries: &[[u8; 32]]) -> u16 {
    let mut sum = 0u16;
    for (index, entry) in entries.iter().enumerate() {
        for (at, byte) in entry.iter().enumerate() {
            if index == 0 && (at == 2 || at == 3) {
                continue;
            }
            let byte = if at == 0 { *byte | 0x80 } else { *byte };
            sum = (if sum & 1 != 0 { 0x8000u16 } else { 0u16 })
                .wrapping_add(sum >> 1)
                .wrapping_add(u16::from(byte));
        }
    }
    sum
}

fn fat_date_time(date: u16, time: u16) -> Option<String> {
    if date == 0 {
        return None;
    }
    let day = date & 0x1F;
    let month = (date >> 5) & 0x0F;
    let year = 1980 + (date >> 9);
    let seconds = (time & 0x1F) * 2;
    let minutes = (time >> 5) & 0x3F;
    let hours = time >> 11;
    ((1..=12).contains(&month)
        && (1..=31).contains(&day)
        && hours < 24
        && minutes < 60
        && seconds < 60)
        .then(|| format!("{year:04}-{month:02}-{day:02} {hours:02}:{minutes:02}:{seconds:02}"))
}

fn exfat_timestamp(stamp: u32, increment: u8, utc_offset: u8) -> Option<String> {
    if stamp == 0 {
        return None;
    }
    let double_seconds = stamp & 0x1F;
    let minutes = (stamp >> 5) & 0x3F;
    let hours = (stamp >> 11) & 0x1F;
    let day = (stamp >> 16) & 0x1F;
    let month = (stamp >> 21) & 0x0F;
    let year = 1980 + (stamp >> 25);
    let seconds = double_seconds * 2 + u32::from(increment.min(199)) / 100;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hours >= 24
        || minutes >= 60
        || seconds >= 60
    {
        return None;
    }
    let mut text = format!("{year:04}-{month:02}-{day:02} {hours:02}:{minutes:02}:{seconds:02}");
    if utc_offset & 0x80 != 0 {
        // Seven-bit two's complement count of 15-minute steps.
        let raw = i32::from(utc_offset & 0x7F);
        let steps = if raw & 0x40 != 0 { raw - 128 } else { raw };
        let minutes = steps * 15;
        let sign = if minutes < 0 { '-' } else { '+' };
        text.push_str(&format!(
            " {sign}{:02}:{:02}",
            minutes.abs() / 60,
            minutes.abs() % 60
        ));
    }
    Some(text)
}

/// Incremental directory-entry parser: fed cluster by cluster so a long
/// name or entry set crossing a cluster boundary still assembles.
struct EntryParser {
    kind: FsKind,
    /// FAT32: LFN entries seen since the last 8.3 entry, physical order.
    lfn: Vec<([u8; 32], u64)>,
    /// exFAT: the open entry set and the offset of its 0x85.
    set: Vec<[u8; 32]>,
    set_offset: u64,
    past_end: bool,
    out: Vec<RawEntry>,
    parsed: usize,
}

impl EntryParser {
    fn new(kind: FsKind) -> Self {
        Self {
            kind,
            lfn: Vec::new(),
            set: Vec::new(),
            set_offset: 0,
            past_end: false,
            out: Vec::new(),
            parsed: 0,
        }
    }

    /// Feeds the bytes of one directory cluster that starts at reader
    /// offset `base`.
    fn feed(&mut self, data: &[u8], base: u64) {
        for (index, chunk) in data.chunks_exact(32).enumerate() {
            let entry: [u8; 32] = chunk.try_into().expect("32 bytes");
            let offset = base.saturating_add(index as u64 * 32);
            self.parsed += 1;
            match self.kind {
                FsKind::Fat32 => self.feed_fat32(entry, offset),
                FsKind::Exfat => self.feed_exfat(entry, offset),
            }
        }
    }

    fn feed_fat32(&mut self, entry: [u8; 32], offset: u64) {
        let first = entry[0];
        if first == 0x00 {
            self.past_end = true;
            self.lfn.clear();
            return;
        }
        let attr = entry[11];
        if attr & 0x3F == 0x0F {
            if self.lfn.len() < MAX_LFN_ENTRIES {
                self.lfn.push((entry, offset));
            } else {
                self.lfn.clear();
            }
            return;
        }
        let lfn = std::mem::take(&mut self.lfn);
        if attr & 0x08 != 0 {
            // Volume label.
            return;
        }
        let deleted = first == 0xE5;
        let mut short: [u8; 11] = entry[0..11].try_into().expect("11 bytes");
        if short[0] == 0x05 {
            short[0] = 0xE5;
        }
        // The checksum covers the first name byte the delete overwrote: a
        // deleted entry is verified by finding the byte that produces the
        // long name's checksum (which also recovers that byte).
        let (checksum_ok, recovered_first) = match lfn.first() {
            Some((lfn_entry, _)) => {
                let wanted = lfn_entry[13];
                if lfn.iter().any(|(e, _)| e[13] != wanted) {
                    (false, None)
                } else if deleted {
                    let mut matches = (0u8..=255).filter(|byte| {
                        let mut trial = short;
                        trial[0] = *byte;
                        short_checksum(&trial) == wanted
                    });
                    let first_match = matches.next();
                    let unique = first_match.is_some() && matches.next().is_none();
                    (first_match.is_some(), first_match.filter(|_| unique))
                } else {
                    (short_checksum(&short) == wanted, None)
                }
            }
            None => (false, None),
        };
        let long_name = checksum_ok.then(|| lfn_name(&lfn, deleted)).flatten();
        let name =
            long_name.unwrap_or_else(|| short_name(&short, entry[12], deleted, recovered_first));
        let dot = !deleted && (short == *b".          " || short == *b"..         ");
        let hi = le16(&entry, 20);
        let lo = le16(&entry, 26);
        let times = EntryTimes {
            created: fat_date_time(le16(&entry, 16), le16(&entry, 14)),
            modified: fat_date_time(le16(&entry, 24), le16(&entry, 22)),
            // FAT32 records the day of the last access only.
            accessed: fat_date_time(le16(&entry, 18), 0).map(|stamp| stamp[..10].to_string()),
        };
        self.out.push(RawEntry {
            name,
            deleted,
            is_dir: attr & 0x10 != 0,
            dot,
            size: u64::from(le32(&entry, 28)),
            valid_data_length: None,
            first_cluster: (u32::from(hi) << 16) | u32::from(lo),
            hi_word_zero: hi == 0,
            no_fat_chain: false,
            times,
            offset,
            checksum_ok,
            stale: self.past_end && !deleted,
        });
    }

    fn feed_exfat(&mut self, entry: [u8; 32], offset: u64) {
        let kind = entry[0];
        if kind == 0x00 {
            self.past_end = true;
            self.set.clear();
            return;
        }
        match kind | 0x80 {
            0x85 => {
                self.set.clear();
                self.set.push(entry);
                self.set_offset = offset;
            }
            0xC0 | 0xC1 if !self.set.is_empty() => {
                self.set.push(entry);
            }
            // Benign secondary entries (e.g. vendor data) follow the file
            // name. They count towards SecondaryCount and the set checksum.
            0xE0..=0xFF if self.set.len() >= 3 => {
                self.set.push(entry);
            }
            _ => {
                self.set.clear();
                return;
            }
        }
        let primary = self.set[0];
        let secondary_count = usize::from(primary[1]);
        if self.set.len() < secondary_count + 1 {
            return;
        }
        let set = std::mem::take(&mut self.set);
        if secondary_count < 2 || set[1][0] | 0x80 != 0xC0 {
            return;
        }
        let checksum_ok = set_checksum(&set) == le16(&primary, 2);
        let in_use = set.iter().all(|e| e[0] & 0x80 != 0);
        let stream = set[1];
        let name_length = usize::from(stream[3]);
        if let Some(extra) = set[2..].iter().position(|e| e[0] & 0x60 == 0x60)
            && (extra != name_length.div_ceil(15)
                || set[2..2 + extra].iter().any(|e| e[0] | 0x80 != 0xC1)
                || set[2 + extra..].iter().any(|e| e[0] & 0x60 != 0x60))
        {
            return;
        }
        let mut units: Vec<u16> = Vec::with_capacity(name_length);
        for name_entry in set[2..].iter().filter(|e| e[0] | 0x80 == 0xC1) {
            for at in (2..32).step_by(2) {
                units.push(le16(name_entry, at));
            }
        }
        units.truncate(name_length);
        let name = String::from_utf16_lossy(&units);
        let attrs = le16(&primary, 4);
        let times = EntryTimes {
            created: exfat_timestamp(le32(&primary, 8), primary[20], primary[22]),
            modified: exfat_timestamp(le32(&primary, 12), primary[21], primary[23]),
            accessed: exfat_timestamp(le32(&primary, 16), 0, primary[24]),
        };
        self.out.push(RawEntry {
            name,
            deleted: !in_use,
            is_dir: attrs & 0x10 != 0,
            dot: false,
            size: le64(&stream, 24),
            valid_data_length: Some(le64(&stream, 8)),
            first_cluster: le32(&stream, 20),
            hi_word_zero: false,
            no_fat_chain: stream[1] & 0x02 != 0,
            times,
            offset: self.set_offset,
            checksum_ok,
            stale: self.past_end && in_use,
        });
    }
}

/// The long name of an LFN set in physical order (last logical part
/// first). Live sets must count down `0x40|n .. 1`; a deleted set's
/// ordinals are gone (`0xE5`), so only the count is checked.
fn lfn_name(lfn: &[([u8; 32], u64)], deleted: bool) -> Option<String> {
    let count = lfn.len();
    if count == 0 || count > MAX_LFN_ENTRIES {
        return None;
    }
    if !deleted {
        for (index, (entry, _)) in lfn.iter().enumerate() {
            let expected = (count - index) as u8;
            let ordinal = entry[0];
            let last = index == 0;
            if ordinal & 0x1F != expected || (ordinal & 0x40 != 0) != last {
                return None;
            }
        }
    }
    let mut units = Vec::with_capacity(count * 13);
    for (entry, _) in lfn.iter().rev() {
        for at in (1..11).step_by(2) {
            units.push(le16(entry, at));
        }
        for at in (14..26).step_by(2) {
            units.push(le16(entry, at));
        }
        for at in (28..32).step_by(2) {
            units.push(le16(entry, at));
        }
    }
    if let Some(end) = units.iter().position(|unit| *unit == 0) {
        units.truncate(end);
    }
    (!units.is_empty()).then(|| String::from_utf16_lossy(&units))
}

/// The 8.3 name; a deleted entry's first byte is the one the LFN checksum
/// recovered, else `_`.
fn short_name(short: &[u8; 11], nt_flags: u8, deleted: bool, recovered: Option<u8>) -> String {
    let mut base: Vec<u8> = short[..8].to_vec();
    if deleted {
        base[0] = recovered
            .filter(|byte| byte.is_ascii_graphic())
            .unwrap_or(b'_');
    }
    let ext: Vec<u8> = short[8..].to_vec();
    let trim = |bytes: &[u8]| -> String {
        let text = String::from_utf8_lossy(bytes);
        text.trim_end_matches([' ', '\0']).to_string()
    };
    let mut base = trim(&base);
    let mut ext = trim(&ext);
    if nt_flags & 0x08 != 0 {
        base = base.to_ascii_lowercase();
    }
    if nt_flags & 0x10 != 0 {
        ext = ext.to_ascii_lowercase();
    }
    if ext.is_empty() {
        base
    } else {
        format!("{base}.{ext}")
    }
}

/// Whether a cluster's bytes look like a directory: FAT32 `.`/`..` at the
/// start, or at least two entries whose long name / entry set checksum
/// verifies.
/// The first cluster of a FAT32 directory: its `.` and `..` entries.
fn opens_fat32_directory(kind: FsKind, data: &[u8]) -> bool {
    kind == FsKind::Fat32
        && data.len() >= 64
        && &data[0..11] == b".          "
        && &data[32..43] == b"..         "
        && data[11] & 0x10 != 0
        && data[43] & 0x10 != 0
}

fn looks_like_directory(kind: FsKind, data: &[u8]) -> bool {
    if opens_fat32_directory(kind, data) {
        return true;
    }
    let mut parser = EntryParser::new(kind);
    parser.feed(data, 0);
    parser.out.iter().filter(|entry| entry.checksum_ok).count() >= 2
}

impl<R: Read + Seek> Volume<R> {
    /// Opens the FAT32 / exFAT volume at byte `base` of `reader` and loads
    /// its allocation state (FAT32: the FAT; exFAT: the allocation bitmap).
    /// Geometry that cannot be read as a volume is an error; geometry the
    /// image cuts short is reported in [`Volume::limits`].
    pub fn open(mut reader: R, base: u64) -> Res<Self> {
        let image_len = reader
            .seek(SeekFrom::End(0))
            .map_err(|err| format!("failed to size the image: {err}"))?;
        if base >= image_len {
            return Err(format!(
                "volume offset {base} lies beyond the image ({image_len} bytes)"
            ));
        }
        let len = image_len - base;
        let boot = read_sector(&mut reader, base)?;
        let kind = probe(&boot)
            .ok_or_else(|| format!("no FAT32 or exFAT boot sector at offset {base}"))?;
        let mut volume = Volume {
            reader,
            base,
            len,
            kind,
            sector_bytes: 0,
            cluster_bytes: 0,
            fat_offset: 0,
            fat_bytes: 0,
            heap_offset: 0,
            cluster_count: 0,
            declared_clusters: 0,
            image_clusters: 0,
            root_cluster: 0,
            stated_starts: BTreeMap::new(),
            zeroed_starts: BTreeMap::new(),
            alloc: Vec::new(),
            limits: Vec::new(),
            fat_cache: None,
        };
        match kind {
            FsKind::Fat32 => volume.open_fat32(&boot)?,
            FsKind::Exfat => volume.open_exfat(&boot)?,
        }
        Ok(volume)
    }

    pub fn reader(&self) -> &R {
        &self.reader
    }

    pub fn reader_mut(&mut self) -> &mut R {
        &mut self.reader
    }

    /// Reader offset of the volume's first byte.
    pub fn base(&self) -> u64 {
        self.base
    }

    pub fn kind(&self) -> FsKind {
        self.kind
    }

    pub fn cluster_bytes(&self) -> u64 {
        self.cluster_bytes
    }

    pub fn sector_bytes(&self) -> u64 {
        self.sector_bytes
    }

    /// Data clusters within the image and the FAT.
    pub fn cluster_count(&self) -> u64 {
        self.cluster_count
    }

    /// Every bound that bit while opening (truncated image, FAT shorter
    /// than the cluster count, cap).
    pub fn limits(&self) -> &[String] {
        &self.limits
    }

    /// Byte offset in the reader of data cluster `cluster`.
    pub fn cluster_offset(&self, cluster: u32) -> Option<u64> {
        let index = u64::from(cluster).checked_sub(2)?;
        if index >= self.cluster_count {
            return None;
        }
        index
            .checked_mul(self.cluster_bytes)?
            .checked_add(self.heap_offset)?
            .checked_add(self.base)
    }

    /// Whether `cluster` is allocated now (`None`: not a data cluster of
    /// the image).
    pub fn is_allocated(&self, cluster: u32) -> Option<bool> {
        let index = u64::from(cluster).checked_sub(2)?;
        if index >= self.cluster_count {
            return None;
        }
        Some(self.alloc[(index / 64) as usize] & (1 << (index % 64)) != 0)
    }

    pub fn free_clusters(&self) -> u64 {
        let allocated: u64 = self
            .alloc
            .iter()
            .map(|word| u64::from(word.count_ones()))
            .sum();
        self.cluster_count - allocated
    }

    fn set_allocated(&mut self, index: u64) {
        self.alloc[(index / 64) as usize] |= 1 << (index % 64);
    }

    /// Bounds the cluster count by the image, the FAT and the cap, noting
    /// each bound that bites.
    fn bound_clusters(&mut self, declared: u64) -> Res<()> {
        if self.heap_offset >= self.len {
            return Err(format!(
                "the data region starts at {} but the image holds {} bytes past the volume start",
                self.heap_offset, self.len
            ));
        }
        let in_image = (self.len - self.heap_offset) / self.cluster_bytes;
        let in_fat = (self.fat_bytes / 4).saturating_sub(2);
        let mut count = declared;
        if in_image < count {
            self.limits.push(format!(
                "the image ends after {in_image} of {count} data clusters: entries past it cannot be read"
            ));
            count = in_image;
        }
        if in_fat < count {
            self.limits.push(format!(
                "the FAT covers {in_fat} of {count} data clusters: the rest are treated as absent"
            ));
            count = in_fat;
        }
        if count > MAX_CLUSTERS {
            self.limits.push(format!(
                "{count} data clusters exceed the reader's cap of {MAX_CLUSTERS}: only the first {MAX_CLUSTERS} are read"
            ));
            count = MAX_CLUSTERS;
        }
        if count == 0 {
            return Err("the volume has no data cluster within the image".to_string());
        }
        self.cluster_count = count;
        self.declared_clusters = declared;
        self.image_clusters = in_image;
        self.alloc = vec![0u64; count.div_ceil(64) as usize];
        if u64::from(self.root_cluster) < 2 || u64::from(self.root_cluster) - 2 >= count {
            return Err(format!(
                "root directory cluster {} is outside the {count} data clusters",
                self.root_cluster
            ));
        }
        Ok(())
    }

    fn open_fat32(&mut self, boot: &[u8]) -> Res<()> {
        let bytes_per_sector = u64::from(le16(boot, 11));
        let sectors_per_cluster = u64::from(boot[13]);
        let reserved = u64::from(le16(boot, 14));
        let fats = u64::from(boot[16]);
        let total_sectors = u64::from(le32(boot, 32));
        let fat_sectors = u64::from(le32(boot, 36));
        let ext_flags = le16(boot, 40);
        self.sector_bytes = bytes_per_sector;
        self.cluster_bytes = bytes_per_sector * sectors_per_cluster;
        self.root_cluster = le32(boot, 44);
        let fat_bytes = fat_sectors
            .checked_mul(bytes_per_sector)
            .ok_or("FAT size overflows")?;
        let active_fat = if ext_flags & 0x80 != 0 {
            u64::from(ext_flags & 0x0F).min(fats - 1)
        } else {
            0
        };
        self.fat_offset = reserved
            .checked_mul(bytes_per_sector)
            .and_then(|r| r.checked_add(active_fat.checked_mul(fat_bytes)?))
            .ok_or("FAT offset overflows")?;
        self.heap_offset = fats
            .checked_mul(fat_bytes)
            .and_then(|f| f.checked_add(reserved.checked_mul(bytes_per_sector)?))
            .ok_or("data region offset overflows")?;
        let volume_bytes = total_sectors
            .checked_mul(bytes_per_sector)
            .ok_or("volume size overflows")?;
        if volume_bytes <= self.heap_offset {
            return Err(format!(
                "reserved sectors and FATs ({} bytes) exceed the volume ({volume_bytes} bytes)",
                self.heap_offset
            ));
        }
        // The FAT itself may lie partly past the image.
        let fat_available = self.len.saturating_sub(self.fat_offset).min(fat_bytes);
        if fat_available < fat_bytes {
            self.limits.push(format!(
                "the image ends inside the FAT ({fat_available} of {fat_bytes} bytes present)"
            ));
        }
        self.fat_bytes = fat_available;
        let declared = (volume_bytes - self.heap_offset) / self.cluster_bytes;
        self.bound_clusters(declared)?;
        // Allocation now: any non-zero FAT entry.
        let entries = self.cluster_count + 2;
        let mut index = 2u64;
        let mut buffer = vec![0u8; (1 << 20).min(entries * 4) as usize];
        while index < entries {
            let take = ((entries - index) * 4).min(buffer.len() as u64) as usize;
            let offset = self.fat_offset + index * 4;
            self.read_into(offset, &mut buffer[..take])?;
            for (slot, entry) in buffer[..take].chunks_exact(4).enumerate() {
                if le32(entry, 0) & 0x0FFF_FFFF != 0 {
                    self.set_allocated(index - 2 + slot as u64);
                }
            }
            index += (take / 4) as u64;
        }
        Ok(())
    }

    fn open_exfat(&mut self, boot: &[u8]) -> Res<()> {
        let sector_shift = u32::from(boot[108]);
        let cluster_shift = u32::from(boot[109]);
        if !(9..=12).contains(&sector_shift) {
            return Err(format!(
                "exFAT BytesPerSectorShift {sector_shift} is outside 9..=12"
            ));
        }
        if sector_shift + cluster_shift > 25 {
            return Err(format!(
                "exFAT SectorsPerClusterShift {cluster_shift} makes clusters larger than 32 MiB"
            ));
        }
        let fats = u64::from(boot[110]);
        if !(1..=2).contains(&fats) {
            return Err(format!("exFAT NumberOfFats {fats} is not 1 or 2"));
        }
        self.sector_bytes = 1 << sector_shift;
        self.cluster_bytes = 1 << (sector_shift + cluster_shift);
        let fat_offset = u64::from(le32(boot, 80));
        let fat_length = u64::from(le32(boot, 84));
        let heap_offset = u64::from(le32(boot, 88));
        let declared = u64::from(le32(boot, 92));
        self.root_cluster = le32(boot, 96);
        let active_fat = u64::from(le16(boot, 106) & 1).min(fats - 1);
        let fat_bytes = fat_length
            .checked_mul(self.sector_bytes)
            .ok_or("FAT size overflows")?;
        self.fat_offset = fat_offset
            .checked_mul(self.sector_bytes)
            .and_then(|f| f.checked_add(active_fat.checked_mul(fat_bytes)?))
            .ok_or("FAT offset overflows")?;
        self.heap_offset = heap_offset
            .checked_mul(self.sector_bytes)
            .ok_or("cluster heap offset overflows")?;
        if fat_bytes == 0 || self.fat_offset >= self.heap_offset {
            return Err(format!(
                "exFAT FAT at {} ({fat_bytes} bytes) does not precede the cluster heap at {}",
                self.fat_offset, self.heap_offset
            ));
        }
        let fat_available = self.len.saturating_sub(self.fat_offset).min(fat_bytes);
        if fat_available < fat_bytes {
            self.limits.push(format!(
                "the image ends inside the FAT ({fat_available} of {fat_bytes} bytes present)"
            ));
        }
        self.fat_bytes = fat_available;
        self.bound_clusters(declared)?;
        // The allocation bitmap: the root directory's 0x81 entry for the
        // active FAT, its clusters chained in the FAT.
        let root = self.root_cluster;
        let root_clusters = self.chain(root, MAX_DIR_CLUSTERS)?;
        let mut bitmap: Option<(u32, u64)> = None;
        for cluster in &root_clusters {
            let data = self.read_cluster(*cluster)?;
            for entry in data.chunks_exact(32) {
                if entry[0] == 0x81 && u64::from(entry[1] & 1) == active_fat {
                    bitmap = Some((le32(entry, 20), le64(entry, 24)));
                    break;
                }
                if entry[0] == 0x00 {
                    break;
                }
            }
            if bitmap.is_some() {
                break;
            }
        }
        let Some((first, length)) = bitmap else {
            return Err(
                "the exFAT root directory has no allocation bitmap entry: allocation state unknown"
                    .to_string(),
            );
        };
        let needed = self.cluster_count.div_ceil(8);
        if length < needed {
            self.limits.push(format!(
                "the allocation bitmap holds {length} bytes for {} clusters: clusters past it count as allocated",
                self.cluster_count
            ));
        }
        let bitmap_bytes = length.min(needed);
        let clusters_needed = bitmap_bytes.div_ceil(self.cluster_bytes);
        let bitmap_clusters = self.chain(first, clusters_needed)?;
        if (bitmap_clusters.len() as u64) < clusters_needed {
            self.limits.push(format!(
                "the allocation bitmap chain ends after {} of {clusters_needed} clusters: clusters past it count as allocated",
                bitmap_clusters.len()
            ));
        }
        // Clusters the bitmap does not cover are allocated (never read as
        // recoverable, never scanned as free).
        let mut covered = 0u64;
        let mut index = 0u64;
        for cluster in bitmap_clusters {
            let data = self.read_cluster(cluster)?;
            for byte in data.iter().take((bitmap_bytes - covered) as usize) {
                for bit in 0..8 {
                    if index >= self.cluster_count {
                        break;
                    }
                    if byte & (1 << bit) != 0 {
                        self.set_allocated(index);
                    }
                    index += 1;
                }
                covered += 1;
            }
        }
        while index < self.cluster_count {
            self.set_allocated(index);
            index += 1;
        }
        Ok(())
    }

    fn read_into(&mut self, offset: u64, buffer: &mut [u8]) -> Res<()> {
        let end = offset
            .checked_add(buffer.len() as u64)
            .ok_or("read offset overflows")?;
        if end > self.len {
            return Err(format!(
                "read of {} bytes at volume offset {offset} reaches past the image end ({})",
                buffer.len(),
                self.len
            ));
        }
        let absolute = self
            .base
            .checked_add(offset)
            .ok_or("read offset overflows")?;
        self.reader
            .seek(SeekFrom::Start(absolute))
            .map_err(|err| format!("seek to {absolute} failed: {err}"))?;
        self.reader
            .read_exact(buffer)
            .map_err(|err| format!("read of {} bytes at {absolute} failed: {err}", buffer.len()))
    }

    /// The bytes of data cluster `cluster`.
    pub fn read_cluster(&mut self, cluster: u32) -> Res<Vec<u8>> {
        let offset = self
            .cluster_offset(cluster)
            .ok_or_else(|| format!("cluster {cluster} is not a data cluster of the image"))?
            - self.base;
        let mut data = vec![0u8; self.cluster_bytes as usize];
        self.read_into(offset, &mut data)?;
        Ok(data)
    }

    /// The FAT entry of `cluster`.
    fn fat_next(&mut self, cluster: u32) -> Res<Next> {
        let at = u64::from(cluster) * 4;
        if at + 4 > self.fat_bytes {
            return Ok(Next::Free);
        }
        const BLOCK: u64 = 64 * 1024;
        let block_start = at / BLOCK * BLOCK;
        let cached = matches!(&self.fat_cache, Some((start, _)) if *start == block_start);
        if !cached {
            let take = BLOCK.min(self.fat_bytes - block_start) as usize;
            let mut block = vec![0u8; take];
            self.read_into(self.fat_offset + block_start, &mut block)?;
            self.fat_cache = Some((block_start, block));
        }
        let block = &self.fat_cache.as_ref().expect("cached").1;
        let raw = le32(block, (at - block_start) as usize);
        let value = match self.kind {
            FsKind::Fat32 => raw & 0x0FFF_FFFF,
            FsKind::Exfat => raw,
        };
        Ok(match (self.kind, value) {
            (_, 0) => Next::Free,
            (FsKind::Fat32, 0x0FFF_FFF7) | (FsKind::Exfat, 0xFFFF_FFF7) => Next::Bad,
            (FsKind::Fat32, v) if v >= 0x0FFF_FFF8 => Next::End,
            (FsKind::Exfat, 0xFFFF_FFFF) => Next::End,
            (_, v) => Next::Cluster(v),
        })
    }

    /// The FAT chain from `first`, at most `max` clusters, stopping at the
    /// end mark, a free/bad/out-of-range entry or a repeat.
    fn chain(&mut self, first: u32, max: u64) -> Res<Vec<u32>> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut cluster = first;
        while (out.len() as u64) < max {
            if self.cluster_offset(cluster).is_none() || !seen.insert(cluster) {
                break;
            }
            out.push(cluster);
            match self.fat_next(cluster)? {
                Next::Cluster(next) => cluster = next,
                _ => break,
            }
        }
        Ok(out)
    }

    /// Consecutive clusters from `first` while they are free and look like
    /// directory clusters: a deleted directory's chain is gone, so this
    /// is how far it can be followed.
    /// Empty when `first` holds something else by now: footage read as
    /// entries names thousands of made-up folders.
    fn free_directory_run(&mut self, first: u32, max: u64) -> Res<Vec<u32>> {
        if self.is_allocated(first) != Some(false) {
            return Ok(Vec::new());
        }
        let data = self.read_cluster(first)?;
        let a_verified_set = || {
            let mut parser = EntryParser::new(self.kind);
            parser.feed(&data, 0);
            self.kind == FsKind::Exfat && parser.out.iter().any(|entry| entry.checksum_ok)
        };
        if !looks_like_directory(self.kind, &data) && !a_verified_set() {
            return Ok(Vec::new());
        }
        let mut out = vec![first];
        let mut cluster = first;
        while (out.len() as u64) < max {
            let Some(next) = cluster.checked_add(1) else {
                break;
            };
            if self.is_allocated(next) != Some(false) {
                break;
            }
            let data = self.read_cluster(next)?;
            // A cluster opening with `.` and `..` starts another (sibling)
            // directory, not more of this one.
            if !looks_like_directory(self.kind, &data) || opens_fat32_directory(self.kind, &data) {
                break;
            }
            out.push(next);
            cluster = next;
        }
        Ok(out)
    }

    /// The clusters of a directory entry's directory.
    fn directory_clusters(&mut self, entry: &RawEntry) -> Res<Vec<u32>> {
        if self.cluster_offset(entry.first_cluster).is_none() {
            return Ok(Vec::new());
        }
        if entry.no_fat_chain {
            let count = entry
                .size
                .div_ceil(self.cluster_bytes)
                .clamp(1, MAX_DIR_CLUSTERS);
            return Ok((0..count)
                .filter_map(|i| entry.first_cluster.checked_add(i as u32))
                .take_while(|c| self.cluster_offset(*c).is_some())
                .collect());
        }
        // An entry behind the end mark is a leftover like a deleted one: a
        // chain at its cluster now is another file's.
        if entry.deleted || entry.stale || self.is_allocated(entry.first_cluster) == Some(false) {
            let max = match self.kind {
                FsKind::Exfat if entry.size > 0 => entry
                    .size
                    .div_ceil(self.cluster_bytes)
                    .min(MAX_DIR_CLUSTERS),
                _ => MAX_DIR_CLUSTERS,
            };
            return self.free_directory_run(entry.first_cluster, max);
        }
        self.chain(entry.first_cluster, MAX_DIR_CLUSTERS)
    }

    /// Parses the directory held in `clusters`.
    /// It stops after about `budget` entries: a corrupt chain can name
    /// gigabytes of "directory".
    fn parse_directory(&mut self, clusters: &[u32], budget: usize) -> Res<(Vec<RawEntry>, usize)> {
        let mut parser = EntryParser::new(self.kind);
        for cluster in clusters {
            let data = self.read_cluster(*cluster)?;
            let base = self.cluster_offset(*cluster).expect("data cluster");
            parser.feed(&data, base);
            if parser.parsed.max(parser.out.len()) >= budget {
                break;
            }
        }
        let parsed = parser.parsed.max(parser.out.len());
        Ok((parser.out, parsed))
    }

    /// Parses every directory on `state.stack` (and the folders they
    /// name) into `scan`.
    fn walk(&mut self, state: &mut WalkState, scan: &mut Scan) -> Res<()> {
        while let Some(Pending {
            clusters,
            folder,
            orphan,
            depth,
            lost,
        }) = state.stack.pop().or_else(|| state.lost.pop())
        {
            if clusters.iter().all(|c| state.visited.contains(c)) {
                continue;
            }
            state.visited.extend(clusters.iter().copied());
            scan.directories += 1;
            let (entries, parsed) =
                self.parse_directory(&clusters, MAX_ENTRIES.saturating_sub(state.parsed_entries))?;
            state.parsed_entries += parsed;
            for entry in entries {
                if entry.dot {
                    continue;
                }
                if entry.is_dir {
                    if depth + 1 > MAX_DEPTH {
                        state.depth_limited = true;
                        continue;
                    }
                    let child_lost = lost || entry.deleted || entry.stale;
                    // A live folder is skipped only for another live entry
                    // of the same folder; a lost one for any.
                    let starts = if child_lost {
                        &state.starts
                    } else {
                        &state.live_starts
                    };
                    if starts.contains(&entry.first_cluster) {
                        continue;
                    }
                    let child = self.directory_clusters(&entry)?;
                    if child.is_empty() || child.iter().any(|c| state.visited.contains(c)) {
                        continue;
                    }
                    state.starts.insert(entry.first_cluster);
                    if !child_lost {
                        state.live_starts.insert(entry.first_cluster);
                    }
                    let path = if folder.is_empty() {
                        entry.name.clone()
                    } else {
                        format!("{folder}/{}", entry.name)
                    };
                    let pending = Pending {
                        clusters: child,
                        folder: path,
                        orphan,
                        depth: depth + 1,
                        lost: child_lost,
                    };
                    if child_lost {
                        state.lost.push(pending);
                    } else {
                        state.stack.push(pending);
                    }
                    continue;
                }
                let live = !(entry.deleted || entry.stale || lost);
                if entry.stale && !entry.checksum_ok {
                    continue;
                }
                let list = if live {
                    &mut scan.live
                } else {
                    &mut scan.entries
                };
                if list.len() >= MAX_ENTRIES {
                    state.entry_limited = true;
                    return Ok(());
                }
                let entry = Entry {
                    name: entry.name,
                    folder: folder.clone(),
                    orphan_cluster: orphan,
                    deleted: entry.deleted,
                    stale: entry.stale,
                    lost_parent: lost,
                    is_dir: false,
                    size: entry.size,
                    valid_data_length: entry.valid_data_length,
                    first_cluster: entry.first_cluster,
                    hi_word_zero: entry.hi_word_zero,
                    no_fat_chain: entry.no_fat_chain,
                    times: entry.times,
                    offset: entry.offset,
                    checksum_ok: entry.checksum_ok,
                };
                // An empty file names cluster 0 without claiming any.
                if self.kind == FsKind::Fat32 && !live && entry.size > 0 {
                    let key = FileKey::of(&entry);
                    if entry.deleted && entry.hi_word_zero {
                        let extension = extension(&entry.name);
                        let known = self
                            .zeroed_starts
                            .entry(entry.first_cluster)
                            .or_default()
                            .entry(key)
                            .or_default();
                        if !known.contains(&extension) {
                            known.push(extension);
                        }
                    } else {
                        self.stated_starts
                            .entry(entry.first_cluster)
                            .or_default()
                            .insert(key);
                    }
                }
                list.push(entry);
            }
            if state.parsed_entries >= MAX_ENTRIES {
                state.entry_limited = true;
                return Ok(());
            }
        }
        Ok(())
    }

    fn walk_tree(&mut self) -> Res<(WalkState, Scan)> {
        let mut scan = Scan::default();
        let mut state = WalkState::default();
        self.stated_starts.clear();
        self.zeroed_starts.clear();
        let root = self.root_cluster;
        let root_clusters = self.chain(root, MAX_DIR_CLUSTERS)?;
        state.starts.insert(root);
        state.live_starts.insert(root);
        state.stack.push(Pending {
            clusters: root_clusters,
            folder: String::new(),
            orphan: None,
            depth: 0,
            lost: false,
        });
        self.walk(&mut state, &mut scan)?;
        Ok((state, scan))
    }

    /// The files the directory tree names, without reading the free space.
    pub fn list(&mut self) -> Res<Scan> {
        let (state, mut scan) = self.walk_tree()?;
        self.note_limits(&state, &mut scan);
        Ok(scan)
    }

    /// Where a live file's bytes are, by its FAT chain (exFAT NoFatChain:
    /// one run), in file order. They sum to less than its size when the
    /// chain ends early or exFAT states that less was written: what lies
    /// behind that is another file's.
    pub fn file_runs(&mut self, entry: &Entry) -> Res<Vec<(u64, u64)>> {
        let size = entry.written_bytes();
        // Bounded by the image before anything is allocated: exFAT sizes are
        // 64-bit, and a damaged one can claim billions of clusters.
        let total = size.div_ceil(self.cluster_bytes).min(self.cluster_count);
        let clusters: Vec<u32> = if entry.no_fat_chain {
            (0..total)
                .map_while(|i| u32::try_from(u64::from(entry.first_cluster) + i).ok())
                .take_while(|cluster| self.cluster_offset(*cluster).is_some())
                .collect()
        } else {
            self.chain(entry.first_cluster, total)?
        };
        let mut runs: Vec<(u64, u64)> = Vec::new();
        let mut left = size;
        for cluster in clusters {
            let Some(offset) = self.cluster_offset(cluster) else {
                break;
            };
            let take = left.min(self.cluster_bytes);
            left -= take;
            match runs.last_mut() {
                Some((start, bytes)) if *start + *bytes == offset => *bytes += take,
                _ => runs.push((offset, take)),
            }
        }
        Ok(runs)
    }

    fn note_limits(&self, state: &WalkState, scan: &mut Scan) {
        if state.depth_limited {
            scan.limits.push(format!(
                "folders nested deeper than {MAX_DEPTH} were not walked"
            ));
        }
        if state.entry_limited {
            scan.limits.push(format!(
                "the scan stopped at {MAX_ENTRIES} directory entries: later folders and free clusters were not examined"
            ));
        }
        scan.limits.extend(self.limits.iter().cloned());
    }

    /// Walks the directory tree from the root (live and deleted folders),
    /// then every free cluster not reached by it for directory remnants
    /// (formatted card, deleted folders whose entries are gone).
    /// `progress(done, total)` counts clusters examined. `free` is handed
    /// the free space in ascending order as `(reader offset, bytes)`.
    pub fn scan(
        &mut self,
        progress: &mut dyn FnMut(u64, u64),
        free: &mut dyn FnMut(u64, &[u8]),
    ) -> Res<Scan> {
        let (mut state, mut scan) = self.walk_tree()?;

        // Free clusters the tree did not reach, in 4 MiB chunks.
        let total = self.cluster_count;
        let mut examined = 0u64;
        progress(0, total);
        let per_chunk = (FREE_CHUNK / self.cluster_bytes).max(1);
        let mut index = 0u64;
        let mut orphan_limited = false;
        while index < total {
            let run_end = (index + per_chunk).min(total);
            let first_free =
                (index..run_end).find(|i| self.is_allocated((*i + 2) as u32) == Some(false));
            let Some(first) = first_free else {
                examined += run_end - index;
                index = run_end;
                progress(examined, total);
                continue;
            };
            let mut count = 0u64;
            while first + count < run_end
                && self.is_allocated((first + count + 2) as u32) == Some(false)
            {
                count += 1;
            }
            examined += first + count - index;
            index = first + count;
            let offset = (first + 2) as u32;
            let bytes = count * self.cluster_bytes;
            let mut data = vec![0u8; bytes as usize];
            let volume_offset = self.cluster_offset(offset).expect("data cluster") - self.base;
            self.read_into(volume_offset, &mut data)?;
            free(volume_offset + self.base, &data);
            for slot in 0..count {
                // Past a limit only `free` still needs the bytes.
                if orphan_limited || state.entry_limited {
                    break;
                }
                let cluster = offset + slot as u32;
                if state.visited.contains(&cluster) {
                    continue;
                }
                let start = (slot * self.cluster_bytes) as usize;
                let end = start + self.cluster_bytes as usize;
                if !looks_like_directory(self.kind, &data[start..end]) {
                    continue;
                }
                if scan.orphan_dirs >= MAX_ORPHAN_DIRS {
                    orphan_limited = true;
                    break;
                }
                scan.orphan_dirs += 1;
                let clusters = self.free_directory_run(cluster, MAX_DIR_CLUSTERS)?;
                state.starts.insert(cluster);
                state.stack.push(Pending {
                    clusters,
                    folder: String::new(),
                    orphan: Some(cluster),
                    depth: 0,
                    lost: true,
                });
                self.walk(&mut state, &mut scan)?;
            }
            progress(examined, total);
        }
        scan.free_clusters = self.free_clusters();
        self.note_limits(&state, &mut scan);
        if orphan_limited {
            scan.limits.push(format!(
                "more than {MAX_ORPHAN_DIRS} directory remnants in free space: the rest were not examined"
            ));
        }
        Ok(scan)
    }

    /// Where `entry`'s bytes are. exFAT NoFatChain extents are exact and
    /// skip clusters allocated now; otherwise one contiguous run from the
    /// first cluster is assumed, stopping at the first cluster allocated
    /// now. A FAT32 deleted entry whose high cluster word was zeroed has
    /// its aliases tried against `header_ok`; the entries of the last walk
    /// can speak against the one found ([`AliasRefusal`]).
    pub fn layout(&mut self, entry: &Entry, header_ok: &HeaderRule<'_>) -> Res<Layout> {
        let mut layout = Layout {
            first_cluster: entry.first_cluster,
            exact: entry.no_fat_chain,
            ..Layout::default()
        };
        // ValidDataLength is a file position, not a count of free bytes.
        // Bound the walk before skipping occupied clusters or probing a header.
        let size = entry.written_bytes();
        let total = size.div_ceil(self.cluster_bytes);
        layout.total_units = total;
        if size < entry.size
            && let Some(start) = self.cluster_offset(entry.first_cluster)
        {
            let heap_end = self.base + self.heap_offset + self.cluster_count * self.cluster_bytes;
            layout.truncated = entry.size > heap_end - start;
        }
        if total == 0 {
            return Ok(layout);
        }
        let mut first = entry.first_cluster;
        if self.kind == FsKind::Fat32
            && entry.deleted
            && entry.hi_word_zero
            && self.cluster_count + 2 > 0x1_0000
        {
            let low = entry.first_cluster & 0xFFFF;
            let aliases: Vec<u32> = (0..MAX_ALIASES as u32)
                .filter_map(|k| k.checked_mul(0x1_0000)?.checked_add(low))
                .filter(|c| self.cluster_offset(*c).is_some())
                .collect();
            // Low words 0 and 1 are not data clusters. The only in-range
            // alias can still be a different location worth checking.
            if aliases.iter().any(|&alias| alias != first) {
                let key = FileKey::of(entry);
                let extensions = self
                    .zeroed_starts
                    .get(&low)
                    .and_then(|files| files.get(&key))
                    .cloned()
                    .unwrap_or_else(|| vec![extension(&entry.name)]);
                let mut matched = Vec::new();
                let mut owned = Vec::new();
                for alias in &aliases {
                    // A cluster in use now starts another, live file.
                    if self.is_allocated(*alias) != Some(false) {
                        continue;
                    }
                    let head = self.read_head(*alias)?;
                    if starts_like(&extensions, &head, header_ok) != Some(true) {
                        continue;
                    }
                    let another = self
                        .stated_starts
                        .get(alias)
                        .is_some_and(|files| files.iter().any(|file| *file != key));
                    if another {
                        owned.push(*alias);
                    } else {
                        matched.push((*alias, head));
                    }
                }
                layout.alias = Some((aliases.len(), matched.len()));
                match &matched[..] {
                    [] if owned.contains(&first) => {
                        layout.alias = Some((aliases.len(), 1));
                        layout.alias_refused = Some(AliasRefusal::Contested);
                    }
                    [] if !owned.is_empty() => {
                        layout.alias_refused = Some(AliasRefusal::Owned);
                    }
                    [] => {}
                    [(only, head)] => match self.last_claimant(low, &key, head, header_ok) {
                        Ok(several) => {
                            first = *only;
                            layout.last_of_several = several;
                        }
                        Err(refusal) => layout.alias_refused = Some(refusal),
                    },
                    _ => layout.alias_refused = Some(AliasRefusal::Contested),
                }
                if layout.unplaced() {
                    return Ok(layout);
                }
            }
        }
        layout.first_cluster = first;
        if self.cluster_offset(first).is_none() {
            layout.overwritten_units = total;
            layout.outside_units = total;
            layout.beyond_image_units = self.beyond_image(first, total);
            layout.truncated = true;
            return Ok(layout);
        }
        let mut remaining = size;
        for index in 0..total {
            let Some(cluster) = u32::try_from(u64::from(first) + index).ok() else {
                layout.truncated = true;
                layout.outside_units = total - index;
                break;
            };
            let Some(offset) = self.cluster_offset(cluster) else {
                layout.truncated = true;
                layout.outside_units = total - index;
                break;
            };
            let take = remaining.min(self.cluster_bytes);
            remaining -= take;
            if self.is_allocated(cluster) == Some(true) {
                if layout.exact {
                    layout.overwritten_units += 1;
                    continue;
                }
                layout.stopped_at_allocated = true;
                break;
            }
            match layout.runs.last_mut() {
                Some((start, bytes)) if *start + *bytes == offset => *bytes += take,
                _ => layout.runs.push((offset, take)),
            }
        }
        let read_units: u64 = layout
            .runs
            .iter()
            .map(|(_, bytes)| bytes.div_ceil(self.cluster_bytes))
            .sum();
        if layout.outside_units > 0 {
            layout.beyond_image_units = self.beyond_image(first, total);
        }
        // Exact extents counted their skipped clusters above; an assumed or
        // cut-short run owes the rest of the file.
        if !layout.exact || layout.truncated {
            layout.overwritten_units = total.saturating_sub(read_units);
        }
        if let Some((offset, bytes)) = layout.runs.first() {
            let take = (*bytes).min(HEAD_BYTES) as usize;
            let mut head = vec![0u8; take];
            self.read_into(offset - self.base, &mut head)?;
            layout.head = head;
        }
        Ok(layout)
    }

    /// Whether `key` was written last of the deleted files that share its low
    /// word and may start with `head`: `Ok(true)` when there are others.
    fn last_claimant(
        &self,
        low: u32,
        key: &FileKey,
        head: &[u8],
        header_ok: &HeaderRule<'_>,
    ) -> Result<bool, AliasRefusal> {
        let mut several = false;
        let mut superseded = false;
        for (other, extensions) in self.zeroed_starts.get(&low).into_iter().flatten() {
            if other == key || starts_like(extensions, head, header_ok) == Some(false) {
                continue;
            }
            several = true;
            match (key.written(), other.written()) {
                // 0 and 1 are no data clusters: a recorder that clears the
                // whole field leaves them on files from anywhere, and the
                // last written need not be the one found.
                (Some(mine), Some(theirs)) if low >= 2 && mine != theirs => {
                    superseded |= mine < theirs;
                }
                _ => return Err(AliasRefusal::Contested),
            }
        }
        if superseded {
            return Err(AliasRefusal::Superseded);
        }
        Ok(several)
    }

    /// Of the `total` clusters from `first`, those of the volume that lie
    /// behind the end of the image.
    fn beyond_image(&self, first: u32, total: u64) -> u64 {
        let first = u64::from(first);
        if first < 2 {
            return 0;
        }
        let end = (first + total).min(self.declared_clusters + 2);
        end.saturating_sub(first.max(self.image_clusters + 2))
    }

    /// The first bytes of `cluster` while no file holds it.
    pub(crate) fn free_head(&mut self, cluster: u32) -> Res<Option<Vec<u8>>> {
        if self.is_allocated(cluster) != Some(false) {
            return Ok(None);
        }
        self.read_head(cluster).map(Some)
    }

    fn read_head(&mut self, cluster: u32) -> Res<Vec<u8>> {
        let offset = self.cluster_offset(cluster).expect("data cluster") - self.base;
        let take = self.cluster_bytes.min(HEAD_BYTES) as usize;
        let mut head = vec![0u8; take];
        self.read_into(offset, &mut head)?;
        Ok(head)
    }

    /// Copies the bytes of `runs` (reader offsets, as [`Layout::runs`]) to
    /// `sink`; returns the bytes written.
    pub fn copy_runs(&mut self, runs: &[(u64, u64)], sink: &mut dyn Write) -> Res<u64> {
        copy_runs(&mut self.reader, runs, sink)
    }
}

/// Copies `runs` of `(reader byte offset, bytes)` from `reader` to `sink`
/// in 1 MiB steps; returns the bytes written.
pub fn copy_runs<R: Read + Seek>(
    reader: &mut R,
    runs: &[(u64, u64)],
    sink: &mut dyn Write,
) -> Res<u64> {
    // No larger than the copy: small reads (a chunk header) are frequent.
    let total: u64 = runs.iter().map(|run| run.1).sum();
    let mut buffer = vec![0u8; total.min(1 << 20) as usize];
    let mut written = 0u64;
    for &(offset, bytes) in runs {
        reader
            .seek(SeekFrom::Start(offset))
            .map_err(|err| format!("seek to {offset} failed: {err}"))?;
        let mut left = bytes;
        while left > 0 {
            let take = left.min(buffer.len() as u64) as usize;
            reader
                .read_exact(&mut buffer[..take])
                .map_err(|err| format!("read of {take} bytes at run {offset} failed: {err}"))?;
            sink.write_all(&buffer[..take])
                .map_err(|err| format!("write failed: {err}"))?;
            left -= take as u64;
            written += take as u64;
        }
    }
    Ok(written)
}

#[cfg(test)]
#[path = "fatfs_tests.rs"]
pub(crate) mod tests;
