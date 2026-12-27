//! Built-in reader for Expert Witness (EnCase / FTK Imager) E01 images.
//!
//! Opens a segment set (.E01, .E02, ...) read-only and presents the
//! acquired media as one seekable byte stream, so everything that reads a
//! raw image reads an E01 the same way, without libewf. Every chunk carries
//! its own checksum; one that does not match is a read error, never
//! silently wrong bytes. [`EwfImage::verify`] recomputes the media hashes and
//! compares them with the ones stored at acquisition.

use md5::Digest;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// First bytes of every EWF1 (E01) segment file.
pub const EVF_MAGIC: &[u8; 8] = b"EVF\x09\x0d\x0a\xff\x00";
const FILE_HEADER: u64 = 13;
const SECTION_HEADER: usize = 76;
const TABLE_HEADER: usize = 24;
/// Largest chunk accepted (EnCase writes 32 KiB, others up to a few MiB).
const MAX_CHUNK: u64 = 64 * 1024 * 1024;
/// Entries one table may hold; writers stay far below.
const MAX_TABLE_ENTRIES: u64 = 16 * 1024 * 1024;
const MAX_SECTIONS: usize = 1_000_000;
const COMPRESSED: u32 = 0x8000_0000;

/// A seekable image: a raw file or an E01 segment set.
pub trait ImageRead: Read + Seek + Send {}
impl<T: Read + Seek + Send> ImageRead for T {}

/// Whether the file starts like an E01 segment.
pub fn is_ewf(path: &Path) -> bool {
    let mut head = [0u8; 8];
    File::open(path).is_ok_and(|mut file| file.read_exact(&mut head).is_ok()) && head == *EVF_MAGIC
}

/// Opens an evidence image for reading, whatever its container.
pub fn open_image(path: &Path) -> Result<Box<dyn ImageRead>, String> {
    if is_ewf(path) {
        return Ok(Box::new(EwfImage::open(path)?));
    }
    File::open(path)
        .map(|file| Box::new(file) as Box<dyn ImageRead>)
        .map_err(|err| format!("failed to open {}: {err}", path.display()))
}

/// Runs of (offset, bytes) of a reader as one stream; tells `on_read` how
/// many bytes were read so far.
pub struct RunReader<'a, R> {
    inner: R,
    runs: std::collections::VecDeque<(u64, u64)>,
    /// Bytes of the first run already read.
    at: u64,
    read: u64,
    on_read: &'a dyn Fn(u64),
}

impl<'a, R: Read + Seek> RunReader<'a, R> {
    pub fn new(
        inner: R,
        runs: impl IntoIterator<Item = (u64, u64)>,
        on_read: &'a dyn Fn(u64),
    ) -> Self {
        RunReader {
            inner,
            runs: runs.into_iter().filter(|run| run.1 > 0).collect(),
            at: 0,
            read: 0,
            on_read,
        }
    }
}

impl<R: Read + Seek> Read for RunReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let Some(&(start, bytes)) = self.runs.front() else {
            return Ok(0);
        };
        let take = (bytes - self.at).min(buf.len() as u64) as usize;
        self.inner.seek(SeekFrom::Start(start + self.at))?;
        self.inner.read_exact(&mut buf[..take])?;
        self.at += take as u64;
        self.read += take as u64;
        if self.at == bytes {
            self.runs.pop_front();
            self.at = 0;
        }
        (self.on_read)(self.read);
        Ok(take)
    }
}

/// The chunks one table section describes.
struct Table {
    segment: usize,
    /// Media chunk number of the first entry.
    first: u64,
    base: u64,
    /// Where the chunk data of the last entry ends in the segment file.
    end: u64,
    entries: Vec<u32>,
}

/// The hashes the acquisition stored in the image.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoredHashes {
    pub md5: Option<String>,
    pub sha1: Option<String>,
    /// The record of the hashes fails its own checksum: nothing can be
    /// compared with it.
    pub damaged: bool,
}

/// What [`EwfImage::verify`] computed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verification {
    pub stored: StoredHashes,
    pub md5: String,
    pub sha1: String,
    pub sha256: String,
}

impl Verification {
    /// Some(true) when every stored hash matches, None when the image
    /// stores none: then nothing was verified.
    pub fn matches(&self) -> Option<bool> {
        if self.stored.damaged {
            return None;
        }
        let pairs = [
            (self.stored.md5.as_deref(), &self.md5),
            (self.stored.sha1.as_deref(), &self.sha1),
        ];
        let known: Vec<bool> = pairs
            .iter()
            .filter_map(|(stored, computed)| stored.map(|stored| stored == computed.as_str()))
            .collect();
        (!known.is_empty()).then(|| known.iter().all(|same| *same))
    }
}

pub struct EwfImage {
    segments: Vec<(PathBuf, File)>,
    chunk_bytes: u64,
    media_bytes: u64,
    /// The identifier the writer gave the segment set.
    set_id: Option<[u8; 16]>,
    tables: Vec<Table>,
    stored: StoredHashes,
    position: u64,
    /// The chunk read last and its bytes.
    cached: Option<u64>,
    chunk: Vec<u8>,
    packed: Vec<u8>,
}

fn le32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4 bytes"))
}

fn le64(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().expect("8 bytes"))
}

fn adler32(bytes: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for part in bytes.chunks(5552) {
        for byte in part {
            a += u32::from(*byte);
            b += a;
        }
        a %= 65_521;
        b %= 65_521;
    }
    (b << 16) | a
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn read_at(file: &mut File, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(bytes)
}

/// .E01 ... .E99, .EAA ... .EZZ, .FAA ...: the extension of segment
/// number (1-based), in the letter case of the first one.
fn segment_extension(first: &str, number: usize) -> Option<String> {
    let lead = first.chars().next()?;
    let name = if number < 100 {
        format!("{lead}{number:02}")
    } else {
        let letters = number - 100;
        let lead =
            char::from(u8::try_from(lead.to_ascii_uppercase()).ok()? + (letters / 676) as u8);
        if !lead.is_ascii_uppercase() {
            return None;
        }
        let letter = |value: usize| char::from(b'A' + (value % 26) as u8);
        format!("{lead}{}{}", letter(letters / 26), letter(letters))
    };
    Some(if lead.is_ascii_lowercase() {
        name.to_ascii_lowercase()
    } else {
        name
    })
}

impl EwfImage {
    /// Opens the set the first segment starts. A missing or foreign
    /// segment, a table without its data or a media size the tables do not
    /// cover is an error: nothing is guessed.
    pub fn open(first: &Path) -> Result<Self, String> {
        let extension = first
            .extension()
            .map(|ext| ext.to_string_lossy().to_string())
            .unwrap_or_default();
        let mut image = EwfImage {
            segments: Vec::new(),
            chunk_bytes: 0,
            media_bytes: 0,
            set_id: None,
            tables: Vec::new(),
            stored: StoredHashes::default(),
            position: 0,
            cached: None,
            chunk: Vec::new(),
            packed: Vec::new(),
        };
        let mut chunks = 0u64;
        loop {
            let number = image.segments.len() + 1;
            let path = if number == 1 {
                first.to_path_buf()
            } else {
                let next = segment_extension(&extension, number)
                    .ok_or_else(|| format!("{}: too many segments", first.display()))?;
                first.with_extension(next)
            };
            let last = image
                .read_segment(&path, number, &mut chunks)
                .map_err(|err| format!("{}: {err}", path.display()))?;
            if last {
                break;
            }
        }
        if image.chunk_bytes == 0 {
            return Err(format!("{}: no volume section", first.display()));
        }
        let needed = image.media_bytes.div_ceil(image.chunk_bytes);
        if chunks != needed {
            return Err(format!(
                "{}: the image describes {chunks} of {needed} chunks — a segment is incomplete",
                first.display()
            ));
        }
        Ok(image)
    }

    /// Adds one segment file; answers whether it is the last one.
    fn read_segment(
        &mut self,
        path: &Path,
        number: usize,
        chunks: &mut u64,
    ) -> Result<bool, String> {
        let mut file = File::open(path).map_err(|err| format!("segment {number}: {err}"))?;
        let size = file.metadata().map_err(|err| err.to_string())?.len();
        let mut head = [0u8; FILE_HEADER as usize];
        read_at(&mut file, 0, &mut head).map_err(|err| format!("file header: {err}"))?;
        if head[..8] != *EVF_MAGIC {
            return Err(
                "not an E01 segment (EWF2 / Ex01 and logical L01 are not supported)".into(),
            );
        }
        let stated = usize::from(u16::from_le_bytes([head[9], head[10]]));
        if stated != number {
            return Err(format!("is segment {stated}, expected segment {number}"));
        }
        let segment = self.segments.len();
        let mut at = FILE_HEADER;
        let mut data_end = None;
        let mut last = None;
        for _ in 0..MAX_SECTIONS {
            let mut section = [0u8; SECTION_HEADER];
            read_at(&mut file, at, &mut section)
                .map_err(|err| format!("section at {at}: {err}"))?;
            if adler32(&section[..72]) != le32(&section, 72) {
                return Err(format!("section header at {at} is damaged"));
            }
            let name_end = section[..16].iter().position(|b| *b == 0).unwrap_or(16);
            let kind = String::from_utf8_lossy(&section[..name_end]).to_string();
            let next = le64(&section, 16);
            let length = le64(&section, 24);
            let body = at + SECTION_HEADER as u64;
            match kind.as_str() {
                // Every segment after the first repeats the volume as "data".
                "volume" | "disk" | "data" => self.read_volume(&mut file, body, length)?,
                "sectors" => data_end = at.checked_add(length),
                "table" => {
                    let end = data_end
                        .take()
                        .filter(|end| *end <= size)
                        .ok_or_else(|| format!("table at {at} has no chunk data before it"))?;
                    let table = Self::read_table(&mut file, body, (segment, *chunks, end))?;
                    *chunks += table.entries.len() as u64;
                    self.tables.push(table);
                }
                "hash" => self.read_hash(&mut file, body, length, false)?,
                "digest" => self.read_hash(&mut file, body, length, true)?,
                "done" => last = Some(true),
                "next" => last = Some(false),
                _ => {}
            }
            if last.is_some() {
                break;
            }
            if next <= at || next >= size {
                return Err(format!("the section chain breaks at {at}"));
            }
            at = next;
        }
        self.segments.push((path.to_path_buf(), file));
        last.ok_or_else(|| "too many sections".to_string())
    }

    fn read_volume(&mut self, file: &mut File, at: u64, length: u64) -> Result<(), String> {
        let mut data = [0u8; 24];
        read_at(file, at, &mut data).map_err(|err| format!("volume section: {err}"))?;
        let chunk = u64::from(le32(&data, 8)) * u64::from(le32(&data, 12));
        // The short SMART form states the sector count in 32 bits.
        let sectors = if length >= 1052 {
            le64(&data, 16)
        } else {
            u64::from(le32(&data, 16))
        };
        let media = sectors
            .checked_mul(u64::from(le32(&data, 12)))
            .ok_or("the media size overflows")?;
        if chunk == 0 || chunk > MAX_CHUNK || media == 0 {
            return Err(format!(
                "implausible geometry (chunk {chunk}, media {media})"
            ));
        }
        if self.chunk_bytes != 0 && (self.chunk_bytes, self.media_bytes) != (chunk, media) {
            return Err("belongs to another image (different geometry)".into());
        }
        (self.chunk_bytes, self.media_bytes) = (chunk, media);
        if length >= 1052 {
            let mut id = [0u8; 16];
            read_at(file, at + 64, &mut id).map_err(|err| format!("volume section: {err}"))?;
            if *self.set_id.get_or_insert(id) != id {
                return Err("belongs to another image (different set identifier)".into());
            }
        }
        Ok(())
    }

    fn read_table(
        file: &mut File,
        at: u64,
        (segment, first, end): (usize, u64, u64),
    ) -> Result<Table, String> {
        let mut head = [0u8; TABLE_HEADER];
        read_at(file, at, &mut head).map_err(|err| format!("table: {err}"))?;
        let count = u64::from(le32(&head, 0));
        if adler32(&head[..20]) != le32(&head, 20) || count == 0 || count > MAX_TABLE_ENTRIES {
            return Err(format!("table at {at} is damaged"));
        }
        let mut bytes = vec![0u8; count as usize * 4 + 4];
        read_at(file, at + TABLE_HEADER as u64, &mut bytes)
            .map_err(|err| format!("table entries: {err}"))?;
        let (list, checksum) = bytes.split_at(count as usize * 4);
        if adler32(list) != le32(checksum, 0) {
            return Err(format!("table at {at} is damaged"));
        }
        let entries: Vec<u32> = list.chunks_exact(4).map(|entry| le32(entry, 0)).collect();
        let base = le64(&head, 8);
        let ordered = entries
            .windows(2)
            .all(|pair| pair[0] & !COMPRESSED < pair[1] & !COMPRESSED);
        let last = u64::from(entries[entries.len() - 1] & !COMPRESSED);
        if !ordered || base.checked_add(last).is_none_or(|start| start >= end) {
            return Err(format!("table at {at} does not match its chunk data"));
        }
        Ok(Table {
            segment,
            first,
            base,
            end,
            entries,
        })
    }

    fn read_hash(
        &mut self,
        file: &mut File,
        at: u64,
        length: u64,
        digest: bool,
    ) -> Result<(), String> {
        // MD5 (+ SHA-1), reserved bytes, checksum.
        let mut data = [0u8; 80];
        let body = if digest { 80 } else { 36 };
        let used = if length >= (SECTION_HEADER + body) as u64 {
            body
        } else if digest {
            36
        } else {
            16
        };
        read_at(file, at, &mut data[..used]).map_err(|err| format!("stored hash: {err}"))?;
        if used == body {
            let stated = le32(&data, body - 4);
            self.stored.damaged |= stated != 0 && stated != adler32(&data[..body - 4]);
        }
        let stated = |bytes: &[u8]| bytes.iter().any(|b| *b != 0).then(|| hex(bytes));
        self.stored.md5 = stated(&data[..16]).or(self.stored.md5.take());
        if digest {
            self.stored.sha1 = stated(&data[16..36]);
        }
        Ok(())
    }

    pub fn media_bytes(&self) -> u64 {
        self.media_bytes
    }

    pub fn stored_hashes(&self) -> &StoredHashes {
        &self.stored
    }

    pub fn segment_paths(&self) -> Vec<PathBuf> {
        self.segments.iter().map(|(path, _)| path.clone()).collect()
    }

    fn load_chunk(&mut self, number: u64) -> Result<(), String> {
        if self.cached == Some(number) {
            return Ok(());
        }
        self.cached = None;
        let table = &self.tables[self.tables.partition_point(|t| t.first <= number) - 1];
        let slot = (number - table.first) as usize;
        let entry = table.entries[slot];
        let start = table.base + u64::from(entry & !COMPRESSED);
        let end = table
            .entries
            .get(slot + 1)
            .map_or(table.end, |next| table.base + u64::from(next & !COMPRESSED));
        let expected = self
            .chunk_bytes
            .min(self.media_bytes - number * self.chunk_bytes) as usize;
        // Compressed data can be slightly larger than what it holds.
        if end - start > self.chunk_bytes * 2 + 4096 {
            return Err(format!("chunk {number} is implausibly large"));
        }
        self.packed.resize((end - start) as usize, 0);
        let (path, file) = &mut self.segments[table.segment];
        read_at(file, start, &mut self.packed)
            .map_err(|err| format!("{}: chunk {number}: {err}", path.display()))?;
        self.chunk.resize(self.chunk_bytes as usize, 0);
        let damaged = || format!("chunk {number} is damaged ({})", path.display());
        let got = if entry & COMPRESSED != 0 {
            miniz_oxide::inflate::decompress_slice_iter_to_slice(
                &mut self.chunk,
                std::iter::once(&self.packed[..]),
                true,
                false,
            )
            .map_err(|_| damaged())?
        } else {
            let plain = if self.packed.len() >= self.chunk.len() + 4 {
                self.chunk.len()
            } else {
                expected
            };
            let checksum = self.packed.get(plain..plain + 4).ok_or_else(damaged)?;
            if adler32(&self.packed[..plain]) != le32(checksum, 0) {
                return Err(damaged());
            }
            self.chunk[..plain].copy_from_slice(&self.packed[..plain]);
            plain
        };
        if got < expected {
            return Err(damaged());
        }
        self.chunk.truncate(expected);
        self.cached = Some(number);
        Ok(())
    }

    /// Reads the whole media and compares it with the stored hashes.
    pub fn verify(&mut self, progress: &mut dyn FnMut(u64, u64)) -> Result<Verification, String> {
        const BATCH: usize = 4 * 1024 * 1024;
        let stored = self.stored.clone();
        // One thread per hash: together they are slower than the reading.
        std::thread::scope(|scope| {
            let mut feeds = Vec::new();
            let mut feed = || {
                let (send, receive) = std::sync::mpsc::sync_channel::<Arc<Vec<u8>>>(4);
                feeds.push(send);
                receive
            };
            let (first, second, third) = (feed(), feed(), feed());
            let md5 = scope.spawn(move || {
                let mut hash = md5::Md5::new();
                first.iter().for_each(|batch| hash.update(&batch[..]));
                hex(&hash.finalize())
            });
            let sha1 = scope.spawn(move || {
                let mut hash = sha1::Sha1::new();
                second.iter().for_each(|batch| hash.update(&batch[..]));
                hex(&hash.finalize())
            });
            let sha256 = scope.spawn(move || {
                let mut hash = crate::sha256::Sha256Stream::default();
                third.iter().for_each(|batch| hash.update(&batch));
                hash.finish()
            });
            let mut batch = Vec::with_capacity(BATCH);
            let mut done = 0u64;
            while done < self.media_bytes {
                self.load_chunk(done / self.chunk_bytes)?;
                batch.extend_from_slice(&self.chunk);
                done += self.chunk.len() as u64;
                if batch.len() >= BATCH || done == self.media_bytes {
                    let full = Arc::new(std::mem::replace(&mut batch, Vec::with_capacity(BATCH)));
                    for feed in &feeds {
                        feed.send(Arc::clone(&full))
                            .map_err(|_| "a hash thread ended early".to_string())?;
                    }
                    progress(done, self.media_bytes);
                }
            }
            drop(feeds);
            let joined = |hash: std::thread::ScopedJoinHandle<'_, String>| {
                hash.join().map_err(|_| "a hash thread crashed".to_string())
            };
            Ok(Verification {
                stored,
                md5: joined(md5)?,
                sha1: joined(sha1)?,
                sha256: joined(sha256)?,
            })
        })
    }
}

impl Read for EwfImage {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.position >= self.media_bytes {
            return Ok(0);
        }
        self.load_chunk(self.position / self.chunk_bytes)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        let from = (self.position % self.chunk_bytes) as usize;
        let take = buf.len().min(self.chunk.len() - from);
        buf[..take].copy_from_slice(&self.chunk[from..from + take]);
        self.position += take as u64;
        Ok(take)
    }
}

impl Seek for EwfImage {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let target = match to {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::End(delta) => self.media_bytes.checked_add_signed(delta),
            SeekFrom::Current(delta) => self.position.checked_add_signed(delta),
        };
        self.position = target
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek before the start"))?;
        Ok(self.position)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const CHUNK: usize = 32 * 1024;

    fn section(kind: &str, at: u64, body: &[u8], last: bool) -> Vec<u8> {
        let mut head = [0u8; SECTION_HEADER];
        head[..kind.len()].copy_from_slice(kind.as_bytes());
        let length = (SECTION_HEADER + body.len()) as u64;
        head[16..24].copy_from_slice(&(if last { at } else { at + length }).to_le_bytes());
        head[24..32].copy_from_slice(&length.to_le_bytes());
        let sum = adler32(&head[..72]);
        head[72..].copy_from_slice(&sum.to_le_bytes());
        [&head[..], body].concat()
    }

    /// Writes the media as an E01 set with chunks_per_segment chunks each,
    /// every other chunk stored uncompressed; answers the first segment.
    pub(crate) fn write_e01(dir: &Path, media: &[u8], chunks_per_segment: usize) -> PathBuf {
        write_set(dir, media, chunks_per_segment, 7)
    }

    fn write_set(dir: &Path, media: &[u8], chunks_per_segment: usize, set: u8) -> PathBuf {
        let mut volume = vec![0u8; 1052];
        volume[64..80].fill(set);
        volume[8..12].copy_from_slice(&((CHUNK / 512) as u32).to_le_bytes());
        volume[12..16].copy_from_slice(&512u32.to_le_bytes());
        volume[16..24].copy_from_slice(&((media.len() / 512) as u64).to_le_bytes());
        let chunks: Vec<&[u8]> = media.chunks(CHUNK).collect();
        let parts: Vec<&[&[u8]]> = chunks.chunks(chunks_per_segment).collect();
        for (index, part) in parts.iter().enumerate() {
            let mut out = EVF_MAGIC.to_vec();
            out.push(1);
            out.extend(((index + 1) as u16).to_le_bytes());
            out.extend([0, 0]);
            let kind = if index == 0 { "volume" } else { "data" };
            out.extend(section(kind, out.len() as u64, &volume, false));
            let base = out.len() as u64;
            let (mut data, mut entries) = (Vec::new(), Vec::new());
            for (n, chunk) in part.iter().enumerate() {
                let offset = (SECTION_HEADER + data.len()) as u32;
                if n % 2 == 0 {
                    entries.extend((offset | COMPRESSED).to_le_bytes());
                    data.extend(miniz_oxide::deflate::compress_to_vec_zlib(chunk, 6));
                } else {
                    entries.extend(offset.to_le_bytes());
                    data.extend_from_slice(chunk);
                    data.extend(adler32(chunk).to_le_bytes());
                }
            }
            out.extend(section("sectors", base, &data, false));
            let mut table = vec![0u8; 20];
            table[..4].copy_from_slice(&(part.len() as u32).to_le_bytes());
            table[8..16].copy_from_slice(&base.to_le_bytes());
            table.extend(adler32(&table[..20]).to_le_bytes());
            table.extend(&entries);
            table.extend(adler32(&entries).to_le_bytes());
            for kind in ["table", "table2"] {
                out.extend(section(kind, out.len() as u64, &table, false));
            }
            if index + 1 == parts.len() {
                let mut digest = md5::Md5::digest(media).to_vec();
                digest.extend(sha1::Sha1::digest(media));
                digest.resize(76, 0);
                digest.extend(adler32(&digest).to_le_bytes());
                out.extend(section("digest", out.len() as u64, &digest, false));
                out.extend(section("done", out.len() as u64, &[], true));
            } else {
                out.extend(section("next", out.len() as u64, &[], true));
            }
            std::fs::write(dir.join(format!("card.E{:02}", index + 1)), out).unwrap();
        }
        dir.join("card.E01")
    }

    fn media(chunks: usize) -> Vec<u8> {
        (0..chunks * CHUNK - 1024)
            .map(|i| (i / 700) as u8 ^ (i % 251) as u8)
            .collect()
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ft-ewf-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_segment_set_reads_like_the_media_and_verifies() {
        let dir = scratch("read");
        let media = media(11);
        let mut image = EwfImage::open(&write_e01(&dir, &media, 4)).unwrap();
        assert_eq!(image.segment_paths().len(), 3);
        let mut all = Vec::new();
        image.read_to_end(&mut all).unwrap();
        assert!(all == media);
        // Across a chunk and a segment boundary.
        for at in [CHUNK - 10, 4 * CHUNK - 7, media.len() - 5] {
            let mut some = vec![0u8; 20.min(media.len() - at)];
            image.seek(SeekFrom::Start(at as u64)).unwrap();
            image.read_exact(&mut some).unwrap();
            assert_eq!(some, media[at..at + some.len()]);
        }
        let checked = image.verify(&mut |_, _| {}).unwrap();
        assert_eq!(checked.matches(), Some(true));
        assert_eq!(checked.sha256, crate::sha256::digest_bytes(&media));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// One flipped byte anywhere in the chunk data is reported, whether the
    /// chunk is compressed or not.
    #[test]
    fn a_damaged_chunk_is_an_error_not_wrong_bytes() {
        let dir = scratch("damage");
        let media = media(4);
        let first = write_e01(&dir, &media, 8);
        let good = std::fs::read(&first).unwrap();
        let plain = good
            .windows(64)
            .position(|w| w == &media[CHUNK + 900..CHUNK + 964])
            .expect("chunk 1 is stored as is");
        for at in [13 + 76 + 1052 + 76 + 40, plain] {
            let mut bad = good.clone();
            bad[at] ^= 0x10;
            std::fs::write(&first, &bad).unwrap();
            let mut image = EwfImage::open(&first).unwrap();
            let err = image.verify(&mut |_, _| {}).unwrap_err();
            assert!(err.contains("damaged"), "{err}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_missing_or_swapped_segment_is_named() {
        let dir = scratch("segments");
        let first = write_e01(&dir, &media(9), 3);
        let third = std::fs::read(dir.join("card.E03")).unwrap();
        std::fs::remove_file(dir.join("card.E03")).unwrap();
        let err = EwfImage::open(&first).err().unwrap();
        assert!(err.contains("card.E03"), "{err}");
        std::fs::write(dir.join("card.E02"), third).unwrap();
        let err = EwfImage::open(&first).err().unwrap();
        assert!(err.contains("segment 3, expected segment 2"), "{err}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Two cards of one model give images of one size: a segment of the
    /// other one is refused, not read.
    #[test]
    fn a_segment_of_another_image_is_refused() {
        let (dir, other) = (scratch("set-a"), scratch("set-b"));
        let first = write_set(&dir, &media(9), 3, 1);
        let foreign: Vec<u8> = media(9).iter().map(|b| b ^ 0xFF).collect();
        write_set(&other, &foreign, 3, 2);
        std::fs::copy(other.join("card.E02"), dir.join("card.E02")).unwrap();
        let err = EwfImage::open(&first).err().unwrap();
        assert!(
            err.contains("card.E02") && err.contains("another image"),
            "{err}"
        );
        std::fs::remove_dir_all(dir).unwrap();
        std::fs::remove_dir_all(other).unwrap();
    }

    /// A damaged hash record is not taken for changed media.
    #[test]
    fn a_damaged_hash_record_verifies_nothing() {
        let dir = scratch("hash");
        let first = write_e01(&dir, &media(2), 8);
        let mut bytes = std::fs::read(&first).unwrap();
        let at = bytes.windows(6).position(|w| w == b"digest").unwrap() + SECTION_HEADER;
        bytes[at + 3] ^= 1;
        std::fs::write(&first, bytes).unwrap();
        let checked = EwfImage::open(&first)
            .unwrap()
            .verify(&mut |_, _| {})
            .unwrap();
        assert!(checked.stored.damaged);
        assert_eq!(checked.matches(), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn segment_names_go_past_99() {
        assert_eq!(segment_extension("E01", 2).as_deref(), Some("E02"));
        assert_eq!(segment_extension("e01", 99).as_deref(), Some("e99"));
        assert_eq!(segment_extension("E01", 100).as_deref(), Some("EAA"));
        assert_eq!(segment_extension("e01", 126).as_deref(), Some("eba"));
        assert_eq!(segment_extension("E01", 776).as_deref(), Some("FAA"));
    }
}
