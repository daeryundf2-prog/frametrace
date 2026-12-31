//! Recordings whose header is whole but whose file ends before the media
//! the header describes. ffprobe reads the header alone and reports the full
//! length, so such a file looks intact.
//!
//! Only sizes are read, never a picture. Every doubt ends in `None`: a whole
//! file must not be called cut, while a missed one is merely shown as before.

use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

/// The status of such a file, in the index (`confidence`) and in the
/// validation log.
pub(crate) const STATUS: &str = "video-cut-off";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CutOff {
    /// Media bytes the file still has.
    pub present_bytes: u64,
    /// Media bytes it was recorded with; unknown for a fragmented MP4, whose
    /// header does not tell how many fragments followed.
    pub media_bytes: Option<u64>,
    /// Whole pictures among the present bytes, where they can be counted.
    pub pictures: Option<u64>,
}

impl CutOff {
    /// Only the header is left.
    pub(crate) fn nothing_left(&self) -> bool {
        self.present_bytes == 0 || self.pictures == Some(0)
    }

    pub(crate) fn note(&self) -> String {
        if self.nothing_left() {
            return "파일이 잘려 앞부분의 정보만 남았고, 볼 수 있는 영상 내용은 없습니다.".into();
        }
        let share = self
            .media_bytes
            .filter(|&all| all > 0)
            .map(|all| u128::from(self.present_bytes) * 100 / u128::from(all));
        match share {
            // The rest is missing, so it is never 100.
            Some(share) => format!(
                "파일이 중간에서 잘렸습니다. 남은 영상 데이터: {}. 재생이 기록된 길이보다 일찍 끝납니다.",
                if share == 0 {
                    "1% 미만".to_string()
                } else {
                    format!("약 {}%", share.min(99))
                }
            ),
            None => "파일이 중간에서 잘렸습니다. 끝부분이 빠져 재생이 일찍 끝나며, 전체 가운데 얼마가 남았는지는 알 수 없습니다.".into(),
        }
    }

    pub(crate) fn json(&self) -> String {
        serde_json::json!(self).to_string()
    }
}

pub(crate) fn find(path: &Path) -> Option<CutOff> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let mut head = [0u8; 12];
    file.read_exact(&mut head).ok()?;
    if &head[..4] == b"RIFF" && &head[8..] == b"AVI " {
        return avi(BufReader::new(file), len);
    }
    matches!(
        &head[4..8],
        b"ftyp" | b"moov" | b"mdat" | b"free" | b"skip" | b"wide"
    )
    .then(|| mp4(file, len))?
}

fn be32(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

/// Boxes read at most: a day of one-second fragments has fewer.
const MAX_BOXES: usize = 400_000;
const MAX_MOOV_BYTES: u64 = 256 * 1024 * 1024;

fn mp4(mut file: File, len: u64) -> Option<CutOff> {
    let mut tables = None;
    let mut fragments = false;
    // Bytes of the mdat boxes that are here, and whether the last one goes on
    // past the end of the file.
    let mut media = 0u64;
    let mut any_mdat = false;
    let mut open_mdat = false;
    let mut open_fragment = false;
    let mut at = 0u64;
    for _ in 0..MAX_BOXES {
        let mut head = [0u8; 16];
        if len - at < 8 {
            break;
        }
        let have = (len - at).min(16) as usize;
        file.seek(SeekFrom::Start(at)).ok()?;
        file.read_exact(&mut head[..have]).ok()?;
        let kind = [head[4], head[5], head[6], head[7]];
        // Vendor data or zeros behind the last box.
        if !kind.iter().all(|byte| (0x20..=0x7e).contains(byte)) {
            break;
        }
        let (size, header) = match be32(&head, 0)? {
            0 => (len - at, 8),
            1 if have == 16 => (u64::from_be_bytes(head[8..].try_into().ok()?), 16),
            1 => break,
            size => (u64::from(size), 8),
        };
        if size < header {
            break;
        }
        let end = at.checked_add(size);
        let whole = end.is_some_and(|end| end <= len);
        match &kind {
            b"moov" if tables.is_none() => {
                if !whole || size > MAX_MOOV_BYTES {
                    return None;
                }
                let mut moov = vec![0u8; usize::try_from(size - header).ok()?];
                file.seek(SeekFrom::Start(at + header)).ok()?;
                file.read_exact(&mut moov).ok()?;
                tables = Some(Tables::read(&moov, len));
            }
            b"moof" => {
                fragments = true;
                open_fragment |= !whole;
            }
            b"mdat" => {
                any_mdat = true;
                // Size 0 means "to the end of the file", wherever that is.
                open_mdat |= !whole || be32(&head, 0) == Some(0);
                open_fragment |= !whole;
                media += (len - at).min(size) - header.min(len - at);
            }
            _ => {}
        }
        match end {
            Some(end) if whole => at = end,
            _ => break,
        }
    }
    let tables = tables?;
    let fragmented = fragments || tables.fragmented;
    // The sample tables decide where there are any: some recorders reserve a
    // larger mdat than they fill. Tables that point past the end although
    // every mdat is complete are wrong, not cut.
    if tables.missing && (open_mdat || !any_mdat) {
        return Some(CutOff {
            present_bytes: tables.present,
            media_bytes: (!fragmented).then_some(tables.total),
            pictures: Some(tables.pictures),
        });
    }
    (fragments && open_fragment).then_some(CutOff {
        present_bytes: media,
        media_bytes: None,
        pictures: None,
    })
}

/// The boxes of `data`, as far as they are whole.
fn boxes(data: &[u8]) -> impl Iterator<Item = (&[u8], &[u8])> {
    let mut rest = data;
    std::iter::from_fn(move || {
        let size = be32(rest, 0)? as usize;
        let (size, header) = match size {
            0 => (rest.len(), 8),
            1 => (
                usize::try_from(u64::from_be_bytes(rest.get(8..16)?.try_into().ok()?)).ok()?,
                16,
            ),
            size => (size, 8),
        };
        let body = rest.get(header..size)?;
        let kind = &rest[4..8];
        rest = &rest[size..];
        Some((kind, body))
    })
}

fn child<'a>(data: &'a [u8], path: &[&[u8; 4]]) -> Option<&'a [u8]> {
    path.iter().try_fold(data, |data, wanted| {
        boxes(data)
            .find(|(kind, _)| kind == wanted)
            .map(|(_, body)| body)
    })
}

/// What the sample tables of the picture and sound tracks need of the file.
#[derive(Default)]
struct Tables {
    fragmented: bool,
    total: u64,
    present: u64,
    pictures: u64,
    missing: bool,
}

impl Tables {
    fn read(moov: &[u8], len: u64) -> Self {
        let mut out = Self {
            fragmented: child(moov, &[b"mvex"]).is_some(),
            ..Self::default()
        };
        for (_, track) in boxes(moov).filter(|(kind, _)| kind == b"trak") {
            // One that cannot be read says nothing about the file.
            let _ = out.track(track, len);
        }
        out
    }

    fn track(&mut self, track: &[u8], len: u64) -> Option<()> {
        let mdia = child(track, &[b"mdia"])?;
        let video = match child(mdia, &[b"hdlr"])?.get(8..12)? {
            b"vide" => true,
            b"soun" => false,
            _ => return None,
        };
        let minf = child(mdia, &[b"minf"])?;
        // Samples kept in another file have offsets into that one.
        if let Some(dref) = child(minf, &[b"dinf", b"dref"])
            && boxes(dref.get(8..)?).any(|(_, entry)| entry.get(3).is_none_or(|flag| flag & 1 == 0))
        {
            return None;
        }
        let stbl = child(minf, &[b"stbl"])?;
        let sizes = child(stbl, &[b"stsz"])?;
        let (fixed, samples) = (be32(sizes, 4)?, be32(sizes, 8)?);
        let sizes = sizes.get(12..)?;
        let runs = child(stbl, &[b"stsc"])?;
        let run = |n: usize| {
            let at = 8 + n * 12;
            (n < be32(runs, 4)? as usize).then_some(())?;
            Some((be32(runs, at)?, be32(runs, at + 4)?))
        };
        let (offsets, wide) = match child(stbl, &[b"stco"]) {
            Some(offsets) => (offsets, false),
            None => (child(stbl, &[b"co64"])?, true),
        };
        let mut sum = Self::default();
        let (mut sample, mut run_at) = (0u32, 0usize);
        let (_, mut in_chunk) = run(0)?;
        for chunk in 0..be32(offsets, 4)? {
            while let Some((first, count)) = run(run_at + 1)
                && first <= chunk + 1
            {
                in_chunk = count;
                run_at += 1;
            }
            let at = chunk as usize;
            let mut offset = if wide {
                u64::from_be_bytes(offsets.get(8 + at * 8..16 + at * 8)?.try_into().ok()?)
            } else {
                u64::from(be32(offsets, 8 + at * 4)?)
            };
            let count = in_chunk.min(samples - sample);
            if fixed > 0 {
                let fits = (len.saturating_sub(offset) / u64::from(fixed)).min(count.into());
                sum.add(u64::from(count), fits, fixed.into());
            } else {
                for n in sample..sample + count {
                    let size = u64::from(be32(sizes, n as usize * 4)?);
                    let end = offset.saturating_add(size);
                    sum.add(1, u64::from(end <= len || size == 0), size);
                    offset = end;
                }
            }
            sample += count;
            if sample == samples {
                break;
            }
        }
        self.total = self.total.saturating_add(sum.total);
        self.present = self.present.saturating_add(sum.present);
        self.missing |= sum.missing;
        if video {
            self.pictures += sum.pictures;
        }
        Some(())
    }

    /// `fits` of `count` samples of `size` bytes are in the file.
    fn add(&mut self, count: u64, fits: u64, size: u64) {
        self.total += count * size;
        self.present += fits * size;
        self.pictures += if size > 0 { fits } else { 0 };
        self.missing |= fits < count;
    }
}

fn avi(mut file: BufReader<File>, len: u64) -> Option<CutOff> {
    let mut at = 0u64;
    let mut header = None;
    let mut lists = Vec::new();
    loop {
        let mut head = [0u8; 12];
        if at.checked_add(12)? > len {
            return None; // ends between two chunks: nothing is begun and missing
        }
        file.seek(SeekFrom::Start(at)).ok()?;
        file.read_exact(&mut head).ok()?;
        let size = u64::from(le32(&head, 4)?);
        match (&head[..4], &head[8..]) {
            // A large file goes on in further RIFF chunks.
            (b"RIFF", b"AVI " | b"AVIX") => {
                at += 12;
                continue;
            }
            (b"LIST", b"hdrl") if header.is_none() && size <= 1 << 20 => {
                let mut list = vec![0u8; usize::try_from(size.checked_sub(4)?).ok()?];
                file.read_exact(&mut list).ok()?;
                header = Some(AviHeader::read(&list)?);
            }
            (b"LIST", b"movi") => {
                lists.push((at + 12, size.checked_sub(4)?));
                if at + 8 + size > len {
                    break;
                }
            }
            (id, _) if !id.iter().all(|byte| (0x20..=0x7e).contains(byte)) => return None,
            _ => {}
        }
        at += 8 + size + (size & 1);
    }
    // A recorder that reserves space and trims the file leaves such a size
    // too. Only pictures the header counts and the file lacks prove a cut.
    let header = header?;
    let mut pictures = 0;
    for &(start, size) in &lists {
        pictures += header.count(&mut file, start, (start + size).min(len), len)?;
    }
    if pictures >= header.pictures {
        return None;
    }
    let (start, size) = *lists.last()?;
    let before: u64 = lists[..lists.len() - 1].iter().map(|list| list.1).sum();
    Some(CutOff {
        present_bytes: before + (len - start).min(size),
        // Further lists, or a size that was never filled in.
        media_bytes: (!header.goes_on && size < 0x7fff_0000).then_some(before + size),
        pictures: Some(pictures),
    })
}

fn le32(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

struct AviHeader {
    /// The number of the picture stream, as in its chunk ids.
    stream: [u8; 2],
    pictures: u64,
    /// The first list does not hold every picture.
    goes_on: bool,
}

impl AviHeader {
    fn read(list: &[u8]) -> Option<Self> {
        let chunks = |data: &'_ [u8]| {
            let mut found = Vec::new();
            let mut at = 0;
            while let Some(size) = le32(data, at + 4) {
                let size = size as usize;
                found.push((at, size));
                at += 8 + size + (size & 1);
            }
            found
        };
        let mut streams = 0u8;
        let mut found = None;
        let mut goes_on = false;
        for (at, size) in chunks(list) {
            let body = list.get(at + 8..at + 8 + size)?;
            if &list[at..at + 4] != b"LIST" {
                continue;
            }
            goes_on |= body.starts_with(b"odml");
            if !body.starts_with(b"strl") {
                continue;
            }
            let body = &body[4..];
            for (at, _) in chunks(body) {
                goes_on |= &body[at..at + 4] == b"indx";
                if found.is_none()
                    && &body[at..at + 4] == b"strh"
                    && body.get(at + 8..at + 12) == Some(b"vids")
                {
                    found = Some((streams, le32(body, at + 40)?));
                }
            }
            streams = streams.checked_add(1)?;
        }
        let (stream, pictures) = found?;
        Some(Self {
            stream: [b'0' + stream / 10 % 10, b'0' + stream % 10],
            pictures: pictures.into(),
            goes_on,
        })
    }

    /// Whole pictures from `at` to `end`. `None` where the chunks do not
    /// follow one another up to there.
    fn count(&self, file: &mut BufReader<File>, mut at: u64, end: u64, len: u64) -> Option<u64> {
        let mut pictures = 0;
        file.seek(SeekFrom::Start(at)).ok()?;
        while at + 8 <= end {
            let mut head = [0u8; 8];
            file.read_exact(&mut head).ok()?;
            if !crate::video_repair::is_movi_id(&head[..4]) {
                return None;
            }
            let size = u64::from(le32(&head, 4)?);
            if &head[..4] == b"LIST" {
                file.seek_relative(4).ok()?;
                at += 12;
                continue;
            }
            let mut next = at + 8 + size;
            if next > len {
                break;
            }
            if head[..2] == self.stream && matches!(&head[2..4], b"dc" | b"db") {
                pictures += 1;
            }
            file.seek_relative(size as i64).ok()?;
            // Some recorders leave out the byte that pads an odd chunk.
            if size & 1 == 1 && next + 5 <= end {
                let mut id = [0u8; 5];
                file.read_exact(&mut id).ok()?;
                let padded = !crate::video_repair::is_movi_id(&id[..4]);
                file.seek_relative(if padded { -4 } else { -5 }).ok()?;
                next += u64::from(padded);
            }
            at = next;
        }
        Some(pictures)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = (body.len() as u32 + 8).to_be_bytes().to_vec();
        out.extend(kind);
        out.extend(body);
        out
    }

    fn words(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|word| word.to_be_bytes()).collect()
    }

    /// A track of `sizes`, two to a chunk, with the chunks at `offsets`.
    fn track(handler: &[u8; 4], sizes: &[u32], offsets: &[u32], own_file: bool) -> Vec<u8> {
        let count = sizes.len() as u32;
        let mut stsz = words(&[0, 0, count]);
        stsz.extend(words(sizes));
        let mut stco = words(&[0, offsets.len() as u32]);
        stco.extend(words(offsets));
        let stbl = [
            bx(b"stsz", &stsz),
            bx(b"stsc", &words(&[0, 1, 1, 2, 1])),
            bx(b"stco", &stco),
        ]
        .concat();
        let mut dref = words(&[0, 1]);
        dref.extend(bx(b"url ", &words(&[u32::from(own_file)])));
        let minf = [bx(b"dinf", &bx(b"dref", &dref)), bx(b"stbl", &stbl)].concat();
        let mut hdlr = words(&[0, 0]);
        hdlr.extend(handler);
        bx(
            b"trak",
            &bx(b"mdia", &[bx(b"hdlr", &hdlr), bx(b"minf", &minf)].concat()),
        )
    }

    struct Dir(std::path::PathBuf);

    impl Dir {
        fn new() -> Self {
            Self(crate::util::unique_dir(
                &std::env::temp_dir().join("ft-cut-off"),
            ))
        }

        fn find(&self, data: &[u8]) -> Option<CutOff> {
            let path = self.0.join("video");
            std::fs::write(&path, data).unwrap();
            find(&path)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// `ftyp`, `moov` and 1000 media bytes: 6 pictures of 150 and a sound
    /// track of 2 samples of 50. `mdat` is the header of the media box.
    fn front(mdat: &[u8], own_file: bool) -> (Vec<u8>, usize) {
        let ftyp = bx(b"ftyp", b"isom0000");
        let moov = |base: u32| {
            let video = track(
                b"vide",
                &[150; 6],
                &[base, base + 300, base + 700],
                own_file,
            );
            let sound = track(b"soun", &[50; 2], &[base + 600], own_file);
            bx(b"moov", &[video, sound].concat())
        };
        let base = ftyp.len() + moov(0).len() + mdat.len();
        let mut file = [ftyp, moov(base as u32), mdat.to_vec()].concat();
        file.resize(base + 1000, 7);
        (file, base)
    }

    #[test]
    fn a_header_in_front_tells_what_the_file_lacks() {
        let dir = Dir::new();
        let sized = [1008u32.to_be_bytes().as_slice(), b"mdat"].concat();
        let long = [
            1u32.to_be_bytes().as_slice(),
            b"mdat",
            &1016u64.to_be_bytes(),
        ]
        .concat();
        let to_the_end = [0u32.to_be_bytes().as_slice(), b"mdat"].concat();
        for mdat in [sized, long, to_the_end] {
            let (file, base) = front(&mdat, true);
            assert_eq!(dir.find(&file), None);
            for extra in [&[0u8; 64][..], b"vendor data \x01", &bx(b"gps ", b"x")] {
                assert_eq!(dir.find(&[file.as_slice(), extra].concat()), None);
            }
            let cut = |keep: usize| dir.find(&file[..base + keep]);
            let left = |present_bytes, pictures| {
                Some(CutOff {
                    present_bytes,
                    media_bytes: Some(1000),
                    pictures: Some(pictures),
                })
            };
            assert_eq!(cut(999), left(850, 5));
            assert_eq!(cut(320), left(300, 2));
            assert_eq!(cut(10), left(0, 0));
            assert!(cut(10).unwrap().nothing_left());
            assert!(cut(320).unwrap().note().contains("약 30%"));
        }
        // The box itself is gone, and samples that are in another file.
        let sized = [1008u32.to_be_bytes().as_slice(), b"mdat"].concat();
        let (file, base) = front(&sized, true);
        assert!(dir.find(&file[..base - 8]).unwrap().nothing_left());
        let (file, base) = front(&sized, false);
        assert_eq!(dir.find(&file[..base + 320]), None);
    }

    #[test]
    fn a_reserved_size_or_a_wrong_table_is_not_a_cut() {
        let dir = Dir::new();
        // More reserved than recorded, and trimmed when it was closed.
        let (file, _) = front(&[0x10, 0, 0, 0, b'm', b'd', b'a', b't'], true);
        assert_eq!(dir.find(&file), None);
        // Reserved in the file as well, the rest is zeros.
        let (mut file, base) = front(&[0, 0, 0x20, 0, b'm', b'd', b'a', b't'], true);
        file.resize(base + 0x2000 - 8, 0);
        assert_eq!(dir.find(&file), None);
        // Tables past the end of a file whose media box is complete.
        let mdat = bx(b"mdat", &[7; 100]);
        let moov = bx(b"moov", &track(b"vide", &[50; 2], &[5000], true));
        let ftyp = bx(b"ftyp", b"isom0000");
        assert_eq!(dir.find(&[ftyp.clone(), mdat.clone(), moov].concat()), None);
        // Without the header at the end ffprobe fails already.
        assert_eq!(dir.find(&[&ftyp[..], &mdat[..40]].concat()), None);
    }

    #[test]
    fn a_fragment_is_cut_only_inside_a_box() {
        let dir = Dir::new();
        let start = [
            bx(b"ftyp", b"iso50000"),
            bx(b"moov", &bx(b"mvex", b"")),
            bx(b"moof", &[0; 40]),
            bx(b"mdat", &[7; 300]),
        ]
        .concat();
        let file = [
            start.clone(),
            bx(b"moof", &[0; 40]),
            bx(b"mdat", &[7; 300]),
            bx(b"mfra", b""),
        ]
        .concat();
        assert_eq!(dir.find(&file), None);
        assert_eq!(dir.find(&start), None);
        let cut = dir.find(&file[..start.len() + 48 + 8 + 100]).unwrap();
        assert_eq!((cut.present_bytes, cut.media_bytes), (400, None));
        assert!(cut.note().contains("알 수 없습니다"));
        assert_eq!(
            dir.find(&file[..start.len() + 20]).unwrap().present_bytes,
            300
        );
    }

    fn chunk(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = id.to_vec();
        out.extend((body.len() as u32).to_le_bytes());
        out.extend(body);
        out
    }

    /// Ten pictures of 101 bytes, with or without the padding byte.
    fn avi_file(counted: u32, padded: bool) -> (Vec<u8>, usize) {
        let mut strh = b"vids".to_vec();
        strh.resize(56, 0);
        strh[32..36].copy_from_slice(&counted.to_le_bytes());
        let strl = chunk(b"LIST", &[b"strl".to_vec(), chunk(b"strh", &strh)].concat());
        let hdrl = chunk(b"LIST", &[b"hdrl".to_vec(), strl].concat());
        let mut movi = b"movi".to_vec();
        for _ in 0..10 {
            movi.extend(chunk(b"00dc", &[7; 101]));
            if padded {
                movi.push(0);
            }
            movi.extend(chunk(b"01wb", &[1; 20]));
        }
        let start = 12 + hdrl.len() + 12;
        let body = [
            b"AVI ".to_vec(),
            hdrl,
            chunk(b"LIST", &movi),
            chunk(b"idx1", &[0; 160]),
        ]
        .concat();
        (chunk(b"RIFF", &body), start)
    }

    #[test]
    fn an_avi_is_cut_when_counted_pictures_are_missing() {
        let dir = Dir::new();
        for padded in [true, false] {
            let (file, start) = avi_file(10, padded);
            let each = 101 + 8 + usize::from(padded) + 28;
            assert_eq!(dir.find(&file), None);
            // Only the index at the end is missing.
            assert_eq!(dir.find(&file[..start + 10 * each]), None);
            let cut = dir.find(&file[..start + 3 * each + 50]).unwrap();
            assert_eq!(cut.pictures, Some(3));
            assert_eq!(cut.present_bytes, 3 * each as u64 + 50);
            assert_eq!(cut.media_bytes, Some(10 * each as u64));
            // Reserved size, trimmed when closed: every picture is there.
            let (mut file, start) = avi_file(10, padded);
            file.truncate(start + 10 * each);
            file[start - 8..start - 4].copy_from_slice(&0x0100_0000u32.to_le_bytes());
            assert_eq!(dir.find(&file), None);
        }
        // A header that was never completed counts nothing.
        let (file, start) = avi_file(0, true);
        assert_eq!(dir.find(&file[..start + 200]), None);
    }
}
