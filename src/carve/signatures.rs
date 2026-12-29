use super::*;

/// Serializes one increment of signature-scan progress for the
/// checkpoint: the offset reached, the scan state (so a resumed scan
/// inside a container span or a frame chain does not forget where it
/// is), and only the hits and RIFF spans found since the previous line.
/// Lines written before this format carried the whole list each time
/// (`hits`/`suppressed_spans`); the loader accepts both.
pub(super) fn scan_progress_line(
    offset: u64,
    new_hits: &[CarveHit],
    new_spans: &[(u64, u64)],
    suppress: &ScanSuppress,
) -> String {
    let hits_json = new_hits
        .iter()
        .map(|hit| {
            let nested = hit
                .nested_in
                .map(|owner| format!(",\"nested_in\":{owner}"))
                .unwrap_or_default();
            format!(
                "{{\"offset\":{},\"signature\":\"{}\",\"extension\":\"{}\"{nested}}}",
                hit.offset,
                json_escape(&hit.signature),
                json_escape(&hit.extension)
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    let spans_json = new_spans
        .iter()
        .map(|(start, end)| format!("[{start},{end}]"))
        .collect::<Vec<_>>()
        .join(",");
    format!(
        "{{\"scan\":{{\"offset\":{offset},\"embedded_until\":{},\"annexb_next_emit\":{},\"chain_until\":{},\"ps_expect\":{},\"ps_seen_until\":{},\"segment_start\":{},\"image_hits\":{},\"image_limit_reached\":{},\"mp4_expect\":{},\"mp4_seen_until\":{},\"mp4_seen\":{},\"new_spans\":[{spans_json}],\"new_hits\":[{hits_json}]}}}}",
        suppress.embedded_until,
        suppress.annexb_next_emit,
        suppress.chain_until,
        suppress.ps_expect,
        suppress.ps_seen_until,
        suppress.segment_start,
        suppress.image_hits,
        suppress.image_limit_reached,
        suppress.mp4_expect,
        suppress.mp4_seen_until,
        suppress.mp4_seen
    )
}

/// Checkpoint bookkeeping: hits below `hits_written_below` and spans
/// before `spans_written` are in the checkpoint already.
struct Checkpointed {
    hits_written_below: u64,
    spans_written: usize,
}

impl Checkpointed {
    fn append(
        &mut self,
        checkpoint: &mut RunCheckpoint,
        offset: u64,
        final_until: u64,
        hits: &[CarveHit],
        suppress: &ScanSuppress,
    ) -> Result<(), String> {
        let from = hits.partition_point(|hit| hit.offset < self.hits_written_below);
        let to = hits.partition_point(|hit| hit.offset < final_until);
        let line = scan_progress_line(
            offset,
            &hits[from..to.max(from)],
            &suppress.spans[self.spans_written.min(suppress.spans.len())..],
            suppress,
        );
        checkpoint.append_line(&line)?;
        self.hits_written_below = self.hits_written_below.max(final_until);
        self.spans_written = suppress.spans.len();
        Ok(())
    }
}

/// Progress callback receiving (completed_bytes, total_bytes) during the
/// signature walk; `None` disables mid-run progress reporting (tests,
/// headless callers). Borrowed so callers can pass closures over the case
/// DB path without 'static.
pub type CarveProgress<'a> = dyn Fn(u64, u64) + Send + Sync + 'a;

/// Absolute scan window: [start, end) is the declared coverage, `resume`
/// is where this run picks up (>= start, from a same-window checkpoint).
pub(super) struct ScanWindow {
    pub(super) start: u64,
    pub(super) resume: u64,
    pub(super) end: u64,
}

/// Signature scan over the source file that can resume mid-file: it
/// re-reads the OVERLAP_SIZE window before `resume_offset` (so signatures
/// straddling the boundary are still found — duplicates dedup as they
/// are pushed) and checkpoints progress every CHECKPOINT_CHUNK_INTERVAL
/// chunks plus once at the end. Each checkpoint line carries only what
/// was found since the previous one, so the checkpoint grows with the
/// hits, not with hits times chunks. Hits inside the overlap window are
/// not final yet (a late find may slot in before them) and go into the
/// next line.
pub(super) fn scan_signatures(
    source_path: &Path,
    window: ScanWindow,
    prior_hits: Vec<CarveHit>,
    prior_suppress: ScanSuppress,
    rules: &ScanRules,
    checkpoint: &mut RunCheckpoint,
    progress: Option<&CarveProgress<'_>>,
) -> Result<(Vec<CarveHit>, u64, ScanSuppress), String> {
    let scan_start = window.start;
    let resume_offset = window.resume;
    let scan_end = window.end;
    let max_candidates = rules.max_candidates;
    let mut hits = prior_hits;
    hits.sort_by_key(|hit| hit.offset);
    hits.dedup_by_key(|hit| hit.offset);
    if video_hit_count(&hits) >= max_candidates {
        // The interrupted run had already stopped scanning at the cap.
        truncate_video_hits(&mut hits, max_candidates);
        return Ok((hits, resume_offset, prior_suppress));
    }
    let mut file =
        File::open(source_path).map_err(|err| format!("failed to open carve source: {err}"))?;
    let overlap_start = resume_offset.saturating_sub(OVERLAP_SIZE as u64);
    let mut overlap = vec![0u8; (resume_offset - overlap_start) as usize];
    file.seek(SeekFrom::Start(overlap_start))
        .and_then(|_| file.read_exact(&mut overlap))
        .and_then(|_| file.seek(SeekFrom::Start(resume_offset)))
        .map_err(|err| format!("failed to seek carve source to resume offset: {err}"))?;
    let mut offset = resume_offset;
    let mut since_checkpoint = 0usize;
    // Restored from the checkpoint: a resume offset inside a RIFF-declared
    // span stays suppressed instead of flooding hits with embedded anchors.
    let mut suppress = prior_suppress;
    // Everything restored from the checkpoint is already in it.
    let mut written = Checkpointed {
        hits_written_below: resume_offset,
        spans_written: suppress.spans.len(),
    };

    while offset < scan_end {
        let want = CHUNK_SIZE.min((scan_end - offset) as usize);
        let mut chunk = vec![0u8; want];
        let read = file
            .read(&mut chunk)
            .map_err(|err| format!("failed to read carve source: {err}"))?;
        if read == 0 {
            break;
        }
        chunk.truncate(read);

        let mut scan = Vec::with_capacity(overlap.len() + chunk.len());
        scan.extend_from_slice(&overlap);
        scan.extend_from_slice(&chunk);
        let scan_start = offset.saturating_sub(overlap.len() as u64);
        scan_buffer_state(&scan, scan_start, offset, &mut hits, &mut suppress, rules);
        if video_hit_count(&hits) >= max_candidates {
            truncate_video_hits(&mut hits, max_candidates);
            break;
        }

        overlap.clear();
        let keep = OVERLAP_SIZE.min(scan.len());
        overlap.extend_from_slice(&scan[scan.len() - keep..]);
        offset = offset.saturating_add(read as u64);
        since_checkpoint += 1;
        if since_checkpoint >= rules.checkpoint_chunks {
            written.append(
                checkpoint,
                offset,
                offset.saturating_sub(OVERLAP_SIZE as u64),
                &hits,
                &suppress,
            )?;
            if let Some(report) = progress {
                report(offset, scan_end);
            }
            since_checkpoint = 0;
        }
    }
    written.append(checkpoint, offset, u64::MAX, &hits, &suppress)?;
    if let Some(report) = progress {
        report(offset, scan_end);
    }
    // The overlap window exists to catch signatures straddling a resume
    // boundary — but a hit anchored before the declared window start is
    // outside the scan scope the result claims to cover.
    hits.retain(|hit| hit.offset >= scan_start);
    hits.sort_by_key(|hit| hit.offset);
    hits.dedup_by_key(|hit| hit.offset);
    // `offset` is how far the walk actually read; the caller compares it with
    // the requested end to detect a short read. The suppression state goes
    // back too: its spans are where fragment signatures were NOT emitted,
    // which the caller must account for before claiming completeness.
    Ok((hits, offset, suppress))
}

/// EWF segment files begin with the libewf file signature
/// ("EVF\x09\x0d\x0a\xff\x00"). Carving the container directly means hit
/// offsets are container offsets and candidates can be damaged at
/// segment boundaries — a warning the result must carry.
pub(super) fn is_ewf_container(path: &Path) -> bool {
    const EWF_MAGIC: [u8; 8] = [b'E', b'V', b'F', 0x09, 0x0d, 0x0a, 0xff, 0x00];
    let mut head = [0u8; 8];
    File::open(path)
        .and_then(|mut file| file.read_exact(&mut head))
        .map(|_| head == EWF_MAGIC)
        .unwrap_or(false)
}

pub(super) fn validation_note_for_signature(signature: &str) -> &'static str {
    match signature {
        "mp4-ftyp" => {
            "MP4 ftyp signature found and carved contiguously; verify moov/mdat structure and playback before reporting as recovered."
        }
        "mp4-moov" => {
            "MP4 without an ftyp box, anchored on its moov (QuickTime-style layout, or the ftyp cluster was overwritten); carved along the box structure — verify playback before reporting as recovered."
        }
        "mp4-mdat" => {
            "MP4 without an ftyp box, anchored on its mdat with the moov after it (mdat-first camera layout); carved along the box structure — verify playback before reporting as recovered."
        }
        "h264-frames" | "h265-frames" => {
            "Length-prefixed video frames without a file header (ftyp/moov lost, as when the first cluster of a deleted MP4 was reused), followed with the codec parameters of the stream itself or of a healthy video of the case; not playable as it is — verify the rebuilt copy before reporting."
        }
        "avi-frames" => {
            "AVI movi chunks without the RIFF header (the first cluster of a deleted AVI was reused); not playable as it is — verify the rebuilt copy before reporting."
        }
        "riff-avi" => {
            "RIFF AVI signature found and carved contiguously; verify AVI index/playback before reporting as recovered."
        }
        "dahua-dhav" => {
            "Dahua DHAV frame chain carved from its first frame header to the last intact frame; treat as proprietary candidate and validate with FFmpeg or vendor player."
        }
        "hikvision-imkh" => {
            "Hikvision IMKH signature found; strip the 40-byte header with export-hik and validate playback before reporting."
        }
        "h264-annexb" => {
            "H.264 Annex-B elementary-stream run (no container header) — deleted-recording body or recorder stream temp file; remux with ffmpeg -f h264 for playback; original filename/metadata unrecoverable."
        }
        "h265-annexb" => {
            "H.265 Annex-B elementary-stream run (no container header) — deleted-recording body or recorder stream temp file; remux with ffmpeg -f hevc for playback; original filename/metadata unrecoverable."
        }
        "jpeg" => {
            "JPEG still carved along its marker segments to the EOI marker (FF D9) — decode before reporting."
        }
        "mpeg-ps" => {
            "MPEG program-stream pack chain carved from its first pack header to the last intact packet — verify playback before reporting."
        }
        "ebml-mkv" => {
            "EBML (Matroska/WebM) header found; carved contiguously — verify segment structure and playback before reporting."
        }
        "mpegts-sync" => {
            "MPEG-TS sync-aligned packet run (188-byte packets, 0x47 sync); a fragmented TS file may appear as multiple separate run candidates."
        }
        "m2ts-sync" => {
            "BDAV/M2TS sync-aligned packet run (192-byte packets: 4-byte arrival timestamp + 188-byte TS packet); AVCHD camcorder footage; a fragmented file may appear as multiple run candidates."
        }
        _ => {
            "Signature-based contiguous carve only; verify playback/container integrity before reporting as recovered video."
        }
    }
}

/// Chunked signature scan over any byte source, identical to the on-disk
/// carve walk (1 MiB chunks, 752-byte overlap). `#[doc(hidden)]`: exposed so
/// the fuzz harness can drive the scanner without touching the filesystem;
/// not part of the supported API.
#[doc(hidden)]
pub fn find_video_signatures_in(
    reader: &mut impl Read,
    max_candidates: usize,
) -> Result<Vec<CarveHit>, String> {
    let mut hits = Vec::new();
    let mut offset = 0u64;
    let mut overlap = Vec::<u8>::new();
    let mut suppress = ScanSuppress::default();
    let rules = ScanRules {
        max_candidates,
        ..ScanRules::default()
    };

    loop {
        // A pipe hands out a few KiB per read: whole chunks are collected.
        let mut scan = Vec::with_capacity(OVERLAP_SIZE + CHUNK_SIZE);
        scan.extend_from_slice(&overlap);
        let read = reader
            .by_ref()
            .take(CHUNK_SIZE as u64)
            .read_to_end(&mut scan)
            .map_err(|err| format!("failed to read carve source: {err}"))?;
        if read == 0 {
            break;
        }
        let scan_start = offset.saturating_sub(overlap.len() as u64);
        scan_buffer_state(&scan, scan_start, offset, &mut hits, &mut suppress, &rules);
        if video_hit_count(&hits) >= rules.max_candidates {
            truncate_video_hits(&mut hits, rules.max_candidates);
            break;
        }

        overlap.clear();
        let keep = OVERLAP_SIZE.min(scan.len());
        overlap.extend_from_slice(&scan[scan.len() - keep..]);
        offset = offset.saturating_add(read as u64);
    }

    Ok(hits)
}

/// Appends a hit in offset order. Positions ascend within a buffer, and
/// the chunk overlap re-scans the last bytes of the previous one, so a
/// hit at or before the latest offset is either a duplicate (dropped) or
/// a late find (a signature whose lookahead the previous buffer lacked)
/// that slots in a few places back. Returns whether it was new.
pub(super) fn push_hit(hits: &mut Vec<CarveHit>, hit: CarveHit) -> bool {
    let mut at = hits.len();
    while at > 0 && hits[at - 1].offset > hit.offset {
        at -= 1;
    }
    if at > 0 && hits[at - 1].offset == hit.offset {
        return false;
    }
    hits.insert(at, hit);
    true
}

#[cfg(test)]
pub(super) fn scan_buffer(
    scan: &[u8],
    scan_start: u64,
    current_chunk_start: u64,
    hits: &mut Vec<CarveHit>,
) {
    scan_buffer_state(
        scan,
        scan_start,
        current_chunk_start,
        hits,
        &mut ScanSuppress::default(),
        &ScanRules::default(),
    );
}

/// A PS pack's length is only known once its PES packets are parsed, so a
/// chain is split this far before `segment_bytes`; a pack longer than
/// this (a 64 KiB PES is the format's maximum) only gets the ordinary
/// max_bytes truncation note.
const PS_SEGMENT_MARGIN: u64 = 256 * 1024;

/// Whether a chain being followed expects its next unit at `absolute`
/// (`expect` 0 means no chain; offset 0 can never be expected since a
/// chain starts before the unit it expects).
fn chain_expects(expect: u64, absolute: u64) -> bool {
    expect != 0 && expect == absolute
}

/// Whether any signature of [`scan_buffer_state`] can start at `index`:
/// almost no position passes, so the full rules run on a few bytes only.
/// Must accept every position those rules act on.
fn may_start(scan: &[u8], index: usize) -> bool {
    let Some(head) = scan.get(index..index + 8) else {
        return true;
    };
    let ts_sync = |at: usize| scan.get(at) == Some(&0x47);
    let own = match head[0] {
        0 => head[1] == 0 && (head[2] == 1 || (head[2] == 0 && head[3] == 1)),
        0xff => head[1] == 0xd8,
        0x1a => head[1] == 0x45,
        0x47 => ts_sync(index + 188),
        b'R' => head[1] == b'I',
        b'D' => head[1] == b'H',
        b'I' => head[1] == b'M',
        _ => false,
    };
    // An MP4 box type or the sync byte of an M2TS packet comes fourth.
    own || match head[4] {
        0x47 => ts_sync(index + 4 + 192),
        b'f' | b'm' => matches!(&head[4..], b"ftyp" | b"moov" | b"mdat"),
        _ => false,
    }
}

/// Header length of an MPEG program-stream pack starting at `at`, when the
/// bytes there form one: MPEG-2 (`01` marker, 14 bytes + stuffing) or
/// MPEG-1 (`0010` marker, 12 bytes). `None` when they do not; `Err(())`
/// when the buffer ends before the header can be judged.
pub(super) fn ps_pack_header_len(scan: &[u8], at: usize) -> Result<Option<u64>, ()> {
    let Some(&marker) = scan.get(at + 4) else {
        return Err(());
    };
    if marker & 0xC4 == 0x44 {
        let Some(&stuffing) = scan.get(at + 13) else {
            return Err(());
        };
        return Ok(Some(14 + u64::from(stuffing & 7)));
    }
    if marker & 0xF1 == 0x21 {
        return Ok(Some(12));
    }
    Ok(None)
}

pub(super) fn scan_buffer_state(
    scan: &[u8],
    scan_start: u64,
    current_chunk_start: u64,
    hits: &mut Vec<CarveHit>,
    suppress: &mut ScanSuppress,
    rules: &ScanRules,
) {
    let overlap_len = current_chunk_start.saturating_sub(scan_start);
    for index in 0..scan.len() {
        let absolute = scan_start + index as u64;
        if absolute < current_chunk_start.saturating_sub(OVERLAP_SIZE as u64) {
            continue;
        }
        if !chain_expects(suppress.mp4_expect, absolute) && !may_start(scan, index) {
            continue;
        }
        // Chains (DHAV frames, PS packs, TS packet runs) split into
        // candidates of at most `segment_bytes` so a recording longer than
        // --max-bytes is carved whole in consecutive pieces instead of
        // losing everything past the first cap: the unit that would cross
        // the limit starts the next candidate.
        let since_segment = absolute.saturating_sub(suppress.segment_start);
        let segment_due =
            |unit_len: u64| since_segment.saturating_add(unit_len) > rules.segment_bytes;

        // Inside a RIFF-declared container span (E3) only the
        // fragment-prone signatures (Annex-B anchors, JPEG, MPEG-PS/TS
        // runs) are suppressed — those are the container's own payload
        // and would flood `hits`. Container signatures with a real file
        // header (MP4 ftyp, RIFF AVI, DHAV, IMKH, EBML) are still emitted,
        // tagged `nested_in` = the span's RIFF offset: a false or
        // oversized RIFF size field (capped at MAX_RIFF_CLAIM_BYTES) must
        // not blind the scan to unrelated files inside that span. Spans
        // are recorded so the carve can report them and withhold
        // `scan_complete` where suppressed bytes were never carved.
        let embedded = absolute < suppress.embedded_until;
        let nested_in = if embedded {
            suppress.spans.last().map(|(start, _)| *start)
        } else {
            None
        };
        let container_hit = |offset: u64, signature: &str, extension: &str| CarveHit {
            offset,
            signature: signature.to_string(),
            extension: extension.to_string(),
            nested_in,
        };
        // MP4: an ftyp box is always a candidate. The top-level box chain
        // is then followed at scan time (`mp4_expect` is where the next
        // box header is due, like the PS chain), so the file's own moov
        // and mdat are not candidates and fragment signatures inside its
        // boxes are payload. A file without ftyp (QuickTime-style layout,
        // or a head whose ftyp cluster is gone) is anchored on a `moov`
        // whose first child is the mandatory mvhd (108 or 120 bytes) or
        // on an `mdat` box; the mdat anchor is weak (four bytes of
        // entropy) and is kept at carve time only when the box walk from
        // it reaches a moov. The chain ends before a box that starts
        // another file (second moov, ftyp, or mdat after moov and mdat
        // unless moof made the file fragmented): that box is a fresh
        // anchor.
        if absolute >= suppress.mp4_seen_until
            && let Some(typ) = scan.get(index + 4..index + 8)
            && typ.iter().all(|b| (0x20..=0x7e).contains(b))
        {
            let size32 = u32::from_be_bytes([
                scan[index],
                scan[index + 1],
                scan[index + 2],
                scan[index + 3],
            ]);
            // Declared box size when the chain can follow it: 64-bit sizes
            // need 8 more bytes (the overlap sees them next time), size 0
            // ("to end of file") and sizes past the claim cap end the chain.
            let size = match size32 {
                0 => Some(None),
                1 => scan.get(index + 8..index + 16).map(|b| {
                    let large = u64::from_be_bytes(b.try_into().unwrap());
                    (16..=MAX_RIFF_CLAIM_BYTES)
                        .contains(&large)
                        .then_some(large)
                }),
                s if u64::from(s) <= MAX_RIFF_CLAIM_BYTES => Some(Some(u64::from(s))),
                _ => Some(None),
            };
            if let Some(size) = size {
                let at_expect = chain_expects(suppress.mp4_expect, absolute);
                let seen = suppress.mp4_seen;
                let another_file = match typ {
                    b"ftyp" => seen != 0,
                    b"moov" => seen & MP4_SEEN_MOOV != 0,
                    b"mdat" => {
                        seen & (MP4_SEEN_MOOV | MP4_SEEN_MDAT) == (MP4_SEEN_MOOV | MP4_SEEN_MDAT)
                            && seen & MP4_SEEN_MOOF == 0
                    }
                    _ => false,
                };
                let continues = at_expect && !another_file && (size32 >= 8 || size32 <= 1);
                let anchor = match typ {
                    b"ftyp" => Some("mp4-ftyp"),
                    b"moov"
                        if scan.get(index + 12..index + 16) == Some(b"mvhd")
                            && size.is_some_and(|s| s >= 16)
                            && scan
                                .get(index + 8..index + 12)
                                .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
                                .is_some_and(|mvhd| mvhd == 108 || mvhd == 120) =>
                    {
                        Some("mp4-moov")
                    }
                    b"mdat" if size32 == 1 || size32 >= 16 => Some("mp4-mdat"),
                    _ => None,
                };
                if continues {
                    suppress.mp4_seen_until = absolute + 1;
                    match size {
                        Some(size) => {
                            suppress.mp4_expect = absolute + size;
                            suppress.chain_until = suppress.chain_until.max(absolute + size);
                        }
                        None => suppress.mp4_expect = 0,
                    }
                    suppress.mp4_seen |= match typ {
                        b"moov" => MP4_SEEN_MOOV,
                        b"mdat" => MP4_SEEN_MDAT,
                        b"moof" => MP4_SEEN_MOOF,
                        _ => 0,
                    };
                } else if let Some(signature) = anchor {
                    push_hit(hits, container_hit(absolute, signature, "mp4"));
                    suppress.mp4_seen_until = absolute + 1;
                    suppress.mp4_seen = match typ {
                        b"ftyp" => MP4_SEEN_FTYP,
                        b"moov" => MP4_SEEN_MOOV,
                        _ => MP4_SEEN_MDAT,
                    };
                    match size {
                        Some(size) => {
                            suppress.mp4_expect = absolute + size;
                            // A lone mdat header is no proof of a file: what lies
                            // behind it may be another stream.
                            if signature != "mp4-mdat" {
                                suppress.chain_until = suppress.chain_until.max(absolute + size);
                            }
                        }
                        None => suppress.mp4_expect = 0,
                    }
                } else if at_expect {
                    // A box that starts another file but is no anchor
                    // (free, skip...): the chain ends here.
                    suppress.mp4_seen_until = absolute + 1;
                    suppress.mp4_expect = 0;
                    suppress.mp4_seen = 0;
                }
            }
        } else if absolute >= suppress.mp4_seen_until
            && chain_expects(suppress.mp4_expect, absolute)
        {
            // Where a box header was due there is none: the chain ended.
            suppress.mp4_expect = 0;
            suppress.mp4_seen = 0;
        }
        // A RIFF header re-seen in the chunk overlap is the one that opened
        // its own span — never a hit nested inside itself.
        let span_owner = suppress
            .spans
            .binary_search_by_key(&absolute, |(start, _)| *start)
            .is_ok();
        if scan.get(index..index + 4) == Some(b"RIFF")
            && scan.get(index + 8..index + 11) == Some(b"AVI")
            && !span_owner
        {
            push_hit(hits, container_hit(absolute, "riff-avi", "avi"));
            // The RIFF header declares its own file extent: the size
            // field counts bytes after it, so the payload ends at
            // absolute + 8 + declared. Fragment signatures inside that
            // span are this container's payload — suppress them at scan
            // time or embedded SPS anchors/JPEG thumbnails flood `hits`
            // and exhaust the candidate cap. The strict "AVI " check keeps
            // suppression off weaker near-matches, and a nested RIFF never
            // widens the outer claim.
            if !embedded && scan.get(index + 8..index + 12) == Some(b"AVI ") {
                let declared = scan
                    .get(index + 4..index + 8)
                    .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as u64)
                    .unwrap_or(0);
                if declared > 8 {
                    let end = absolute + 8 + declared.min(MAX_RIFF_CLAIM_BYTES);
                    suppress.embedded_until = suppress.embedded_until.max(end);
                    suppress.spans.push((absolute, end));
                }
            }
        }
        // Dahua DHAV: every frame carries this header, so a DVR recording
        // is a chain of them — one hit per chain start (no `dhav` footer of
        // a previous frame right before it), plus one per segment_bytes of
        // a long chain, aligned to a key frame when one comes in time.
        // Fragment signatures inside a frame are its payload.
        if scan.get(index..index + 4) == Some(b"DHAV")
            && let Some(&kind) = scan.get(index + 4)
            && matches!(kind, 0xF0 | 0xF1 | 0xFC | 0xFD)
            && let Some(len) = scan
                .get(index + 12..index + 16)
                .map(|b| u64::from(u32::from_le_bytes([b[0], b[1], b[2], b[3]])))
            && (24..=MAX_DHAV_FRAME).contains(&len)
            && (index >= 8 || overlap_len == 0)
        {
            suppress.chain_until = suppress.chain_until.max(absolute + len);
            let mid_chain = index >= 8 && &scan[index - 8..index - 4] == b"dhav";
            let key_due = kind == 0xFD && since_segment >= rules.segment_bytes / 4 * 3;
            if !mid_chain || segment_due(len) || key_due {
                push_hit(hits, container_hit(absolute, "dahua-dhav", "dav"));
                suppress.segment_start = absolute;
            }
        }
        if scan.get(index..index + 4) == Some(b"IMKH") {
            push_hit(hits, container_hit(absolute, "hikvision-imkh", "mpg"));
        }
        // JPEG stills: dashcam snapshots / embedded thumbnails —
        // thumbnails inside a declared container span or a frame/pack
        // chain are payload. SOI must be followed by a real first marker
        // (APPn, DQT, SOFn, DHT, DRI, COM): three bytes alone match once
        // per 16 MiB of random data. Stills have their own budget.
        if scan.get(index..index + 3) == Some(&[0xff, 0xd8, 0xff][..])
            && scan[index + 3..]
                .iter()
                .find(|&&byte| byte != 0xff)
                .is_some_and(|m| matches!(m, 0xC0..=0xCF | 0xDB | 0xDD | 0xE0..=0xEF | 0xFE))
            && absolute >= suppress.embedded_until
            && absolute >= suppress.chain_until
        {
            if suppress.image_hits >= rules.max_image_candidates {
                suppress.image_limit_reached = true;
            } else if push_hit(
                hits,
                CarveHit {
                    offset: absolute,
                    signature: "jpeg".to_string(),
                    extension: "jpg".to_string(),
                    nested_in: None,
                },
            ) {
                suppress.image_hits += 1;
            }
        }
        // MPEG program stream (DVR exports): a chain of packs, each a
        // pack header (00 00 01 BA) followed by PES packets that declare
        // their length. The chain is followed at scan time — `ps_expect`
        // is where the next start code must be — so a pack header where
        // the previous packet ended is mid-stream, not a candidate, and
        // start codes inside a payload are ignored. One hit per chain
        // start plus one per segment_bytes. Positions below
        // `ps_seen_until` were handled by the previous chunk (overlap).
        // Pack starts inside a declared container span are payload, not
        // candidates — AVI payloads can carry PS/TS fragments.
        if scan.get(index..index + 3) == Some(&[0, 0, 1][..])
            && absolute >= suppress.ps_seen_until
            && let Some(&stream_id) = scan.get(index + 3)
        {
            let at_expect = chain_expects(suppress.ps_expect, absolute);
            if stream_id == 0xBA {
                match ps_pack_header_len(scan, index) {
                    // The header runs past this buffer: the next chunk's
                    // overlap sees it whole.
                    Err(()) => {}
                    Ok(None) => {
                        suppress.ps_seen_until = absolute + 1;
                        if at_expect {
                            suppress.ps_expect = 0;
                        }
                    }
                    Ok(Some(header_len)) => {
                        suppress.ps_seen_until = absolute + 1;
                        suppress.ps_expect = absolute + header_len;
                        suppress.chain_until = suppress.chain_until.max(absolute + header_len);
                        if (!at_expect || segment_due(PS_SEGMENT_MARGIN))
                            && absolute >= suppress.embedded_until
                        {
                            push_hit(
                                hits,
                                CarveHit {
                                    offset: absolute,
                                    signature: "mpeg-ps".to_string(),
                                    extension: "mpg".to_string(),
                                    nested_in: None,
                                },
                            );
                            suppress.segment_start = absolute;
                        }
                    }
                }
            } else if at_expect {
                if stream_id == 0xB9 {
                    // Program end code closes the chain.
                    suppress.ps_seen_until = absolute + 4;
                    suppress.ps_expect = 0;
                    suppress.chain_until = suppress.chain_until.max(absolute + 4);
                } else if stream_id >= 0xBB {
                    if let Some(len) = scan
                        .get(index + 4..index + 6)
                        .map(|b| u64::from(u16::from_be_bytes([b[0], b[1]])))
                    {
                        suppress.ps_seen_until = absolute + 1;
                        if len == 0 {
                            suppress.ps_expect = 0;
                        } else {
                            suppress.ps_expect = absolute + 6 + len;
                            suppress.chain_until = suppress.chain_until.max(absolute + 6 + len);
                        }
                    }
                } else {
                    suppress.ps_seen_until = absolute + 1;
                    suppress.ps_expect = 0;
                }
            }
        }
        // EBML header — Matroska/WebM containers. Inside a declared AVI
        // span it is emitted as a nested candidate (see above).
        if scan.get(index..index + 4) == Some(&[0x1a, 0x45, 0xdf, 0xa3][..]) {
            push_hit(hits, container_hit(absolute, "ebml-mkv", "mkv"));
        }
        // MPEG-TS: 188-byte packets with a 0x47 sync byte. Require 3 more
        // syncs ahead (kills random 0x47 noise) and none 188 bytes behind
        // (a sync behind means mid-run — the run start was already emitted).
        // index < 188 can't see the previous sync, so those positions are
        // only trusted at file start (no overlap); runs whose start lands
        // inside the overlap are emitted there by the same rule because the
        // previous chunk already had their full lookahead.
        // A run longer than segment_bytes gets a hit at the first
        // packet boundary past the limit (mid-run, so the previous
        // segment ends exactly there).
        //
        // BDAV/M2TS (AVCHD camcorders, Blu-ray) wraps each TS packet in a
        // 4-byte arrival timestamp: 192-byte stride, sync at +4. The two
        // strides never match the same bytes (the other stride's sync
        // position falls inside a packet header or timestamp).
        //
        // Timestamp bytes change slowly, so one of them reads 0x47 for
        // dozens of packets in a row and would pass as a sync column in a
        // shifted phase; every probed header must therefore also look
        // like a TS header (transport_error_indicator clear, adaptation
        // field control not the reserved 00), and the column 4 bytes
        // after the sync may not be 0x47 throughout (that is the real
        // sync seen from the timestamp's first byte).
        for (stride, sync_at, signature, extension) in [
            (188usize, 0usize, "mpegts-sync", "ts"),
            (192, 4, "m2ts-sync", "m2ts"),
        ] {
            let header_ok = |sync: usize| {
                scan.get(sync) == Some(&0x47)
                    && scan.get(sync + 1).is_some_and(|b| b & 0x80 == 0)
                    && scan.get(sync + 3).is_some_and(|b| b & 0x30 != 0)
            };
            let aligned = (0..4).all(|packet| header_ok(index + sync_at + packet * stride))
                && !(0..4)
                    .all(|packet| scan.get(index + sync_at + packet * stride + 4) == Some(&0x47));
            if !aligned {
                continue;
            }
            suppress.chain_until = suppress.chain_until.max(absolute + (4 * stride) as u64);
            // The previous packet's sync byte sits `stride` before this
            // one's; index < 188 cannot see it and is only trusted at file
            // start (the previous chunk judged those positions).
            let previous_sync = index + sync_at >= stride;
            let run_start = if previous_sync {
                scan[index + sync_at - stride] != 0x47
            } else {
                overlap_len == 0
            };
            let mid_run = previous_sync && !run_start;
            if (run_start || (mid_run && segment_due(stride as u64)))
                && absolute >= suppress.embedded_until
            {
                push_hit(
                    hits,
                    CarveHit {
                        offset: absolute,
                        signature: signature.to_string(),
                        extension: extension.to_string(),
                        nested_in: None,
                    },
                );
                suppress.segment_start = absolute;
            }
        }
        // Annex-B elementary streams: dashcams write raw H.264/H.265 to
        // in-progress temp files, and overwritten/deleted recording bodies
        // survive only as headerless stream runs — no container signature
        // exists to find them. Anchor on SPS (0x67) or H.265 VPS/SPS
        // (0x40/0x42) and require another start code within 512 bytes.
        // Anchors inside a RIFF-declared payload are suppressed here at
        // scan time; anchors inside spans of other containers and
        // mid-stream re-anchors are suppressed at carve time, and
        // consecutive anchors within ANNEXB_COALESCE_BYTES are one
        // stream — a mid-run anchor can never yield a distinct artifact
        // because every anchor's extent runs to the next container hit.
        //
        // Start codes come in two lengths: 00 00 00 01 and 00 00 01 (TS
        // muxers and some recorders write the short form everywhere). A
        // short code is one only when the byte before it is not 00,
        // otherwise it is the tail of a long one already handled.
        let long_code = scan.get(index..index + 4) == Some(&[0, 0, 0, 1][..]);
        let short_code = !long_code
            && scan.get(index..index + 3) == Some(&[0, 0, 1][..])
            && (if index > 0 {
                scan[index - 1] != 0
            } else {
                overlap_len == 0
            });
        if (long_code || short_code)
            && absolute >= suppress.embedded_until
            && absolute >= suppress.chain_until
            && absolute >= suppress.annexb_next_emit
        {
            let code_len = if long_code { 4 } else { 3 };
            let nal = scan.get(index + code_len).copied().unwrap_or(0);
            let (signature, extension) = match nal {
                0x67 => ("h264-annexb", "h264"),
                0x40 | 0x42 => ("h265-annexb", "h265"),
                _ => ("", ""),
            };
            if !signature.is_empty() {
                let lookahead_end = (index + code_len + 513).min(scan.len());
                let has_second = scan
                    .get(index + code_len + 1..lookahead_end)
                    .map(|tail| tail.windows(3).any(|w| w == [0, 0, 1]))
                    .unwrap_or(false);
                if has_second {
                    push_hit(
                        hits,
                        CarveHit {
                            offset: absolute,
                            signature: signature.to_string(),
                            extension: extension.to_string(),
                            nested_in: None,
                        },
                    );
                    suppress.annexb_next_emit = absolute + ANNEXB_COALESCE_BYTES;
                }
            }
        }
    }
}
