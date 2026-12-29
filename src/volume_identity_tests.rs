//! Two images of one card, taken with a new recording in between, on every
//! file system the digest reads; and what must not change it.

use super::*;
use crate::fatfs::tests::{ExfatBuilder, Fat32Builder, mp4_bytes};
use std::io::Cursor;

fn key(image: &[u8]) -> String {
    volume_key(&mut Cursor::new(image), 0).unwrap()
}

/// Replaces the content of a recording, not its name, size, time or place.
fn rewritten(image: &[u8], old: &[u8], new: &[u8]) -> Vec<u8> {
    assert_eq!(old.len(), new.len());
    let sector = image.chunks_exact(512).position(|part| part == &old[..512]);
    let at = sector.expect("the recording is in the image") * 512;
    let mut image = image.to_vec();
    image[at..at + new.len()].copy_from_slice(new);
    image
}

#[test]
fn a_fat32_recording_replaced_in_place_makes_another_volume() {
    let (old, new) = (mp4_bytes(3, 90_000), mp4_bytes(4, 90_000));
    let mut card = Fat32Builder::new(1, 70_000);
    let (folder, _) = card.mkdir(2, "EVENT");
    // Far behind the first 4 MiB, not in the middle and not at the end.
    card.skip_to(9_000);
    card.add_file(folder, "REC_0001.MP4", &old);
    let gone = card.add_file(folder, "REC_0002.MP4", &mp4_bytes(5, 9_000));
    let live = card.build();
    let first = key(&live);
    assert!(first.starts_with(PREFIX));
    assert_eq!(first, key(&live));
    assert_ne!(first, key(&rewritten(&live, &old, &new)));

    // The same names at the same places, saved a day later.
    let entries = card.entries_mut(folder);
    let entry = entries.iter_mut().find(|e| e[11] == 0x20).unwrap();
    entry[24] += 1;
    assert_ne!(first, key(&card.build()));
    let entries = card.entries_mut(folder);
    entries.iter_mut().find(|e| e[11] == 0x20).unwrap()[24] -= 1;
    card.delete(&gone, false);
    assert_ne!(first, key(&card.build()));
}

#[test]
fn mounting_and_reading_a_card_keeps_its_volume() {
    let mut card = Fat32Builder::new(1, 70_000);
    card.add_file(2, "REC_0001.MP4", &mp4_bytes(3, 90_000));
    let first = key(&card.build());
    for entry in card.entries_mut(2).iter_mut().filter(|e| e[11] == 0x20) {
        entry[18] += 1; // last access
    }
    card.fat_mut()[1] &= !(1 << 27); // not cleanly unmounted
    let mut image = card.build();
    image[65] = 1; // dirty
    image[1000] = 7; // free cluster count of the FSInfo sector
    assert_eq!(first, key(&image));
}

#[test]
fn an_exfat_recording_replaced_in_place_makes_another_volume() {
    let (old, new) = (mp4_bytes(3, 90_000), mp4_bytes(4, 90_000));
    let mut card = ExfatBuilder::new(8_000);
    let (folder, _) = card.mkdir(3, "EVENT");
    card.add_file(folder, "REC_0001.MP4", &old, true);
    let image = card.build();
    let first = key(&image);
    assert_ne!(first, key(&rewritten(&image, &old, &new)));
    let mut mounted = image;
    mounted[106] |= 2;
    mounted[112] = 50;
    assert_eq!(first, key(&mounted));
}

const CLUSTER: usize = 4096;

/// A minimal NTFS volume: boot sector, an MFT in two extents (the second
/// named by an extension record) and one recording.
struct Ntfs {
    image: Vec<u8>,
}

impl Ntfs {
    const MFT: usize = 2000;
    const MFT_MORE: usize = 2600;
    const VIDEO: usize = 1500;

    fn record(number: u16, base: u64, flags: u16, attributes: &[Vec<u8>]) -> Vec<u8> {
        let mut raw = vec![0u8; 1024];
        raw[..4].copy_from_slice(b"FILE");
        raw[4..6].copy_from_slice(&48u16.to_le_bytes());
        raw[6..8].copy_from_slice(&3u16.to_le_bytes());
        raw[16..18].copy_from_slice(&1u16.to_le_bytes());
        raw[20..22].copy_from_slice(&56u16.to_le_bytes());
        raw[22..24].copy_from_slice(&flags.to_le_bytes());
        raw[32..40].copy_from_slice(&base.to_le_bytes());
        let mut at = 56;
        for attribute in attributes {
            raw[at..at + attribute.len()].copy_from_slice(attribute);
            at += attribute.len();
        }
        raw[at..at + 4].fill(0xFF);
        // Sector ends move into the header, a counter takes their place.
        raw[48..50].copy_from_slice(&number.to_le_bytes());
        for sector in 0..2 {
            let end = sector * 512 + 510;
            raw.copy_within(end..end + 2, 50 + sector * 2);
            raw[end..end + 2].copy_from_slice(&number.to_le_bytes());
        }
        raw
    }

    fn resident(kind: u32, value: &[u8]) -> Vec<u8> {
        let mut raw = vec![0u8; (24 + value.len()).next_multiple_of(8)];
        let len = raw.len() as u32;
        raw[..4].copy_from_slice(&kind.to_le_bytes());
        raw[4..8].copy_from_slice(&len.to_le_bytes());
        raw[16..20].copy_from_slice(&(value.len() as u32).to_le_bytes());
        raw[20..22].copy_from_slice(&24u16.to_le_bytes());
        raw[24..24 + value.len()].copy_from_slice(value);
        raw
    }

    fn data(first: u64, place: usize, clusters: u8, bytes: u64) -> Vec<u8> {
        let mut raw = vec![0u8; 72];
        raw[..4].copy_from_slice(&0x80u32.to_le_bytes());
        raw[4..8].copy_from_slice(&72u32.to_le_bytes());
        raw[8] = 1;
        raw[16..24].copy_from_slice(&first.to_le_bytes());
        raw[32..34].copy_from_slice(&64u16.to_le_bytes());
        raw[48..56].copy_from_slice(&bytes.to_le_bytes());
        raw[64] = 0x21;
        raw[65] = clusters;
        raw[66..68].copy_from_slice(&(place as u16).to_le_bytes());
        raw
    }

    fn file(number: u16, name: &str, modified: u64, accessed: u64, flags: u16) -> Vec<u8> {
        let mut times = vec![0u8; 48];
        times[8..16].copy_from_slice(&modified.to_le_bytes());
        times[24..32].copy_from_slice(&accessed.to_le_bytes());
        let mut names = vec![0u8; 66];
        names[0] = 5;
        names[64] = name.len() as u8;
        names.extend(name.encode_utf16().flat_map(u16::to_le_bytes));
        let attributes = [
            Self::resident(0x10, &times),
            Self::resident(0x30, &names),
            Self::data(0, Self::VIDEO, 22, 90_000),
        ];
        Self::record(number, 0, flags, &attributes)
    }

    fn new(video: &[u8], file: Vec<u8>) -> Self {
        let mut image = vec![0u8; 3000 * CLUSTER];
        image[3..11].copy_from_slice(b"NTFS    ");
        image[11..13].copy_from_slice(&512u16.to_le_bytes());
        image[13] = 8;
        image[48..56].copy_from_slice(&(Self::MFT as u64).to_le_bytes());
        image[64] = -10i8 as u8;
        let table = [Self::data(0, Self::MFT, 5, 7 * 4096)];
        let more = [Self::data(5, Self::MFT_MORE, 2, 0)];
        let mut put = |cluster: usize, slot: usize, raw: &[u8]| {
            let at = cluster * CLUSTER + slot * 1024;
            image[at..at + raw.len()].copy_from_slice(raw);
        };
        put(Self::MFT, 0, &Self::record(0, 0, 1, &table));
        put(Self::MFT, 15, &Self::record(15, 1 << 48, 1, &more));
        // Record 26 is in the second extent.
        put(Self::MFT_MORE, 6, &file);
        put(Self::VIDEO, 0, video);
        Self { image }
    }
}

#[test]
fn an_ntfs_volume_is_told_apart_by_its_file_table_and_recordings() {
    let video = mp4_bytes(3, 90_000);
    let make = |video: &[u8], file| key(&Ntfs::new(video, file).image);
    let first = make(&video, Ntfs::file(26, "REC.MP4", 100, 1, 1));
    // Another use of the record's update counter, a later access: the same.
    let mut read = Ntfs::file(26, "REC.MP4", 100, 2, 1);
    read[8] = 9;
    assert_eq!(first, make(&video, read));
    for file in [
        Ntfs::file(26, "REC.MP4", 101, 1, 1),
        Ntfs::file(26, "REX.MP4", 100, 1, 1),
        Ntfs::file(26, "REC.MP4", 100, 1, 0),
    ] {
        assert_ne!(first, make(&video, file));
    }
    let same = Ntfs::file(26, "REC.MP4", 100, 1, 1);
    assert_ne!(first, make(&mp4_bytes(4, 90_000), same));

    // Damaged lists and a table outside the image end, they do not panic.
    let mut cut = Ntfs::new(&video, Ntfs::file(26, "REC.MP4", 100, 1, 1)).image;
    cut.truncate(1900 * CLUSTER);
    assert!(volume_key(&mut Cursor::new(&cut), 0).is_none());
    assert!(data_runs(&[0x21, 1], 0, 4096).0.is_empty());
    assert!(data_runs(&[0x88, 0xFF], 0, 4096).0.is_empty());
    // Backwards from cluster 1000 to 996.
    let list = [0x21, 2, 0xE8, 3, 0x11, 1, 0xFC, 0, 7];
    assert_eq!(
        data_runs(&list, 0, 10),
        (vec![(10_000, 20), (9_960, 10)], &list[..7])
    );
}

/// A large volume of zeros with a few bytes set.
struct Large {
    at: u64,
    bytes: u64,
    set: Vec<(u64, u8)>,
}

impl Read for Large {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let take = (buffer.len() as u64).min(self.bytes.saturating_sub(self.at));
        let part = &mut buffer[..take as usize];
        part.fill(0);
        for (at, byte) in &self.set {
            if (self.at..self.at + take).contains(at) {
                part[(at - self.at) as usize] = *byte;
            }
        }
        self.at += take;
        Ok(take as usize)
    }
}

impl Seek for Large {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        self.at = match to {
            SeekFrom::Start(at) => at,
            SeekFrom::End(back) => self.bytes.strict_add_signed(back),
            SeekFrom::Current(step) => self.at.strict_add_signed(step),
        };
        Ok(self.at)
    }
}

#[test]
fn an_unknown_file_system_is_digested_whole_or_sampled() {
    let mut small = vec![9u8; 6 << 20];
    let first = key(&small);
    small[5_000_001] = 1;
    assert_ne!(first, key(&small));

    let large = |set: &[(u64, u8)]| {
        let bytes = 64 << 30;
        let set = set.to_vec();
        volume_key(&mut Large { at: 0, bytes, set }, 0).unwrap()
    };
    let first = large(&[]);
    assert!(is_sampled(&first) && stored(Some(&first)).is_some());
    // The write time of an ext superblock, and a sampled place.
    assert_ne!(first, large(&[(1024 + 48, 1)]));
    assert_ne!(first, large(&[(40 * (16 << 20) + (8 << 20) + 5, 1)]));
    assert!(stored(Some(&"a".repeat(64))).is_none());
}
