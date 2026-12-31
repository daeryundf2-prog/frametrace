//! In-memory FAT32 / exFAT image writers (no real evidence) and the reader
//! tests over them. The writers are also the fixtures of the
//! `recovery_scan` native-backend tests.

use super::*;
use std::collections::BTreeMap;
use std::io::Cursor;

/// 2024-05-01 10:20:30 as FAT date/time words.
const FAT_DATE: u16 = (44 << 9) | (5 << 5) | 1;
const FAT_TIME: u16 = (10 << 11) | (20 << 5) | 15;
/// The same instant as an exFAT timestamp, offset +09:00 (36 steps, valid).
const EXFAT_STAMP: u32 = (44 << 25) | (5 << 21) | (1 << 16) | (10 << 11) | (20 << 5) | 15;
const EXFAT_UTC: u8 = 0x80 | 36;
pub(crate) const FIXTURE_TIME: &str = "2024-05-01 10:20:30";
pub(crate) const FIXTURE_TIME_EXFAT: &str = "2024-05-01 10:20:30 +09:00";

/// Where one file's entries landed in its directory.
#[derive(Debug, Clone)]
pub(crate) struct FileRef {
    pub dir: u32,
    /// Index of the 8.3 / 0x85 entry in the directory's entry list.
    pub index: usize,
    /// FAT32: LFN entries before it; exFAT: secondaries after it.
    pub extra: usize,
    pub first: u32,
    pub clusters: Vec<u32>,
}

/// Deterministic pseudo-random bytes (no real footage).
pub(crate) fn pattern(seed: u32, len: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(2_654_435_761) | 1;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (state >> 24) as u8
        })
        .collect()
}

/// `len` bytes that start like an MP4 (`ftyp`), the rest patterned.
pub(crate) fn mp4_bytes(seed: u32, len: usize) -> Vec<u8> {
    let mut data = pattern(seed, len);
    let head = [
        0, 0, 0, 0x18, b'f', b't', b'y', b'p', b'i', b's', b'o', b'm',
    ];
    for (slot, byte) in head.iter().enumerate().take(len) {
        data[slot] = *byte;
    }
    data
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    format!("{:x}", sha2::Sha256::digest(bytes))
}

fn put16(entry: &mut [u8], at: usize, value: u16) {
    entry[at..at + 2].copy_from_slice(&value.to_le_bytes());
}

fn put32(entry: &mut [u8], at: usize, value: u32) {
    entry[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn put64(entry: &mut [u8], at: usize, value: u64) {
    entry[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

const FAT32_EOF: u32 = 0x0FFF_FFFF;

/// A small FAT32 volume built in memory: 512-byte sectors, one data
/// cluster per `spc` sectors, two FATs, the root directory at cluster 2.
pub(crate) struct Fat32Builder {
    spc: u32,
    clusters: u32,
    reserved: u32,
    fat: Vec<u32>,
    heap: Vec<u8>,
    dirs: BTreeMap<u32, Vec<[u8; 32]>>,
    next: u32,
}

impl Fat32Builder {
    pub(crate) fn new(spc: u32, clusters: u32) -> Self {
        let mut fat = vec![0u32; clusters as usize + 2];
        fat[0] = 0x0FFF_FFF8;
        fat[1] = FAT32_EOF;
        fat[2] = FAT32_EOF;
        let mut dirs = BTreeMap::new();
        dirs.insert(2, Vec::new());
        Self {
            spc,
            clusters,
            reserved: 32,
            fat,
            heap: vec![0u8; (clusters * spc * 512) as usize],
            dirs,
            next: 3,
        }
    }

    pub(crate) fn cluster_bytes(&self) -> usize {
        (self.spc * 512) as usize
    }

    fn fat_sectors(&self) -> u32 {
        ((self.clusters + 2) * 4).div_ceil(512)
    }

    fn alloc(&mut self, count: usize) -> Vec<u32> {
        let first = self.next;
        self.next += count as u32;
        self.place(first, count)
    }

    /// Chains `count` clusters from `first` in the FAT.
    pub(crate) fn place(&mut self, first: u32, count: usize) -> Vec<u32> {
        let clusters: Vec<u32> = (0..count as u32).map(|i| first + i).collect();
        for pair in clusters.windows(2) {
            self.fat[pair[0] as usize] = pair[1];
        }
        if let Some(last) = clusters.last() {
            self.fat[*last as usize] = FAT32_EOF;
        }
        clusters
    }

    /// Skips the allocator ahead so later files land past `cluster`.
    pub(crate) fn skip_to(&mut self, cluster: u32) {
        self.next = self.next.max(cluster);
    }

    fn write_data(&mut self, clusters: &[u32], data: &[u8]) {
        let size = self.cluster_bytes();
        for (slot, cluster) in clusters.iter().enumerate() {
            let start = (*cluster as usize - 2) * size;
            let from = slot * size;
            let to = ((slot + 1) * size).min(data.len());
            if from < to {
                self.heap[start..start + (to - from)].copy_from_slice(&data[from..to]);
            }
        }
    }

    fn short_entry(name: &str, attr: u8, first: u32, size: u32) -> ([u8; 32], [u8; 11]) {
        let (base, ext) = name.rsplit_once('.').unwrap_or((name, ""));
        let mut short = [b' '; 11];
        let base_bytes: Vec<u8> = base
            .bytes()
            .filter(|b| b.is_ascii_alphanumeric() || *b == b'_')
            .map(|b| b.to_ascii_uppercase())
            .take(6)
            .collect();
        short[..base_bytes.len()].copy_from_slice(&base_bytes);
        short[base_bytes.len()] = b'~';
        short[base_bytes.len() + 1] = b'1';
        for (slot, byte) in ext
            .bytes()
            .map(|b| b.to_ascii_uppercase())
            .take(3)
            .enumerate()
        {
            short[8 + slot] = byte;
        }
        let mut entry = [0u8; 32];
        entry[..11].copy_from_slice(&short);
        entry[11] = attr;
        put16(&mut entry, 14, FAT_TIME);
        put16(&mut entry, 16, FAT_DATE);
        put16(&mut entry, 18, FAT_DATE);
        put16(&mut entry, 20, (first >> 16) as u16);
        put16(&mut entry, 22, FAT_TIME);
        put16(&mut entry, 24, FAT_DATE);
        put16(&mut entry, 26, (first & 0xFFFF) as u16);
        put32(&mut entry, 28, size);
        (entry, short)
    }

    fn lfn_entries(name: &str, checksum: u8) -> Vec<[u8; 32]> {
        let mut units: Vec<u16> = name.encode_utf16().collect();
        units.push(0);
        while !units.len().is_multiple_of(13) {
            units.push(0xFFFF);
        }
        let count = units.len() / 13;
        (0..count)
            .rev()
            .map(|i| {
                let mut entry = [0u8; 32];
                entry[0] = (i as u8 + 1) | if i + 1 == count { 0x40 } else { 0 };
                let part = &units[i * 13..i * 13 + 13];
                for (slot, unit) in part[..5].iter().enumerate() {
                    put16(&mut entry, 1 + slot * 2, *unit);
                }
                entry[11] = 0x0F;
                entry[13] = checksum;
                for (slot, unit) in part[5..11].iter().enumerate() {
                    put16(&mut entry, 14 + slot * 2, *unit);
                }
                for (slot, unit) in part[11..13].iter().enumerate() {
                    put16(&mut entry, 28 + slot * 2, *unit);
                }
                entry
            })
            .collect()
    }

    fn add_entry(
        &mut self,
        dir: u32,
        name: &str,
        attr: u8,
        first: u32,
        size: u32,
    ) -> (usize, usize) {
        let (entry, short) = Self::short_entry(name, attr, first, size);
        let lfn = Self::lfn_entries(name, short_checksum(&short));
        let entries = self.dirs.get_mut(&dir).expect("directory exists");
        let extra = lfn.len();
        entries.extend(lfn);
        entries.push(entry);
        (entries.len() - 1, extra)
    }

    /// A live file with a long name in directory `dir`.
    pub(crate) fn add_file(&mut self, dir: u32, name: &str, data: &[u8]) -> FileRef {
        let count = data.len().div_ceil(self.cluster_bytes());
        let clusters = self.alloc(count);
        self.add_file_in(dir, name, data, clusters)
    }

    pub(crate) fn add_file_in(
        &mut self,
        dir: u32,
        name: &str,
        data: &[u8],
        clusters: Vec<u32>,
    ) -> FileRef {
        self.write_data(&clusters, data);
        let first = clusters.first().copied().unwrap_or(0);
        let (index, extra) = self.add_entry(dir, name, 0x20, first, data.len() as u32);
        FileRef {
            dir,
            index,
            extra,
            first,
            clusters,
        }
    }

    /// A subdirectory (one cluster, `.` and `..` entries).
    pub(crate) fn mkdir(&mut self, parent: u32, name: &str) -> (u32, FileRef) {
        let cluster = self.alloc(1)[0];
        let mut dot = [0u8; 32];
        dot[..11].copy_from_slice(b".          ");
        dot[11] = 0x10;
        put16(&mut dot, 26, cluster as u16);
        let mut dotdot = [0u8; 32];
        dotdot[..11].copy_from_slice(b"..         ");
        dotdot[11] = 0x10;
        if parent != 2 {
            put16(&mut dotdot, 26, parent as u16);
        }
        self.dirs.insert(cluster, vec![dot, dotdot]);
        let (index, extra) = self.add_entry(parent, name, 0x10, cluster, 0);
        (
            cluster,
            FileRef {
                dir: parent,
                index,
                extra,
                first: cluster,
                clusters: vec![cluster],
            },
        )
    }

    /// Deletes as a FAT32 driver does: `0xE5` on the entry and its LFN
    /// entries, the chain freed; `zero_hi` also zeroes the high cluster
    /// word (Windows).
    pub(crate) fn delete(&mut self, file: &FileRef, zero_hi: bool) {
        let entries = self.dirs.get_mut(&file.dir).expect("directory exists");
        for entry in &mut entries[file.index - file.extra..=file.index] {
            entry[0] = 0xE5;
        }
        if zero_hi {
            put16(&mut entries[file.index], 20, 0);
        }
        for cluster in &file.clusters {
            self.fat[*cluster as usize] = 0;
        }
    }

    /// Another file took `cluster`: allocated now, content replaced.
    pub(crate) fn overwrite(&mut self, cluster: u32, fill: u8) {
        self.fat[cluster as usize] = FAT32_EOF;
        let size = self.cluster_bytes();
        let start = (cluster as usize - 2) * size;
        self.heap[start..start + size].fill(fill);
    }

    /// Wipes a directory's entries from its cluster list (a re-format:
    /// the root is rewritten empty) without touching the data region of
    /// other clusters.
    pub(crate) fn clear_dir(&mut self, dir: u32) {
        self.dirs.insert(dir, Vec::new());
    }

    pub(crate) fn fat_mut(&mut self) -> &mut Vec<u32> {
        &mut self.fat
    }

    /// Raw entry bytes of `dir`, for tests that corrupt one.
    pub(crate) fn entries_mut(&mut self, dir: u32) -> &mut Vec<[u8; 32]> {
        self.dirs.get_mut(&dir).expect("directory exists")
    }

    pub(crate) fn build(&self) -> Vec<u8> {
        let fat_sectors = self.fat_sectors();
        let total_sectors = self.reserved + 2 * fat_sectors + self.clusters * self.spc;
        let mut image = vec![0u8; total_sectors as usize * 512];
        let boot = &mut image[..512];
        boot[0] = 0xEB;
        boot[1] = 0x58;
        boot[2] = 0x90;
        boot[3..11].copy_from_slice(b"MSWIN4.1");
        put16(boot, 11, 512);
        boot[13] = self.spc as u8;
        put16(boot, 14, self.reserved as u16);
        boot[16] = 2;
        boot[21] = 0xF8;
        put32(boot, 32, total_sectors);
        put32(boot, 36, fat_sectors);
        put32(boot, 44, 2);
        put16(boot, 48, 1);
        put16(boot, 50, 6);
        boot[66] = 0x29;
        boot[71..82].copy_from_slice(b"NO NAME    ");
        boot[82..90].copy_from_slice(b"FAT32   ");
        boot[510] = 0x55;
        boot[511] = 0xAA;
        for copy in 0..2 {
            let start = (self.reserved + copy * fat_sectors) as usize * 512;
            for (slot, entry) in self.fat.iter().enumerate() {
                put32(&mut image[start..], slot * 4, *entry);
            }
        }
        let heap_start = (self.reserved + 2 * fat_sectors) as usize * 512;
        let mut heap = self.heap.clone();
        let size = self.cluster_bytes();
        for (dir, entries) in &self.dirs {
            let bytes: Vec<u8> = entries.iter().flat_map(|e| e.iter().copied()).collect();
            assert!(
                bytes.len() <= size,
                "fixture directory {dir} overflows one cluster"
            );
            let start = (*dir as usize - 2) * size;
            heap[start..start + size].fill(0);
            heap[start..start + bytes.len()].copy_from_slice(&bytes);
        }
        image[heap_start..].copy_from_slice(&heap);
        image
    }
}

/// A small exFAT volume built in memory: 512-byte sectors, 2 KiB clusters,
/// one FAT, the allocation bitmap at cluster 2, the root at cluster 3.
pub(crate) struct ExfatBuilder {
    clusters: u32,
    fat: Vec<u32>,
    bitmap: Vec<u8>,
    heap: Vec<u8>,
    dirs: BTreeMap<u32, Vec<[u8; 32]>>,
    next: u32,
}

const EXFAT_CLUSTER: usize = 2048;
const EXFAT_FAT_SECTOR: u32 = 24;

impl ExfatBuilder {
    pub(crate) fn new(clusters: u32) -> Self {
        let mut fat = vec![0u32; clusters as usize + 2];
        fat[0] = 0xFFFF_FFF8;
        fat[1] = 0xFFFF_FFFF;
        fat[2] = 0xFFFF_FFFF;
        fat[3] = 0xFFFF_FFFF;
        let mut bitmap = vec![0u8; (clusters as usize).div_ceil(8)];
        bitmap[0] |= 0b11;
        let mut builder = Self {
            clusters,
            fat,
            bitmap,
            heap: vec![0u8; clusters as usize * EXFAT_CLUSTER],
            dirs: BTreeMap::new(),
            next: 4,
        };
        let mut bitmap_entry = [0u8; 32];
        bitmap_entry[0] = 0x81;
        put32(&mut bitmap_entry, 20, 2);
        put64(&mut bitmap_entry, 24, builder.bitmap.len() as u64);
        let mut label = [0u8; 32];
        label[0] = 0x83;
        label[1] = 2;
        put16(&mut label, 2, u16::from(b'S'));
        put16(&mut label, 4, u16::from(b'D'));
        builder.dirs.insert(3, vec![bitmap_entry, label]);
        builder
    }

    pub(crate) fn cluster_bytes(&self) -> usize {
        EXFAT_CLUSTER
    }

    fn fat_sectors(&self) -> u32 {
        ((self.clusters + 2) * 4).div_ceil(512)
    }

    fn heap_sector(&self) -> u32 {
        EXFAT_FAT_SECTOR + self.fat_sectors()
    }

    fn set_bit(&mut self, cluster: u32, on: bool) {
        let index = (cluster - 2) as usize;
        if on {
            self.bitmap[index / 8] |= 1 << (index % 8);
        } else {
            self.bitmap[index / 8] &= !(1 << (index % 8));
        }
    }

    fn alloc(&mut self, count: usize, chain: bool) -> Vec<u32> {
        let first = self.next;
        self.next += count as u32;
        let clusters: Vec<u32> = (0..count as u32).map(|i| first + i).collect();
        for cluster in &clusters {
            self.set_bit(*cluster, true);
        }
        if chain {
            for pair in clusters.windows(2) {
                self.fat[pair[0] as usize] = pair[1];
            }
            if let Some(last) = clusters.last() {
                self.fat[*last as usize] = 0xFFFF_FFFF;
            }
        }
        clusters
    }

    fn write_data(&mut self, clusters: &[u32], data: &[u8]) {
        for (slot, cluster) in clusters.iter().enumerate() {
            let start = (*cluster as usize - 2) * EXFAT_CLUSTER;
            let from = slot * EXFAT_CLUSTER;
            let to = ((slot + 1) * EXFAT_CLUSTER).min(data.len());
            if from < to {
                self.heap[start..start + (to - from)].copy_from_slice(&data[from..to]);
            }
        }
    }

    /// The entry set of a file or directory.
    fn entry_set(
        name: &str,
        attrs: u16,
        first: u32,
        size: u64,
        no_fat_chain: bool,
    ) -> Vec<[u8; 32]> {
        let units: Vec<u16> = name.encode_utf16().collect();
        let name_entries = units.len().div_ceil(15).max(1);
        let mut primary = [0u8; 32];
        primary[0] = 0x85;
        primary[1] = (1 + name_entries) as u8;
        put16(&mut primary, 4, attrs);
        put32(&mut primary, 8, EXFAT_STAMP);
        put32(&mut primary, 12, EXFAT_STAMP);
        put32(&mut primary, 16, EXFAT_STAMP);
        primary[22] = EXFAT_UTC;
        primary[23] = EXFAT_UTC;
        primary[24] = EXFAT_UTC;
        let mut stream = [0u8; 32];
        stream[0] = 0xC0;
        stream[1] = 0x01 | if no_fat_chain { 0x02 } else { 0 };
        stream[3] = units.len() as u8;
        put64(&mut stream, 8, size);
        put32(&mut stream, 20, first);
        put64(&mut stream, 24, size);
        let mut set = vec![primary, stream];
        for chunk in units.chunks(15) {
            let mut entry = [0u8; 32];
            entry[0] = 0xC1;
            for (slot, unit) in chunk.iter().enumerate() {
                put16(&mut entry, 2 + slot * 2, *unit);
            }
            set.push(entry);
        }
        if units.is_empty() {
            let mut entry = [0u8; 32];
            entry[0] = 0xC1;
            set.push(entry);
        }
        let checksum = set_checksum(&set);
        put16(&mut set[0], 2, checksum);
        set
    }

    fn add_set(&mut self, dir: u32, set: Vec<[u8; 32]>) -> (usize, usize) {
        let entries = self.dirs.get_mut(&dir).expect("directory exists");
        let index = entries.len();
        let extra = set.len() - 1;
        entries.extend(set);
        (index, extra)
    }

    /// A live file; `no_fat_chain` stores it as one contiguous run without
    /// FAT entries (how a healthy exFAT card stores every unfragmented file).
    pub(crate) fn add_file(
        &mut self,
        dir: u32,
        name: &str,
        data: &[u8],
        no_fat_chain: bool,
    ) -> FileRef {
        let count = data.len().div_ceil(EXFAT_CLUSTER);
        let clusters = self.alloc(count, !no_fat_chain);
        self.write_data(&clusters, data);
        let first = clusters.first().copied().unwrap_or(0);
        let set = Self::entry_set(name, 0x20, first, data.len() as u64, no_fat_chain);
        let (index, extra) = self.add_set(dir, set);
        FileRef {
            dir,
            index,
            extra,
            first,
            clusters,
        }
    }

    pub(crate) fn mkdir(&mut self, parent: u32, name: &str) -> (u32, FileRef) {
        let cluster = self.alloc(1, false)[0];
        self.dirs.insert(cluster, Vec::new());
        let set = Self::entry_set(name, 0x10, cluster, EXFAT_CLUSTER as u64, true);
        let (index, extra) = self.add_set(parent, set);
        (
            cluster,
            FileRef {
                dir: parent,
                index,
                extra,
                first: cluster,
                clusters: vec![cluster],
            },
        )
    }

    /// Deletes as an exFAT driver does: the InUse bit cleared on every
    /// entry of the set, the clusters freed in the bitmap (the FAT is left
    /// alone).
    pub(crate) fn delete(&mut self, file: &FileRef) {
        let entries = self.dirs.get_mut(&file.dir).expect("directory exists");
        for entry in &mut entries[file.index..=file.index + file.extra] {
            entry[0] &= 0x7F;
        }
        for cluster in &file.clusters {
            self.set_bit(*cluster, false);
        }
    }

    pub(crate) fn overwrite(&mut self, cluster: u32, fill: u8) {
        self.set_bit(cluster, true);
        let start = (cluster as usize - 2) * EXFAT_CLUSTER;
        self.heap[start..start + EXFAT_CLUSTER].fill(fill);
    }

    /// Removes a directory's entry set from its parent and frees the
    /// directory cluster (what is left after the parent was rewritten).
    pub(crate) fn orphan(&mut self, dir_ref: &FileRef) {
        let entries = self.dirs.get_mut(&dir_ref.dir).expect("directory exists");
        entries.drain(dir_ref.index..=dir_ref.index + dir_ref.extra);
        self.set_bit(dir_ref.first, false);
    }

    pub(crate) fn fat_mut(&mut self) -> &mut Vec<u32> {
        &mut self.fat
    }

    pub(crate) fn entries_mut(&mut self, dir: u32) -> &mut Vec<[u8; 32]> {
        self.dirs.get_mut(&dir).expect("directory exists")
    }

    /// The next file starts at `cluster` (a later recording in the place of
    /// a deleted one).
    pub(crate) fn rewind_to(&mut self, cluster: u32) {
        self.next = cluster;
    }

    /// Moves a file's modification time `minutes` later (checksum kept valid).
    pub(crate) fn modified_later(&mut self, file: &FileRef, minutes: u32) {
        let entries = self.dirs.get_mut(&file.dir).expect("directory exists");
        let set = &mut entries[file.index..=file.index + file.extra];
        put32(&mut set[0], 12, EXFAT_STAMP + (minutes << 5));
        let checksum = set_checksum(set);
        put16(&mut set[0], 2, checksum);
    }

    pub(crate) fn build(&self) -> Vec<u8> {
        let heap_sector = self.heap_sector();
        let total_sectors = heap_sector + self.clusters * (EXFAT_CLUSTER as u32 / 512);
        let mut image = vec![0u8; total_sectors as usize * 512];
        let boot = &mut image[..512];
        boot[0] = 0xEB;
        boot[1] = 0x76;
        boot[2] = 0x90;
        boot[3..11].copy_from_slice(b"EXFAT   ");
        put64(boot, 72, u64::from(total_sectors));
        put32(boot, 80, EXFAT_FAT_SECTOR);
        put32(boot, 84, self.fat_sectors());
        put32(boot, 88, heap_sector);
        put32(boot, 92, self.clusters);
        put32(boot, 96, 3);
        put32(boot, 100, 0x1234_5678);
        put16(boot, 104, 0x0100);
        boot[108] = 9;
        boot[109] = 2;
        boot[110] = 1;
        boot[112] = 1;
        boot[510] = 0x55;
        boot[511] = 0xAA;
        let fat_start = EXFAT_FAT_SECTOR as usize * 512;
        for (slot, entry) in self.fat.iter().enumerate() {
            put32(&mut image[fat_start..], slot * 4, *entry);
        }
        let heap_start = heap_sector as usize * 512;
        let mut heap = self.heap.clone();
        heap[..self.bitmap.len()].copy_from_slice(&self.bitmap);
        for (dir, entries) in &self.dirs {
            let bytes: Vec<u8> = entries.iter().flat_map(|e| e.iter().copied()).collect();
            assert!(
                bytes.len() <= EXFAT_CLUSTER,
                "fixture directory {dir} overflows one cluster"
            );
            let start = (*dir as usize - 2) * EXFAT_CLUSTER;
            heap[start..start + EXFAT_CLUSTER].fill(0);
            heap[start..start + bytes.len()].copy_from_slice(&bytes);
        }
        image[heap_start..].copy_from_slice(&heap);
        image
    }
}

/// The scenario every fixture carries: a live video, a deleted contiguous
/// video, a deleted video whose first cluster another file took, and a
/// deleted video inside a deleted folder.
pub(crate) struct Scenario {
    pub image: Vec<u8>,
    pub contiguous: Vec<u8>,
    pub reused: Vec<u8>,
    pub nested: Vec<u8>,
    pub cluster_bytes: usize,
}

pub(crate) fn fat32_scenario() -> Scenario {
    let mut fs = Fat32Builder::new(1, 400);
    let live = mp4_bytes(1, 3 * 512 + 100);
    let contiguous = mp4_bytes(2, 5 * 512 + 7);
    let reused = mp4_bytes(3, 4 * 512);
    let nested = mp4_bytes(4, 2 * 512 + 1);
    fs.add_file(2, "LIVE_VIDEO.MP4", &live);
    let deleted = fs.add_file(2, "DELETED_CONTIG.MP4", &contiguous);
    let victim = fs.add_file(2, "REUSED_FIRST.MP4", &reused);
    let (event, event_ref) = fs.mkdir(2, "EVENT");
    let inner = fs.add_file(event, "IN_DELETED_DIR.MP4", &nested);
    fs.add_file(2, "notes.txt", b"not a video");
    fs.delete(&deleted, false);
    fs.delete(&victim, false);
    fs.overwrite(victim.first, 0xAB);
    fs.delete(&inner, false);
    fs.delete(&event_ref, false);
    Scenario {
        cluster_bytes: fs.cluster_bytes(),
        image: fs.build(),
        contiguous,
        reused,
        nested,
    }
}

pub(crate) fn exfat_scenario() -> Scenario {
    let mut fs = ExfatBuilder::new(300);
    let cluster = fs.cluster_bytes();
    let live = mp4_bytes(11, 3 * cluster + 100);
    let contiguous = mp4_bytes(12, 5 * cluster + 7);
    let reused = mp4_bytes(13, 4 * cluster);
    let nested = mp4_bytes(14, 2 * cluster + 1);
    fs.add_file(3, "LIVE_VIDEO.MP4", &live, true);
    let deleted = fs.add_file(3, "DELETED_CONTIG.MP4", &contiguous, true);
    let victim = fs.add_file(3, "REUSED_FIRST.MP4", &reused, true);
    let (event, event_ref) = fs.mkdir(3, "EVENT");
    let inner = fs.add_file(event, "IN_DELETED_DIR.MP4", &nested, true);
    fs.add_file(3, "notes.txt", b"not a video", true);
    fs.delete(&deleted);
    fs.delete(&victim);
    fs.overwrite(victim.first, 0xAB);
    fs.delete(&inner);
    fs.delete(&event_ref);
    Scenario {
        cluster_bytes: cluster,
        image: fs.build(),
        contiguous,
        reused,
        nested,
    }
}

fn open(image: &[u8]) -> Volume<Cursor<Vec<u8>>> {
    Volume::open(Cursor::new(image.to_vec()), 0).expect("volume opens")
}

fn scan_all(volume: &mut Volume<Cursor<Vec<u8>>>) -> Scan {
    volume
        .scan(&mut |_, _| {}, &mut |_, _| {})
        .expect("scan completes")
}

fn by_name<'a>(scan: &'a Scan, name: &str) -> &'a Entry {
    scan.entries
        .iter()
        .find(|entry| entry.name == name)
        .unwrap_or_else(|| panic!("{name} missing from {:?}", scan.entries))
}

fn mp4_header(_extension: &str, head: &[u8]) -> Option<bool> {
    Some(head.len() >= 8 && &head[4..8] == b"ftyp")
}

fn read_out(volume: &mut Volume<Cursor<Vec<u8>>>, layout: &Layout) -> Vec<u8> {
    let mut out = Vec::new();
    volume.copy_runs(&layout.runs, &mut out).expect("copy");
    out
}

fn check_scenario(scenario: &Scenario, kind: FsKind, time: &str) {
    let mut volume = open(&scenario.image);
    assert_eq!(volume.kind(), kind);
    assert_eq!(volume.cluster_bytes() as usize, scenario.cluster_bytes);
    assert!(volume.limits().is_empty(), "{:?}", volume.limits());
    let scan = scan_all(&mut volume);
    assert!(scan.limits.is_empty(), "{:?}", scan.limits);
    assert_eq!(scan.live.len(), 2, "the live video and notes.txt");
    let names: Vec<&str> = scan.entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names.len(), 3, "{names:?}");
    assert!(!names.contains(&"LIVE_VIDEO.MP4"));

    let contiguous = by_name(&scan, "DELETED_CONTIG.MP4");
    assert!(contiguous.deleted && contiguous.folder.is_empty());
    assert_eq!(contiguous.size, scenario.contiguous.len() as u64);
    assert_eq!(contiguous.times.modified.as_deref(), Some(time));
    assert_eq!(contiguous.times.created.as_deref(), Some(time));
    let layout = volume.layout(contiguous, &mp4_header).unwrap();
    assert_eq!(layout.total_units, 6);
    assert_eq!(layout.overwritten_units, 0);
    assert_eq!(layout.exact, kind == FsKind::Exfat);
    assert_eq!(layout.runs.len(), 1);
    assert_eq!(
        sha256_hex(&read_out(&mut volume, &layout)),
        sha256_hex(&scenario.contiguous)
    );
    assert_eq!(&layout.head[4..8], b"ftyp");

    let nested = by_name(&scan, "IN_DELETED_DIR.MP4");
    assert_eq!(nested.folder, "EVENT");
    assert!(nested.deleted && nested.orphan_cluster.is_none());
    let layout = volume.layout(nested, &mp4_header).unwrap();
    assert_eq!(
        sha256_hex(&read_out(&mut volume, &layout)),
        sha256_hex(&scenario.nested)
    );

    let reused = by_name(&scan, "REUSED_FIRST.MP4");
    let layout = volume.layout(reused, &mp4_header).unwrap();
    assert_eq!(layout.total_units, 4);
    assert!(layout.overwritten_units >= 1, "{layout:?}");
    if layout.exact {
        // Known extents: the taken cluster is skipped, the rest read.
        assert_eq!(layout.overwritten_units, 1);
        assert_eq!(
            read_out(&mut volume, &layout),
            scenario.reused[scenario.cluster_bytes..]
        );
    } else {
        // Assumed run: it ends at the taken cluster, which is the first.
        assert!(layout.stopped_at_allocated);
        assert_eq!(layout.overwritten_units, 4);
        assert!(layout.runs.is_empty());
    }
}

#[test]
fn fat32_scenario_lists_and_reads_the_deleted_videos() {
    check_scenario(&fat32_scenario(), FsKind::Fat32, FIXTURE_TIME);
}

#[test]
fn exfat_scenario_lists_and_reads_the_deleted_videos() {
    check_scenario(&exfat_scenario(), FsKind::Exfat, FIXTURE_TIME_EXFAT);
}

#[test]
fn fat32_deleted_entry_recovers_its_first_short_name_byte_from_the_checksum() {
    let mut fs = Fat32Builder::new(1, 64);
    let file = fs.add_file(2, "CLIP.AVI", &pattern(5, 600));
    fs.delete(&file, false);
    // Drop the LFN so only the 8.3 name is left: the first byte is lost.
    let entries = fs.entries_mut(2);
    entries.remove(file.index - 1);
    let bare = fs.build();
    let mut volume = open(&bare);
    let scan = scan_all(&mut volume);
    assert_eq!(scan.entries[0].name, "_LIP~1.AVI");
    assert!(!scan.entries[0].checksum_ok);
    // With the LFN present the long name wins and the checksum verifies
    // even though the 8.3 first byte is 0xE5 now.
    let mut fs = Fat32Builder::new(1, 64);
    let file = fs.add_file(2, "CLIP.AVI", &pattern(5, 600));
    fs.delete(&file, false);
    let mut volume = open(&fs.build());
    let scan = volume.scan(&mut |_, _| {}, &mut |_, _| {}).unwrap();
    assert_eq!(scan.entries[0].name, "CLIP.AVI");
    assert!(scan.entries[0].checksum_ok);
}

#[test]
fn fat32_zeroed_high_word_is_resolved_against_the_container_header() {
    // More than 65 536 clusters, the deleted file past the first 65 536.
    let clusters = 0x1_0000 + 64;
    let mut fs = Fat32Builder::new(1, clusters);
    fs.skip_to(0x1_0000 + 10);
    let video = mp4_bytes(9, 3 * 512);
    let file = fs.add_file(2, "FAR_AWAY.MP4", &video);
    assert_eq!(file.first, 0x1_0000 + 10);
    // Cluster 10 (the alias the zeroed entry names) holds something else.
    fs.place(10, 1);
    fs.fat_mut()[10] = 0;
    fs.delete(&file, true);
    let mut volume = open(&fs.build());
    let scan = scan_all(&mut volume);
    let entry = by_name(&scan, "FAR_AWAY.MP4");
    assert!(entry.hi_word_zero);
    assert_eq!(entry.first_cluster, 10);
    let layout = volume.layout(entry, &mp4_header).unwrap();
    assert_eq!(layout.alias, Some((2, 1)));
    assert_eq!(layout.first_cluster, 0x1_0000 + 10);
    assert_eq!(read_out(&mut volume, &layout), video);
    // No header rule for the extension: the literal cluster is kept and
    // the unresolved alias is reported.
    let layout = volume.layout(entry, &|_, _| None).unwrap();
    assert_eq!(layout.alias, Some((2, 0)));
    assert_eq!(layout.first_cluster, 10);
}

/// One clip on the card and two deleted names, whether the low word is a data
/// cluster (10) or not (0).
#[test]
fn fat32_alias_goes_only_to_the_file_the_entries_allow() {
    for low in [0u32, 10] {
        let start = 0x1_0000 + low;
        let mut fs = Fat32Builder::new(1, 0x1_0000 + 64);
        fs.skip_to(start);
        let video = mp4_bytes(9, 3 * 512);
        let red = fs.add_file(2, "RED.MP4", &video);
        let green = fs.add_file(2, "GREEN.MP4", &pattern(3, 2 * 512));
        assert_eq!(red.first, start);
        fs.delete(&red, false);
        fs.delete(&green, true);
        put16(&mut fs.entries_mut(2)[green.index], 26, low as u16);
        let layouts = |fs: &Fat32Builder| {
            let mut volume = open(&fs.build());
            let scan = scan_all(&mut volume);
            ["RED.MP4", "GREEN.MP4"].map(|name| {
                let layout = volume.layout(by_name(&scan, name), &mp4_header).unwrap();
                let bytes = read_out(&mut volume, &layout);
                (layout, bytes)
            })
        };

        // RED states the clip's cluster in full: it is not GREEN's.
        let [red_found, green_found] = layouts(&fs);
        assert_eq!(green_found.0.alias_refused, Some(AliasRefusal::Owned));
        assert_eq!(green_found.0.first_cluster, low);
        assert!(green_found.0.doubtful());
        assert_eq!(green_found.0.runs.is_empty(), low == 0);
        assert_ne!(green_found.1, video[..2 * 512]);
        assert_eq!(red_found.1, video);

        // Both zeroed with one time: the clip is either's.
        put16(&mut fs.entries_mut(2)[red.index], 20, 0);
        for (layout, bytes) in layouts(&fs) {
            assert_eq!(layout.alias_refused, Some(AliasRefusal::Contested));
            assert!(bytes.is_empty(), "{layout:?}");
        }

        // RED was written a minute later, over GREEN.
        let time = le16(&fs.entries_mut(2)[red.index], 22);
        put16(&mut fs.entries_mut(2)[red.index], 22, time + (1 << 5));
        let [red_found, green_found] = layouts(&fs);
        if low < 2 {
            // The number may have been cleared as a whole: no order helps.
            for (layout, bytes) in [red_found, green_found] {
                assert_eq!(layout.alias_refused, Some(AliasRefusal::Contested));
                assert!(bytes.is_empty(), "{layout:?}");
            }
        } else {
            assert!(red_found.0.last_of_several);
            assert_eq!(red_found.1, video);
            assert_eq!(green_found.0.alias_refused, Some(AliasRefusal::Superseded));
            assert!(green_found.1.is_empty());
        }

        // No time to order them by.
        let date = le16(&fs.entries_mut(2)[green.index], 24);
        put16(&mut fs.entries_mut(2)[green.index], 24, 0);
        for (layout, _) in layouts(&fs) {
            assert_eq!(layout.alias_refused, Some(AliasRefusal::Contested));
        }
        put16(&mut fs.entries_mut(2)[green.index], 24, date);

        // The same size and times: RED under its name before a move.
        put16(&mut fs.entries_mut(2)[green.index], 22, time + (1 << 5));
        put32(&mut fs.entries_mut(2)[green.index], 28, video.len() as u32);
        for (layout, bytes) in layouts(&fs) {
            assert_eq!((layout.alias_refused, layout.first_cluster), (None, start));
            assert!(!layout.last_of_several);
            assert_eq!(bytes, video);
        }

        // An empty file claims no cluster.
        put32(&mut fs.entries_mut(2)[green.index], 28, 0);
        let [red_found, _] = layouts(&fs);
        assert_eq!(red_found.0.alias_refused, None);
        assert_eq!(red_found.1, video);
    }
}

#[test]
fn fat32_deleted_low_words_zero_and_one_can_have_one_real_location() {
    // Keep only the boot sector, FATs, root and two tiny videos on disk.
    // A seek over the gap makes a sparse image on Unix.
    let spc = if cfg!(unix) { 128 } else { 1 };
    let mut fs = Fat32Builder::new(spc, 4);
    let videos = [mp4_bytes(1, 300), mp4_bytes(2, 400)];
    for (i, video) in videos.iter().enumerate() {
        let name = format!("C{i}.MP4");
        let file = fs.add_file(2, &name, video);
        fs.delete(&file, true);
        put16(&mut fs.entries_mut(2)[file.index], 26, i as u16);
    }
    let mut image = fs.build();
    let old_heap = (fs.reserved + 2 * fs.fat_sectors()) as usize * 512;
    fs.clusters = 0x1_0000;
    let heap = fs.reserved + 2 * fs.fat_sectors();
    put32(&mut image, 32, heap + fs.clusters * spc);
    put32(&mut image, 36, fs.fat_sectors());
    let path = std::env::temp_dir().join(format!("ft-low-word-{}.img", std::process::id()));
    let mut file = std::fs::File::create_new(&path).unwrap();
    file.write_all(&image[..fs.reserved as usize * 512])
        .unwrap();
    for copy in 0..2 {
        file.seek(SeekFrom::Start(
            u64::from(fs.reserved + copy * fs.fat_sectors()) * 512,
        ))
        .unwrap();
        file.write_all(&image[fs.reserved as usize * 512..][..512])
            .unwrap();
    }
    let offset = |cluster: u64| u64::from(heap) * 512 + (cluster - 2) * u64::from(spc) * 512;
    file.seek(SeekFrom::Start(offset(2))).unwrap();
    file.write_all(&image[old_heap..][..512]).unwrap();
    for (i, video) in videos.iter().enumerate() {
        file.seek(SeekFrom::Start(offset(0x1_0000 + i as u64)))
            .unwrap();
        file.write_all(video).unwrap();
    }
    file.set_len(offset(0x1_0002)).unwrap();
    drop(file);
    let mut volume = Volume::open(std::fs::File::open(&path).unwrap(), 0).unwrap();
    let scan = volume.list().unwrap();
    let mut results = Vec::new();
    for entry in &scan.entries {
        let layout = volume.layout(entry, &mp4_header).unwrap();
        let mut bytes = Vec::new();
        volume.copy_runs(&layout.runs, &mut bytes).unwrap();
        let unknown = volume.layout(entry, &|_, _| None).unwrap();
        results.push((layout, bytes, unknown));
    }
    drop(volume);
    std::fs::remove_file(path).unwrap();
    assert_eq!(results.len(), 2);
    for (i, (layout, bytes, unknown)) in results.iter().enumerate() {
        assert_eq!(layout.first_cluster, 0x1_0000 + i as u32);
        assert_eq!(layout.alias, Some((1, 1)));
        assert_eq!(
            layout.runs,
            [(offset(0x1_0000 + i as u64), bytes.len() as u64)]
        );
        assert_eq!(bytes, &videos[i]);
        assert!(unknown.runs.is_empty());
    }
}

#[test]
fn fat32_assumed_run_stops_at_the_first_cluster_taken_since() {
    let mut fs = Fat32Builder::new(1, 64);
    let video = mp4_bytes(80, 5 * 512);
    let file = fs.add_file(2, "MID.MP4", &video);
    fs.delete(&file, false);
    fs.overwrite(file.clusters[2], 0xCD);
    let mut volume = open(&fs.build());
    let scan = scan_all(&mut volume);
    let layout = volume
        .layout(by_name(&scan, "MID.MP4"), &mp4_header)
        .unwrap();
    assert!(layout.stopped_at_allocated && !layout.exact);
    assert_eq!((layout.total_units, layout.overwritten_units), (5, 3));
    assert_eq!(read_out(&mut volume, &layout), video[..2 * 512]);
}

#[test]
fn fat32_directory_left_in_free_clusters_is_found_with_its_files() {
    let mut fs = Fat32Builder::new(1, 200);
    let (lost, lost_ref) = fs.mkdir(2, "REC");
    let a = mp4_bytes(21, 1000);
    let b = mp4_bytes(22, 1500);
    fs.add_file(lost, "A.MP4", &a);
    fs.add_file(lost, "B.MP4", &b);
    // A re-format: the root is empty again and every chain is gone.
    fs.clear_dir(2);
    let _ = lost_ref;
    for entry in fs.fat_mut().iter_mut().skip(3) {
        *entry = 0;
    }
    let mut volume = open(&fs.build());
    let scan = scan_all(&mut volume);
    assert_eq!(scan.orphan_dirs, 1);
    assert_eq!(scan.entries.len(), 2, "{:?}", scan.entries);
    let found = by_name(&scan, "B.MP4");
    assert_eq!(found.orphan_cluster, Some(lost));
    assert!(found.folder.is_empty());
    assert!(!found.deleted, "the entry itself was never marked deleted");
    let layout = volume.layout(found, &mp4_header).unwrap();
    assert_eq!(read_out(&mut volume, &layout), b);
}

#[test]
fn exfat_directory_left_in_free_clusters_is_found_with_its_files() {
    let mut fs = ExfatBuilder::new(200);
    let (lost, lost_ref) = fs.mkdir(3, "REC");
    let a = mp4_bytes(31, 3000);
    let b = mp4_bytes(32, 2500);
    let a_ref = fs.add_file(lost, "A.MP4", &a, true);
    fs.add_file(lost, "B.MP4", &b, true);
    fs.orphan(&lost_ref);
    fs.delete(&a_ref);
    let mut volume = open(&fs.build());
    let scan = scan_all(&mut volume);
    assert_eq!(scan.orphan_dirs, 1);
    assert_eq!(scan.entries.len(), 2, "{:?}", scan.entries);
    let found = by_name(&scan, "A.MP4");
    assert_eq!(found.orphan_cluster, Some(lost));
    assert!(found.deleted && found.no_fat_chain);
    let layout = volume.layout(found, &mp4_header).unwrap();
    assert!(layout.exact);
    assert_eq!(read_out(&mut volume, &layout), a);
    let kept = by_name(&scan, "B.MP4");
    assert!(!kept.deleted);
    assert_eq!(kept.times.created.as_deref(), Some(FIXTURE_TIME_EXFAT));
}

#[test]
fn single_entry_free_cluster_is_not_a_directory() {
    // One valid entry in a free cluster is below the two-entry bar.
    let mut fs = Fat32Builder::new(1, 100);
    let (lost, _) = fs.mkdir(2, "ONE");
    fs.add_file(lost, "ONLY.MP4", &pattern(40, 300));
    fs.clear_dir(2);
    let lost_entries = fs.entries_mut(lost);
    lost_entries.drain(0..2);
    for entry in fs.fat_mut().iter_mut().skip(3) {
        *entry = 0;
    }
    let mut volume = open(&fs.build());
    let scan = scan_all(&mut volume);
    assert_eq!(scan.orphan_dirs, 0);
    assert!(scan.entries.is_empty());
}

#[test]
fn cyclic_fat_chains_terminate() {
    let mut fs = Fat32Builder::new(1, 64);
    let (sub, _) = fs.mkdir(2, "LOOP");
    let file = fs.add_file(sub, "V.MP4", &mp4_bytes(50, 1200));
    // The folder's chain and the root's chain loop back on themselves.
    fs.fat_mut()[sub as usize] = 2;
    fs.fat_mut()[2] = sub;
    let _ = file;
    let mut volume = open(&fs.build());
    let scan = volume.scan(&mut |_, _| {}, &mut |_, _| {}).unwrap();
    assert_eq!(scan.directories, 1, "root and LOOP share one looped chain");
    // The loop puts LOOP's entries after the root's end marker: V.MP4 is
    // reported once, as a stale entry, and the walk ends.
    assert!(scan.live.is_empty());
    assert_eq!(scan.entries.len(), 1);
    assert!(scan.entries[0].stale && scan.entries[0].name == "V.MP4");
    // exFAT: a deleted directory chained onto itself.
    let mut fs = ExfatBuilder::new(64);
    let (sub, sub_ref) = fs.mkdir(3, "LOOP");
    fs.add_file(sub, "V.MP4", &mp4_bytes(51, 5000), false);
    fs.fat_mut()[sub as usize] = sub;
    fs.fat_mut()[3] = 3;
    fs.delete(&sub_ref);
    let mut volume = open(&fs.build());
    let scan = volume.scan(&mut |_, _| {}, &mut |_, _| {}).unwrap();
    // V.MP4 is still marked in use, but its folder is deleted: reported
    // once as lost, never as live.
    assert_eq!(scan.entries.len(), 1);
    assert!(scan.entries[0].lost_parent && !scan.entries[0].deleted);
    assert_eq!(scan.entries[0].folder, "LOOP");
    assert!(scan.live.is_empty());
}

#[test]
fn absurd_sizes_are_bounded_and_reported() {
    let mut fs = Fat32Builder::new(1, 64);
    let file = fs.add_file(2, "HUGE.MP4", &mp4_bytes(60, 512));
    fs.delete(&file, false);
    let entries = fs.entries_mut(2);
    put32(&mut entries[file.index], 28, u32::MAX);
    let mut volume = open(&fs.build());
    let scan = scan_all(&mut volume);
    let entry = by_name(&scan, "HUGE.MP4");
    assert_eq!(entry.size, u64::from(u32::MAX));
    let layout = volume.layout(entry, &mp4_header).unwrap();
    assert!(layout.truncated);
    assert_eq!(layout.total_units, u64::from(u32::MAX).div_ceil(512));
    let readable: u64 = layout.runs.iter().map(|(_, bytes)| bytes).sum();
    assert!(readable <= 64 * 512);
    assert_eq!(
        layout.overwritten_units + readable.div_ceil(512),
        layout.total_units
    );

    let mut fs = ExfatBuilder::new(64);
    let file = fs.add_file(3, "HUGE.MP4", &mp4_bytes(61, 100), true);
    fs.delete(&file);
    let entries = fs.entries_mut(3);
    put64(&mut entries[file.index + 1], 24, u64::MAX);
    let mut volume = open(&fs.build());
    let scan = scan_all(&mut volume);
    let entry = by_name(&scan, "HUGE.MP4");
    let layout = volume.layout(entry, &mp4_header).unwrap();
    assert!(layout.truncated && layout.exact);
    let readable: u64 = layout.runs.iter().map(|(_, bytes)| bytes).sum();
    assert!(readable <= 64 * 2048);
}

#[test]
fn truncated_image_opens_with_a_limit_and_reads_what_is_there() {
    let scenario = fat32_scenario();
    let full = scenario.image.len();
    let cut = scenario.image[..full / 2].to_vec();
    let mut volume = Volume::open(Cursor::new(cut), 0).unwrap();
    assert!(
        volume
            .limits()
            .iter()
            .any(|limit| limit.contains("the image ends after")),
        "{:?}",
        volume.limits()
    );
    assert!(volume.cluster_count() < 400);
    let scan = volume.scan(&mut |_, _| {}, &mut |_, _| {}).unwrap();
    assert!(
        scan.limits
            .iter()
            .any(|l| l.contains("the image ends after")),
        "{:?}",
        scan.limits
    );
    assert_eq!(scan.entries.len(), 3);
    // An image cut inside the FAT, one cut inside the first data cluster,
    // and one shorter than the boot sector.
    let fat_cut = scenario.image[..36 * 512].to_vec();
    let err = Volume::open(Cursor::new(fat_cut), 0).unwrap_err();
    assert!(err.contains("the data region starts at"), "{err}");
    let heap_cut = scenario.image[..40 * 512 + 100].to_vec();
    let err = Volume::open(Cursor::new(heap_cut), 0).unwrap_err();
    assert!(err.contains("no data cluster"), "{err}");
    let err = Volume::open(Cursor::new(vec![0u8; 100]), 0).unwrap_err();
    assert!(err.contains("no FAT32 or exFAT boot sector"), "{err}");
    let err = Volume::open(Cursor::new(scenario.image.clone()), full as u64 + 5).unwrap_err();
    assert!(err.contains("beyond the image"), "{err}");
}

#[test]
fn zero_cluster_size_and_bad_geometry_are_refused() {
    let mut image = fat32_scenario().image;
    image[13] = 0;
    let err = Volume::open(Cursor::new(image.clone()), 0).unwrap_err();
    assert!(err.contains("no FAT32 or exFAT boot sector"), "{err}");
    image[13] = 3;
    assert!(Volume::open(Cursor::new(image.clone()), 0).is_err());
    image[13] = 1;
    put16(&mut image, 11, 0);
    assert!(Volume::open(Cursor::new(image.clone()), 0).is_err());
    put16(&mut image, 11, 512);
    put32(&mut image, 44, 0);
    let err = Volume::open(Cursor::new(image.clone()), 0).unwrap_err();
    assert!(err.contains("root directory cluster"), "{err}");
    put32(&mut image, 44, 2);
    put32(&mut image, 36, u32::MAX);
    assert!(Volume::open(Cursor::new(image), 0).is_err());

    let mut image = exfat_scenario().image;
    image[108] = 0;
    let err = Volume::open(Cursor::new(image.clone()), 0).unwrap_err();
    assert!(err.contains("BytesPerSectorShift"), "{err}");
    image[108] = 9;
    image[109] = 20;
    let err = Volume::open(Cursor::new(image.clone()), 0).unwrap_err();
    assert!(err.contains("32 MiB"), "{err}");
    image[109] = 2;
    put32(&mut image, 92, u32::MAX);
    let volume = Volume::open(Cursor::new(image.clone()), 0).unwrap();
    assert!(
        volume
            .limits()
            .iter()
            .any(|l| l.contains("the image ends after")),
        "{:?}",
        volume.limits()
    );
    put32(&mut image, 92, 300);
    put32(&mut image, 96, 0x7FFF_FFFF);
    let err = Volume::open(Cursor::new(image), 0).unwrap_err();
    assert!(err.contains("root directory cluster"), "{err}");
}

#[test]
fn exfat_without_a_bitmap_entry_is_refused() {
    let mut fs = ExfatBuilder::new(64);
    fs.entries_mut(3).remove(0);
    let err = Volume::open(Cursor::new(fs.build()), 0).unwrap_err();
    assert!(err.contains("allocation bitmap"), "{err}");
}

#[test]
fn exfat_vendor_entries_do_not_hide_the_video_or_its_neighbors() {
    let mut fs = ExfatBuilder::new(64);
    let data = mp4_bytes(77, 3000);
    for (name, extra, deleted) in [
        ("FIRST.MP4", None, false),
        ("LONG_RECORDING_NAME.MP4", Some(0xE0), false),
        ("DELETED.MP4", Some(0xE1), true),
        ("CRITICAL.MP4", Some(0xC2), false),
        ("LAST.MP4", None, false),
    ] {
        let mut file = fs.add_file(3, name, &data, true);
        if let Some(kind) = extra {
            let mut vendor = [0u8; 32];
            vendor[0] = kind;
            vendor[1] = u8::from(kind == 0xE1);
            vendor[2..18].fill(0x42);
            fs.entries_mut(3).push(vendor);
            fs.entries_mut(3)[file.index][1] += 1;
            file.extra += 1;
            fs.modified_later(&file, 0);
        }
        if deleted {
            fs.delete(&file);
        }
    }
    let mut volume = open(&fs.build());
    let scan = volume.list().unwrap();
    let names = |files: &[Entry]| files.iter().map(|f| f.name.clone()).collect::<Vec<_>>();
    let live = names(&scan.live);
    let deleted = names(&scan.entries);
    println!("live={live:?} deleted={deleted:?}");
    assert_eq!(live, ["FIRST.MP4", "LONG_RECORDING_NAME.MP4", "LAST.MP4"]);
    assert_eq!(deleted, ["DELETED.MP4"]);
    assert!(scan.live.iter().chain(&scan.entries).all(|f| f.checksum_ok));
    let runs = volume.file_runs(&scan.live[1]).unwrap();
    let mut bytes = Vec::new();
    volume.copy_runs(&runs, &mut bytes).unwrap();
    assert_eq!(bytes, data);
    let layout = volume.layout(&scan.entries[0], &mp4_header).unwrap();
    assert_eq!(read_out(&mut volume, &layout), data);
}

#[test]
fn exfat_set_checksum_failure_drops_the_entry() {
    let mut fs = ExfatBuilder::new(64);
    let file = fs.add_file(3, "GOOD.MP4", &mp4_bytes(70, 100), true);
    let bad = fs.add_file(3, "BAD.MP4", &mp4_bytes(71, 100), true);
    fs.delete(&file);
    fs.delete(&bad);
    let entries = fs.entries_mut(3);
    put16(&mut entries[bad.index], 2, 0xBEEF);
    let mut volume = open(&fs.build());
    let scan = scan_all(&mut volume);
    assert!(by_name(&scan, "GOOD.MP4").checksum_ok);
    assert!(!by_name(&scan, "BAD.MP4").checksum_ok);
}

#[test]
fn partition_tables_locate_the_volume() {
    let volume = fat32_scenario().image;
    // Bare volume.
    let found = find_volumes(&mut Cursor::new(volume.clone())).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!((found[0].0.start, found[0].0.table), (0, "none"));
    // MBR: one FAT32 partition at sector 2048.
    let mut mbr = vec![0u8; 2048 * 512];
    mbr[0x1BE] = 0x80;
    mbr[0x1BE + 4] = 0x0C;
    put32(&mut mbr, 0x1BE + 8, 2048);
    put32(&mut mbr, 0x1BE + 12, (volume.len() / 512) as u32);
    mbr[510] = 0x55;
    mbr[511] = 0xAA;
    mbr.extend_from_slice(&volume);
    let found = find_volumes(&mut Cursor::new(mbr.clone())).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].0.start, 2048 * 512);
    assert_eq!(found[0].0.table, "mbr");
    assert_eq!(found[0].1, FsKind::Fat32);
    let mut opened = Volume::open(Cursor::new(mbr), 2048 * 512).unwrap();
    assert_eq!(
        opened
            .scan(&mut |_, _| {}, &mut |_, _| {})
            .unwrap()
            .entries
            .len(),
        3
    );
    // GPT: protective MBR, header at LBA 1, entries at LBA 2, data at 2048.
    let mut gpt = vec![0u8; 2048 * 512];
    gpt[0x1BE + 4] = 0xEE;
    put32(&mut gpt, 0x1BE + 8, 1);
    put32(&mut gpt, 0x1BE + 12, 0xFFFF_FFFF);
    gpt[510] = 0x55;
    gpt[511] = 0xAA;
    gpt[512..520].copy_from_slice(b"EFI PART");
    put64(&mut gpt, 512 + 0x48, 2);
    put32(&mut gpt, 512 + 0x50, 128);
    put32(&mut gpt, 512 + 0x54, 128);
    let entry = 2 * 512;
    gpt[entry..entry + 16].copy_from_slice(&[
        0xA2, 0xA0, 0xD0, 0xEB, 0xE5, 0xB9, 0x33, 0x44, 0x87, 0xC0, 0x68, 0xB6, 0xB7, 0x26, 0x99,
        0xC7,
    ]);
    gpt[entry + 16] = 1;
    put64(&mut gpt, entry + 32, 2048);
    put64(&mut gpt, entry + 40, 2048 + volume.len() as u64 / 512 - 1);
    gpt.extend_from_slice(&volume);
    let found = find_volumes(&mut Cursor::new(gpt)).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].0.table, "gpt");
    assert_eq!(found[0].0.kind, "Basic data");
    assert_eq!(found[0].0.start, 2048 * 512);
    // Nothing recognisable.
    let err = partitions(&mut Cursor::new(vec![0u8; 4096])).unwrap_err();
    assert!(err.contains("no partition table"), "{err}");
    let err = partitions(&mut Cursor::new(vec![0u8; 100])).unwrap_err();
    assert!(err.contains("shorter than one sector"), "{err}");
}

#[test]
fn checksums_match_the_specification_examples() {
    // FAT32 spec: the checksum of "FOO     TXT" style names is a rotate-add.
    assert_eq!(short_checksum(b"FILE1   TXT"), {
        let mut sum = 0u8;
        for byte in b"FILE1   TXT" {
            sum = (if sum & 1 != 0 { 0x80u8 } else { 0u8 })
                .wrapping_add(sum >> 1)
                .wrapping_add(*byte);
        }
        sum
    });
    // exFAT: bytes 2-3 of the primary are skipped, so changing them does
    // not change the checksum; changing any other byte does.
    let set = ExfatBuilder::entry_set("X.MP4", 0x20, 5, 10, true);
    let base = set_checksum(&set);
    let mut other = set.clone();
    put16(&mut other[0], 2, 0xFFFF);
    assert_eq!(set_checksum(&other), base);
    other[1][20] ^= 1;
    assert_ne!(set_checksum(&other), base);
    // A deleted set (InUse cleared) keeps its checksum.
    let mut deleted = set.clone();
    for entry in &mut deleted {
        entry[0] &= 0x7F;
    }
    assert_eq!(set_checksum(&deleted), base);
}

#[test]
fn times_are_decoded_as_stated() {
    assert_eq!(
        fat_date_time(FAT_DATE, FAT_TIME).as_deref(),
        Some(FIXTURE_TIME)
    );
    assert_eq!(fat_date_time(0, FAT_TIME), None);
    assert_eq!(fat_date_time((44 << 9) | (13 << 5) | 1, 0), None);
    assert_eq!(
        exfat_timestamp(EXFAT_STAMP, 0, EXFAT_UTC).as_deref(),
        Some(FIXTURE_TIME_EXFAT)
    );
    assert_eq!(
        exfat_timestamp(EXFAT_STAMP, 150, 0x00).as_deref(),
        Some("2024-05-01 10:20:31")
    );
    // -05:00 = -20 steps = 0x6C in seven-bit two's complement.
    assert_eq!(
        exfat_timestamp(EXFAT_STAMP, 0, 0x80 | 0x6C).as_deref(),
        Some("2024-05-01 10:20:30 -05:00")
    );
}

/// A deleted folder whose cluster a recording took over: its bytes are not
/// read as entries (they named folders into more footage, and so on).
#[test]
fn a_deleted_folder_overwritten_by_footage_names_nothing() {
    let mut fat = Fat32Builder::new(8, 70_000);
    let (folder, gone) = fat.mkdir(2, "OLD");
    let inside = fat.add_file(folder, "REC001.MP4", &mp4_bytes(1, 9_000));
    fat.delete(&inside, false);
    fat.delete(&gone, false);
    let scan = |image: Vec<u8>| {
        let mut volume = Volume::open(Cursor::new(image), 0).unwrap();
        volume.scan(&mut |_, _| {}, &mut |_, _| {}).unwrap()
    };
    assert_eq!(scan(fat.build()).entries.len(), 1);
    fat.overwrite(folder, 0x41);
    let scan = scan(fat.build());
    assert!(scan.entries.is_empty(), "{:?}", scan.entries);
}

/// A live exFAT NoFatChain entry with a damaged 64-bit size: the runs stop
/// at the image, and nothing is allocated for clusters the image does not
/// have (2^37 bytes took seconds and hundreds of MB; u64::MAX, 16 GiB).
#[test]
fn a_live_exfat_size_past_the_image_reads_only_the_image() {
    for size in [1u64 << 37, u64::MAX] {
        let mut fs = ExfatBuilder::new(64);
        let file = fs.add_file(3, "BIG.MP4", &mp4_bytes(7, 100), true);
        let stream = &mut fs.entries_mut(3)[file.index + 1];
        put64(stream, 8, size);
        put64(stream, 24, size);
        let mut volume = Volume::open(Cursor::new(fs.build()), 0).unwrap();
        let big = volume
            .list()
            .unwrap()
            .live
            .into_iter()
            .find(|e| e.name == "BIG.MP4")
            .unwrap();
        let started = std::time::Instant::now();
        let runs = volume.file_runs(&big).unwrap();
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "size {size}: {:?}",
            started.elapsed()
        );
        let read: u64 = runs.iter().map(|run| run.1).sum();
        assert!(
            read <= volume.cluster_count() * volume.cluster_bytes(),
            "size {size}: {read}"
        );
        assert_eq!(
            runs.first().map(|run| run.0),
            volume.cluster_offset(file.first)
        );
    }
}

/// Counts the bytes a volume reads.
struct Counting {
    inner: Cursor<Vec<u8>>,
    read: std::rc::Rc<std::cell::Cell<u64>>,
}

impl Read for Counting {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read.set(self.read.get() + n as u64);
        Ok(n)
    }
}

impl Seek for Counting {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(to)
    }
}

/// `n` deleted folder entries in the root that all name one free run of
/// `m` folder-looking clusters (512-byte clusters).
fn fat32_fanout(n: usize, m: u32) -> Vec<u8> {
    let root_clusters = (n as u32 * 32).div_ceil(512).max(1);
    let x = 2 + root_clusters + 1;
    let clusters = x + m + 8;
    let reserved = 32u32;
    let fat_sectors = ((clusters + 2) * 4).div_ceil(512);
    let total = reserved + fat_sectors + clusters;
    let mut img = vec![0u8; total as usize * 512];
    {
        let b = &mut img[..512];
        b[..3].copy_from_slice(&[0xEB, 0x58, 0x90]);
        b[3..11].copy_from_slice(b"MSWIN4.1");
        put16(b, 11, 512);
        b[13] = 1;
        put16(b, 14, reserved as u16);
        b[16] = 1;
        b[21] = 0xF8;
        put32(b, 32, total);
        put32(b, 36, fat_sectors);
        put32(b, 44, 2);
        b[82..90].copy_from_slice(b"FAT32   ");
        b[510] = 0x55;
        b[511] = 0xAA;
    }
    let fat = reserved as usize * 512;
    let mut set_fat = |c: u32, v: u32| put32(&mut img, fat + c as usize * 4, v);
    set_fat(0, 0x0FFF_FFF8);
    set_fat(1, 0x0FFF_FFFF);
    for c in 2..2 + root_clusters {
        set_fat(
            c,
            if c + 1 == 2 + root_clusters {
                0x0FFF_FFFF
            } else {
                c + 1
            },
        );
    }
    let heap = (reserved + fat_sectors) as usize * 512;
    let at = |c: u32| heap + (c as usize - 2) * 512;
    for i in 0..n {
        let entry = &mut img[at(2) + i * 32..at(2) + i * 32 + 32];
        entry[0] = 0xE5;
        entry[1..11].copy_from_slice(b"IR        ");
        entry[11] = 0x10;
        put16(entry, 20, (x >> 16) as u16);
        put16(entry, 26, (x & 0xFFFF) as u16);
    }
    for c in x..x + m {
        let off = at(c);
        img[off..off + 11].copy_from_slice(b".          ");
        img[off + 11] = 0x10;
        img[off + 32..off + 43].copy_from_slice(b"..         ");
        img[off + 43] = 0x10;
    }
    img
}

/// Many deleted entries naming one deleted folder: it is read once, not
/// once per entry (each re-read up to 65 536 clusters and held them).
#[test]
fn many_deleted_entries_naming_one_folder_read_it_once() {
    let (n, m) = (64, 1024);
    let read = std::rc::Rc::new(std::cell::Cell::new(0));
    let reader = Counting {
        inner: Cursor::new(fat32_fanout(n, m)),
        read: read.clone(),
    };
    let mut volume = Volume::open(reader, 0).unwrap();
    let opened = read.get();
    let scan = volume.list().unwrap();
    let walked = read.get() - opened;
    // The run itself, twice at most (looked at, then parsed), plus the root.
    assert!(
        walked <= 3 * u64::from(m) * 512,
        "{walked} bytes read for {n} entries"
    );
    assert!(scan.directories <= 2, "{}", scan.directories);
}

/// FAT32 keeps the day of the last access, no time of day.
#[test]
fn a_fat32_access_date_carries_no_time() {
    let mut volume = open(&fat32_scenario().image);
    let scan = volume.list().unwrap();
    let file = scan.live.first().expect("a live file");
    assert_eq!(file.times.accessed.as_deref(), Some(&FIXTURE_TIME[..10]));
    assert_eq!(file.times.modified.as_deref(), Some(FIXTURE_TIME));
}

/// A live folder that took a deleted folder's cluster, its entry set after
/// the deleted one (a longer name needs new slots): its files stay live,
/// under its own name. The deleted entry never shadows it.
#[test]
fn live_folder_reusing_a_deleted_folders_cluster_stays_live() {
    let mut fs = ExfatBuilder::new(64);
    let (old, old_ref) = fs.mkdir(3, "OLD");
    let gone = fs.add_file(old, "GONE.MP4", &mp4_bytes(51, 3000), true);
    fs.delete(&gone);
    fs.delete(&old_ref);
    fs.rewind_to(old);
    let (live, _) = fs.mkdir(3, "LIVE");
    assert_eq!(live, old);
    fs.rewind_to(30);
    fs.add_file(live, "KEEP.MP4", &mp4_bytes(52, 3000), true);
    let scan = open(&fs.build()).list().unwrap();
    let live: Vec<_> = scan
        .live
        .iter()
        .map(|e| (e.folder.as_str(), e.name.as_str()))
        .collect();
    assert!(live.contains(&("LIVE", "KEEP.MP4")), "{live:?}");
    assert!(
        !scan.entries.iter().any(|e| e.name == "KEEP.MP4"),
        "{:?}",
        scan.entries
    );
}

/// Two deleted FAT32 folders in adjacent clusters: each keeps its path,
/// and the second folder's files are not listed again under the first.
#[test]
fn adjacent_deleted_folders_keep_their_paths() {
    let mut fs = Fat32Builder::new(1, 200);
    let (normal, normal_ref) = fs.mkdir(2, "NORMAL");
    let (event, event_ref) = fs.mkdir(2, "EVENT");
    assert_eq!(event, normal + 1);
    let n = fs.add_file(normal, "N1.MP4", &mp4_bytes(41, 1000));
    let e = fs.add_file(event, "E1.MP4", &mp4_bytes(42, 1000));
    fs.delete(&n, false);
    fs.delete(&e, false);
    fs.delete(&normal_ref, false);
    fs.delete(&event_ref, false);
    let scan = open(&fs.build()).list().unwrap();
    let mut found: Vec<_> = scan
        .entries
        .iter()
        .map(|x| (x.folder.as_str(), x.name.as_str()))
        .collect();
    found.sort_unstable();
    assert_eq!(found, [("EVENT", "E1.MP4"), ("NORMAL", "N1.MP4")]);
}
