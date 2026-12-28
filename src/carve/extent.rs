use super::*;

/// Structural extent refinement: MP4/RIFF/TS containers declare or imply
/// their own end, so for those signatures the carved span is tightened to
/// the real boundary instead of blindly running to the next signature or
/// EOF. Returns (extent_bytes, boundary_note) — the note always states how
/// the end was determined so downstream review can weigh it.
/// [`refine_extent`] for a candidate already copied into its own file
/// (the hit at offset 0): the deleted-video triage reads a candidate out
/// of the image first and tightens it here with the same rules.
pub(crate) fn refine_extent_in_file(
    source: &Path,
    signature: &str,
    extension: &str,
    available: u64,
) -> (u64, String) {
    let hit = CarveHit {
        offset: 0,
        signature: signature.to_string(),
        extension: extension.to_string(),
        nested_in: None,
    };
    refine_extent(source, &hit, available, available)
}

pub(super) fn refine_extent(
    source: &Path,
    hit: &CarveHit,
    available: u64,
    max_bytes: u64,
) -> (u64, String) {
    let span = available.min(max_bytes);
    match hit.signature.as_str() {
        "mp4-ftyp" | "mp4-moov" | "mp4-mdat" => mp4_extent(source, hit.offset, span),
        "riff-avi" => riff_extent(source, hit.offset, span),
        "mpegts-sync" => ts_extent(source, hit.offset, span, 188, 0),
        "m2ts-sync" => ts_extent(source, hit.offset, span, 192, 4),
        "dahua-dhav" => dav_extent(source, hit.offset, span),
        "mpeg-ps" => ps_extent(source, hit.offset, span),
        "jpeg" => jpeg_extent(source, hit.offset, span),
        _ => (
            span,
            "End boundary uses the next retained signature or EOF, limited by max_bytes; signature boundaries are heuristics, not proof of a complete recovered file.".to_string(),
        ),
    }
}

/// Whether the box walk from an `mdat` anchor reaches a `moov`: what
/// makes an mdat-first file a container worth carving as one (an mdat
/// with no moov behind it is frames only, the frame-run scan's job).
pub(super) fn mdat_anchor_has_moov(source: &Path, start: u64, span: u64) -> bool {
    mp4_top_boxes(source, start, span)
        .iter()
        .any(|b| &b.typ == b"moov")
}

/// Walk MP4 box structure from `start`: each box is size(u32be)+type(4cc),
/// size==1 means a 64-bit largesize, size==0 means "to EOF". Three
/// outcomes: a clean end on a box boundary (structural completeness), a
/// box whose declared size overruns the span (truncated tail — possible
/// fragmentation), or a position that fails to parse as a box (the
/// fragment gap — bytes beyond belong to other data and are excluded).
/// Adjacent files without ftyp tile seamlessly, so the walk also ends
/// before a second `moov`, a second `ftyp`, or an `mdat` after both moov
/// and mdat were seen (unless `moof` made the file fragmented).
pub(super) fn mp4_extent(source: &Path, start: u64, span: u64) -> (u64, String) {
    let fallback = || {
        (
            span,
            "MP4 box walk unavailable; fell back to heuristic boundary.".to_string(),
        )
    };
    let Ok(mut file) = File::open(source) else {
        return fallback();
    };
    let hard_end = start + span;
    let mut cursor = start;
    let mut boxes = 0u32;
    let mut saw_ftyp = false;
    let mut saw_moov = false;
    let mut saw_mdat = false;
    let mut saw_moof = false;
    loop {
        if cursor == hard_end {
            return (
                span,
                format!(
                    "MP4 top-level box headers tile the span exactly ({} boxes{}{}{}); only box headers were checked — box payloads, sample tables and playback were not verified{}.",
                    boxes,
                    if saw_ftyp { ", ftyp" } else { "" },
                    if saw_moov { ", moov" } else { "" },
                    if saw_mdat { ", mdat" } else { "" },
                    if saw_moov { "" } else { "; no moov box seen" }
                ),
            );
        }
        if cursor + 8 > hard_end {
            return (
                span,
                format!(
                    "MP4 tail truncated at +{} — fewer than 8 bytes remain for the next box header (possible fragmentation or capped span).",
                    cursor - start
                ),
            );
        }
        let mut hdr = [0u8; 8];
        if file.seek(SeekFrom::Start(cursor)).is_err() || file.read_exact(&mut hdr).is_err() {
            return fallback();
        }
        let size32 = u32::from_be_bytes(hdr[0..4].try_into().unwrap());
        let typ = &hdr[4..8];
        // Box types are printable ASCII; anything else means the walk has
        // left the container — i.e., the fragment gap.
        if !typ.iter().all(|b| (0x20..=0x7e).contains(b)) || (size32 < 8 && size32 > 1) {
            return (
                cursor - start,
                format!(
                    "MP4 box structure broke at +{} — probable fragmentation gap; bytes beyond are not part of this container.",
                    cursor - start
                ),
            );
        }
        let size = match size32 {
            0 => hard_end - cursor,
            1 => {
                let mut large = [0u8; 8];
                if file.read_exact(&mut large).is_err() {
                    return fallback();
                }
                u64::from_be_bytes(large)
            }
            s => u64::from(s),
        };
        if size < 8 {
            return (
                cursor - start,
                format!(
                    "MP4 box structure broke at +{} (invalid box size {}) — probable fragmentation gap.",
                    cursor - start,
                    size
                ),
            );
        }
        let another_file = match typ {
            b"ftyp" => saw_ftyp || saw_moov || saw_mdat,
            b"moov" => saw_moov,
            b"mdat" => saw_mdat && saw_moov && !saw_moof,
            _ => false,
        };
        if another_file && boxes > 0 {
            return (
                cursor - start,
                format!(
                    "MP4 top-level boxes end at +{} where a second '{}' box begins — the next file's (adjacent MP4 without ftyp); {} boxes{}{}{}. Only box headers were checked.",
                    cursor - start,
                    String::from_utf8_lossy(typ),
                    boxes,
                    if saw_ftyp { ", ftyp" } else { "" },
                    if saw_moov { ", moov" } else { "" },
                    if saw_mdat { ", mdat" } else { "" },
                ),
            );
        }
        boxes += 1;
        match typ {
            b"ftyp" => saw_ftyp = true,
            b"moov" => saw_moov = true,
            b"mdat" => saw_mdat = true,
            b"moof" => saw_moof = true,
            _ => {}
        }
        let next = cursor.saturating_add(size);
        if next > hard_end {
            return (
                span,
                format!(
                    "MP4 '{}' box at +{} declares {} bytes but only {} remain — truncated tail (possible fragmentation).",
                    String::from_utf8_lossy(typ),
                    cursor - start,
                    size,
                    hard_end - cursor
                ),
            );
        }
        cursor = next;
        if boxes >= 65536 {
            return (
                cursor - start,
                format!(
                    "MP4 box walk capped at {} boxes — boundary uncertain.",
                    boxes
                ),
            );
        }
    }
}

/// Sequential reader for chain walks: hops from one unit header to the
/// next stay inside the buffer (`seek_relative`), so a chain of small
/// frames costs one read per 256 KiB instead of two seeks per frame.
struct ChainReader {
    inner: BufReader<File>,
    pos: u64,
}

impl ChainReader {
    fn open(source: &Path, start: u64) -> Option<Self> {
        let mut file = File::open(source).ok()?;
        file.seek(SeekFrom::Start(start)).ok()?;
        Some(Self {
            inner: BufReader::with_capacity(256 * 1024, file),
            pos: start,
        })
    }

    fn read_at(&mut self, at: u64, buf: &mut [u8]) -> bool {
        if at != self.pos {
            let Ok(delta) = i64::try_from(at as i128 - self.pos as i128) else {
                return false;
            };
            if self.inner.seek_relative(delta).is_err() {
                return false;
            }
            self.pos = at;
        }
        if self.inner.read_exact(buf).is_err() {
            return false;
        }
        self.pos += buf.len() as u64;
        true
    }
}

/// Dahua DHAV extent = the chain of frames (`DHAV` header with a valid
/// type and length, `dhav` footer) from `start`. A DVR recording is
/// nothing but this chain, so its end is where the next header fails to
/// parse. Nothing inside a frame is decoded.
pub(super) fn dav_extent(source: &Path, start: u64, span: u64) -> (u64, String) {
    let fallback = || {
        (
            span,
            "DHAV frame walk unavailable; heuristic boundary.".to_string(),
        )
    };
    let Some(mut reader) = ChainReader::open(source, start) else {
        return fallback();
    };
    let hard_end = start + span;
    let mut cursor = start;
    let (mut frames, mut video, mut audio) = (0u64, 0u64, 0u64);
    loop {
        if cursor == hard_end {
            return (
                span,
                format!(
                    "DHAV frame chain of {frames} frames ({video} video, {audio} audio) tiles the span exactly; when the next candidate starts here the recording continues in it. Frame payloads were not decoded — validate playback with FFmpeg."
                ),
            );
        }
        if cursor + 24 > hard_end {
            break;
        }
        let mut head = [0u8; 24];
        if !reader.read_at(cursor, &mut head) {
            return fallback();
        }
        if &head[..4] != b"DHAV" || !matches!(head[4], 0xF0 | 0xF1 | 0xFC | 0xFD) {
            break;
        }
        let len = u64::from(u32::from_le_bytes([head[12], head[13], head[14], head[15]]));
        if !(24..=MAX_DHAV_FRAME).contains(&len) {
            break;
        }
        if cursor + len > hard_end {
            if frames == 0 {
                break;
            }
            return (
                span,
                format!(
                    "DHAV frame at +{} declares {} bytes but only {} remain — truncated tail (possible fragmentation or capped span); {frames} complete frames before it.",
                    cursor - start,
                    len,
                    hard_end - cursor
                ),
            );
        }
        let mut foot = [0u8; 4];
        if !reader.read_at(cursor + len - 8, &mut foot) {
            return fallback();
        }
        if &foot != b"dhav" {
            break;
        }
        frames += 1;
        match head[4] {
            0xFC | 0xFD => video += 1,
            0xF0 => audio += 1,
            _ => {}
        }
        cursor += len;
    }
    if frames == 0 {
        return (
            0,
            "DHAV header without a complete frame (no footer) — not a frame chain.".to_string(),
        );
    }
    (
        cursor - start,
        format!(
            "DHAV frame chain of {frames} frames ({video} video, {audio} audio) ends at +{}: the next frame header does not parse — end of the recording or a fragmentation gap. Frame payloads were not decoded — validate playback with FFmpeg.",
            cursor - start
        ),
    )
}

/// MPEG program-stream extent = the chain of packs from `start`: each
/// pack header is followed by PES packets that declare their own length,
/// and the chain ends at the program end code, at the first byte that is
/// not a start code where one is due, or at the span boundary.
pub(super) fn ps_extent(source: &Path, start: u64, span: u64) -> (u64, String) {
    let fallback = || {
        (
            span,
            "MPEG-PS pack walk unavailable; heuristic boundary.".to_string(),
        )
    };
    let Some(mut reader) = ChainReader::open(source, start) else {
        return fallback();
    };
    let hard_end = start + span;
    let mut cursor = start;
    let (mut packs, mut packets) = (0u64, 0u64);
    let truncated = |at: u64, want: u64, packs: u64| {
        if packs == 0 {
            return (
                0,
                "MPEG-PS pack header whose first pack runs past the span — not a program stream here."
                    .to_string(),
            );
        }
        (
            span,
            format!(
                "MPEG-PS packet at +{} declares {} bytes but only {} remain — truncated tail (possible fragmentation or capped span); {packs} complete packs before it.",
                at - start,
                want,
                hard_end - at
            ),
        )
    };
    loop {
        if cursor == hard_end {
            return (
                span,
                format!(
                    "MPEG-PS pack chain of {packs} packs ({packets} PES packets) tiles the span exactly; when the next candidate starts here the stream continues in it. Payloads were not decoded — validate playback with FFmpeg."
                ),
            );
        }
        let avail = (hard_end - cursor).min(14) as usize;
        if avail < 4 {
            break;
        }
        let mut head = [0u8; 14];
        if !reader.read_at(cursor, &mut head[..avail]) {
            return fallback();
        }
        if head[..3] != [0, 0, 1] {
            break;
        }
        match head[3] {
            0xBA => match ps_pack_header_len(&head[..avail], 0) {
                Ok(Some(len)) if cursor + len <= hard_end => {
                    packs += 1;
                    cursor += len;
                }
                Ok(Some(len)) => return truncated(cursor, len, packs),
                Err(()) => return truncated(cursor, 14, packs),
                Ok(None) => break,
            },
            0xB9 => {
                cursor += 4;
                return (
                    cursor - start,
                    format!(
                        "MPEG-PS pack chain of {packs} packs ({packets} PES packets) closed by the program end code at +{} — structurally complete stream. Payloads were not decoded — validate playback with FFmpeg.",
                        cursor - start
                    ),
                );
            }
            id if id >= 0xBB => {
                if avail < 6 {
                    return truncated(cursor, 6, packs);
                }
                let len = u64::from(u16::from_be_bytes([head[4], head[5]]));
                if len == 0 {
                    break;
                }
                if cursor + 6 + len > hard_end {
                    return truncated(cursor, 6 + len, packs);
                }
                packets += 1;
                cursor += 6 + len;
            }
            _ => break,
        }
    }
    if packs == 0 {
        return (
            0,
            "MPEG-PS pack header without a following packet chain — not a program stream."
                .to_string(),
        );
    }
    (
        cursor - start,
        format!(
            "MPEG-PS pack chain of {packs} packs ({packets} PES packets) ends at +{}: no start code where the next packet is due — end of the recording or a fragmentation gap. Payloads were not decoded — validate playback with FFmpeg.",
            cursor - start
        ),
    )
}

/// JPEG extent = the marker segments from SOI through SOS, then the
/// entropy-coded data (where every 0xFF is stuffed or a restart marker)
/// up to and including the EOI marker. A signature whose segments do not
/// parse to a scan is no image at all; one cut before its EOI is carved
/// to the span with a note.
pub(super) fn jpeg_extent(source: &Path, start: u64, span: u64) -> (u64, String) {
    let fallback = || {
        (
            span,
            "JPEG marker walk unavailable; heuristic boundary.".to_string(),
        )
    };
    let not_jpeg = |at: u64| {
        (
            0,
            format!(
                "JPEG SOI whose marker segments break at +{at} before any scan data — not an image."
            ),
        )
    };
    let Some(mut reader) = ChainReader::open(source, start) else {
        return fallback();
    };
    let hard_end = start + span.min(MAX_JPEG_BYTES);
    let mut cursor = start + 2;
    let mut segments = 0u32;
    let mut scans = 0u32;
    let mut frame = false;
    let mut block = vec![0u8; 64 * 1024];
    loop {
        if cursor + 2 > hard_end {
            break;
        }
        let mut marker = [0u8; 4];
        let avail = ((hard_end - cursor) as usize).min(4);
        if !reader.read_at(cursor, &mut marker[..avail]) {
            return fallback();
        }
        if marker[0] != 0xFF {
            if scans == 0 {
                return not_jpeg(cursor - start);
            }
            break;
        }
        match marker[1] {
            0xFF => cursor += 1,
            0xD8 if scans > 0 => {
                return (
                    cursor - start,
                    "JPEG truncated before next SOI (missing EOI)".into(),
                );
            }
            0xD9 if scans == 0 || !frame => return not_jpeg(cursor - start),
            0xD9 => {
                return (
                    cursor + 2 - start,
                    format!(
                        "JPEG marker segments ({segments}) and {scans} scan(s) end at the EOI marker — structurally complete still; decode before reporting."
                    ),
                );
            }
            0x01 | 0xD0..=0xD7 => cursor += 2,
            0xD8 if segments == 0 && scans == 0 => cursor += 2,
            0xDA => {
                if avail < 4 {
                    break;
                }
                let len = u64::from(u16::from_be_bytes([marker[2], marker[3]]));
                if len < 2 || cursor + 2 + len > hard_end {
                    break;
                }
                cursor += 2 + len;
                scans += 1;
                // Entropy-coded data runs to the next marker that is not
                // byte stuffing (FF 00) or a restart marker (FF D0-D7).
                let mut carry = false;
                'scan: while cursor < hard_end {
                    let want = ((hard_end - cursor) as usize).min(block.len());
                    if !reader.read_at(cursor, &mut block[..want]) {
                        return fallback();
                    }
                    for (i, &byte) in block[..want].iter().enumerate() {
                        if carry {
                            carry = false;
                            if !matches!(byte, 0x00 | 0xD0..=0xD7 | 0xFF) {
                                cursor = cursor + i as u64 - 1;
                                break 'scan;
                            }
                        }
                        if byte == 0xFF {
                            carry = true;
                        }
                    }
                    cursor += want as u64;
                }
            }
            _ => {
                if avail < 4 {
                    break;
                }
                let len = u64::from(u16::from_be_bytes([marker[2], marker[3]]));
                if len < 2 {
                    return not_jpeg(cursor - start);
                }
                if cursor + 2 + len > hard_end {
                    break;
                }
                cursor += 2 + len;
                frame |= matches!(marker[1],0xC0..=0xC3|0xC5..=0xC7|0xC9..=0xCB|0xCD..=0xCF);
                segments += 1;
            }
        }
    }
    if scans == 0 {
        return not_jpeg(cursor - start);
    }
    (
        span,
        format!(
            "JPEG with {segments} marker segments and {scans} scan(s) has no EOI marker within the span — truncated still (possible fragmentation or capped span)."
        ),
    )
}

/// RIFF declares its file size at +4 (u32le, size-8) — the most precise
/// boundary any of the carved formats offers.
pub(super) fn riff_extent(source: &Path, start: u64, span: u64) -> (u64, String) {
    if let Ok(mut file) = File::open(source) {
        let mut hdr = [0u8; 8];
        if file.seek(SeekFrom::Start(start)).is_ok() && file.read_exact(&mut hdr).is_ok() {
            let declared = u64::from(u32::from_le_bytes(hdr[4..8].try_into().unwrap())) + 8;
            // A recording cut off mid-write leaves the size field 0 (or a
            // stale small value): that is no boundary at all — trusting it
            // carved an AVI down to its 8-byte header.
            if declared < 12 {
                return (
                    span,
                    "RIFF size field is 0/invalid (recording cut off before the header was finalised) — boundary is heuristic; follow the chunk chain (repair) to find the real end.".to_string(),
                );
            }
            if declared <= span {
                return (
                    declared,
                    "RIFF declared-size boundary — structurally exact end.".to_string(),
                );
            }
            return (
                span,
                format!(
                    "RIFF declares {} bytes but only {} remain in span — truncated tail (possible fragmentation).",
                    declared, span
                ),
            );
        }
    }
    (
        span,
        "RIFF size field unreadable; heuristic boundary.".to_string(),
    )
}

/// MPEG-TS extent = the contiguous run of `stride`-byte packets each
/// carrying the 0x47 sync byte at `sync_at` (188/0 for plain TS, 192/4
/// for BDAV/M2TS). The run ends at the first desync — for a fragmented
/// recording that is the fragment's end, not the file's, and the note
/// says so rather than implying a complete recovery.
pub(super) fn ts_extent(
    source: &Path,
    start: u64,
    span: u64,
    stride: usize,
    sync_at: usize,
) -> (u64, String) {
    let fallback = || {
        (
            span,
            "TS extent walk unavailable; heuristic boundary.".to_string(),
        )
    };
    let Ok(mut file) = File::open(source) else {
        return fallback();
    };
    if file.seek(SeekFrom::Start(start)).is_err() {
        return fallback();
    }
    let hard_end = start + span;
    let mut cursor = start;
    let mut buf = vec![0u8; 256 * 1024];
    while cursor < hard_end {
        // Reads stay packet-aligned so buf[i] at i%stride==0 is always a
        // packet boundary position.
        let want =
            (((hard_end - cursor) / stride as u64) as usize).min(buf.len() / stride) * stride;
        if want == 0 {
            break;
        }
        let Ok(read) = file.read(&mut buf[..want]) else {
            return fallback();
        };
        if read == 0 {
            break;
        }
        let mut i = 0usize;
        while i + sync_at < read {
            if buf[i + sync_at] != 0x47 {
                let rel = cursor + i as u64 - start;
                return (
                    cursor + i as u64 - start,
                    format!(
                        "TS sync lost at +{} after {} contiguous packets — contiguous fragment end (possible fragmentation).",
                        rel,
                        rel / stride as u64
                    ),
                );
            }
            i += stride;
        }
        cursor += read as u64;
    }
    (
        span,
        "MPEG-TS sync-aligned run continued to the span boundary.".to_string(),
    )
}

// --- Opt-in fragment reassembly -----------------------------------------
//
// Reassembly produces HYPOTHESES, never verdicts: every joined artifact
// stays `candidate-unvalidated` and its note names the join method plus
// the fragments/regions involved, so a later decode-validation step is
// what arbitrates correctness. Two methods, ordered by how defensible
// the join evidence is:
//
// 1. MPEG-TS continuity-counter joins (structural evidence). TS packets
//    carry a per-PID 4-bit continuity counter that increments once per
//    payload-bearing packet of that PID. When fragment B's first packets
//    continue fragment A's per-PID counters exactly, the join rests on
//    the same evidence the transport format itself uses — about as
//    defensible as carving gets.
// 2. MP4 bifragment joins (hypothesis only). A truncated MP4 whose moov
//    box survived yields an exact tail length via stsz/stz2; when moov
//    lies beyond the gap it can sometimes be located by scanning the
//    anonymous (signature-less) regions for a plausible `moov` box.
//    Both are emitted as candidates — the tool never claims the join is
//    correct, and never deletes the original fragments.
