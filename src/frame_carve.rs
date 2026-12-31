//! Frame-run carving: video frames whose container header is gone.
//!
//! Signature carving only finds clips whose first bytes survived (an MP4
//! `ftyp`, an AVI `RIFF`). On a dashcam card most deleted footage is not
//! like that: the head cluster was reused, the clip was fragmented across
//! channels, or a format-free recorder overwrote a preallocated file from
//! its start and left an older recording behind the new one. The frames
//! themselves are still there, and both containers dashcams use store
//! them as a chain of self-sized units:
//!
//! * AVI `movi` chunks — `00dc`/`01wb`… + little-endian size, word aligned;
//! * MP4 `mdat` samples — length-prefixed H.264/H.265 NAL units, checked
//!   against a healthy MP4 of the same card (slice header, PPS id).
//!
//! [`FrameScanner`] follows such chains through a byte stream in one pass
//! (fed alongside the signature scan) and reports each run long enough to
//! be footage. A run is rebuilt into a playable file with a reference
//! header ([`crate::video_repair`]).

use crate::video_repair::{AvccProbe, INBAND_PEEK, VideoConfig, inband_config};

/// Video slices needed to recognise a run (one per frame on many cameras).
pub const MIN_VIDEO_FRAMES: u64 = 30;
/// The same for AVI chunks: each one names the place of the next, so a
/// short chain is footage already. Between the files of a dashcam often
/// less than a second is left.
const MIN_AVI_FRAMES: u64 = 10;
/// Bytes a chain may take to reach them; they are held in memory until then.
const MAX_UNPROVEN_BYTES: u64 = 128 * 1024 * 1024;
/// Largest AVI chunk accepted (a 4K I-frame stays well below).
const MAX_AVI_CHUNK: u64 = 8 * 1024 * 1024;

/// What a run is made of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunKind {
    AviChunks,
    AvccNals,
}

/// A chain of frames found in the stream: `[start, end)` stream offsets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameRun {
    pub kind: RunKind,
    pub start: u64,
    pub end: u64,
    pub units: u64,
    /// Keep the detection threshold independent of slices per picture.
    video_units: u64,
    pub video_frames: u64,
    /// NAL runs: recognised with an H.265 configuration.
    pub hevc: bool,
}

impl FrameRun {
    /// Long enough to be footage.
    fn proven(&self) -> bool {
        self.video_units
            >= match self.kind {
                RunKind::AviChunks => MIN_AVI_FRAMES,
                RunKind::AvccNals => MIN_VIDEO_FRAMES,
            }
    }
}

impl FrameRun {
    /// Carve signature: the kind, with the codec for NAL runs.
    pub fn signature(&self) -> &'static str {
        match (self.kind, self.hevc) {
            (RunKind::AviChunks, _) => "avi-frames",
            (RunKind::AvccNals, false) => "h264-frames",
            (RunKind::AvccNals, true) => "h265-frames",
        }
    }

    /// File extension of the raw run: not a playable container, so not
    /// a container's extension.
    pub fn extension(&self) -> &'static str {
        match (self.kind, self.hevc) {
            (RunKind::AviChunks, _) => "movi",
            (RunKind::AvccNals, false) => "avcc",
            (RunKind::AvccNals, true) => "hvcc",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnitKind {
    PictureStart,
    MoreSlices,
    Other,
}

/// One unit check: `(unit length, role in the video)`.
trait UnitCheck {
    /// Bytes needed from a unit's first byte to judge it.
    fn peek(&self) -> usize;
    /// First offset in `data` where a unit may start, by a cheap test that
    /// holds for every unit [`UnitCheck::unit`] accepts.
    fn find_start(&self, data: &[u8]) -> Option<usize>;
    fn kind(&self) -> RunKind;
    /// NAL runs: whether the configuration is H.265.
    fn hevc(&self) -> bool {
        false
    }
    fn unit(&self, head: &[u8], starting: bool) -> Option<(u64, UnitKind)>;
    /// Bytes after a unit of `len` that may be padding: writers disagree
    /// whether an odd AVI chunk gets one.
    fn maybe_padding(&self, _len: u64) -> u64 {
        0
    }
    /// Foreign bytes a chain may skip and continue after (0: none).
    fn max_gap(&self) -> u64 {
        0
    }
    /// The picture number a video unit carries, when the format has one.
    fn order(&self, _head: &[u8]) -> Option<u32> {
        None
    }
    /// Whether a picture start found across a gap continues the numbering
    /// after `last`.
    fn continues(&self, _last: Option<u32>, _head: &[u8]) -> bool {
        true
    }
}

struct AviCheck;

impl UnitCheck for AviCheck {
    fn peek(&self) -> usize {
        8
    }
    /// Chunks are word aligned within their file, but a scan region can
    /// start anywhere (a file's tail), so every offset is tried.
    fn find_start(&self, data: &[u8]) -> Option<usize> {
        data.windows(4).position(|id| {
            matches!(id[2], b'd' | b'w') && id[0].is_ascii_digit() && id[1].is_ascii_digit()
        })
    }
    fn kind(&self) -> RunKind {
        RunKind::AviChunks
    }
    fn unit(&self, head: &[u8], starting: bool) -> Option<(u64, UnitKind)> {
        let id = head.get(..4)?;
        let size = u32::from_le_bytes(head.get(4..8)?.try_into().ok()?) as u64;
        let stream = id[0].is_ascii_digit() && id[1].is_ascii_digit();
        let video = stream && matches!(&id[2..4], b"dc" | b"db");
        let audio = stream && &id[2..4] == b"wb";
        // Index, padding and side-data chunks (GPS / sensor text between the
        // frames) continue a chain but never start one.
        let filler = !starting
            && ((&id[..2] == b"ix" && id[2].is_ascii_digit())
                || id == b"JUNK"
                || (stream && matches!(&id[2..4], b"tx" | b"st" | b"pc")));
        if !(video || audio || filler) || size == 0 || size > MAX_AVI_CHUNK {
            return None;
        }
        let kind = if video {
            UnitKind::PictureStart
        } else {
            UnitKind::Other
        };
        Some((8 + size, kind))
    }
    fn maybe_padding(&self, len: u64) -> u64 {
        len & 1
    }
}

struct AvccCheck(AvccProbe);

impl UnitCheck for AvccCheck {
    fn peek(&self) -> usize {
        AvccProbe::PEEK
    }
    fn find_start(&self, data: &[u8]) -> Option<usize> {
        self.0.find_start(data)
    }
    fn kind(&self) -> RunKind {
        RunKind::AvccNals
    }
    fn hevc(&self) -> bool {
        self.0.is_hevc()
    }
    fn unit(&self, head: &[u8], starting: bool) -> Option<(u64, UnitKind)> {
        self.0.unit(head, starting)
    }
    /// MP4 interleaves each video sample (or second) with an audio chunk:
    /// the chain picks up at the next picture start after it.
    fn max_gap(&self) -> u64 {
        512 * 1024
    }
    fn order(&self, head: &[u8]) -> Option<u32> {
        self.0.order(head)
    }
    fn continues(&self, last: Option<u32>, head: &[u8]) -> bool {
        self.0.continues(last, head)
    }
}

enum Mode {
    /// Testing positions from here for a chain start.
    Search(u64),
    /// Inside a chain; the next unit header is here.
    Follow { next: u64, run: FrameRun },
    /// The chain broke at `from`; looking for the next picture start at
    /// `pos` (up to [`UnitCheck::max_gap`] past `from`).
    Gap { from: u64, pos: u64, run: FrameRun },
}

struct Tracker {
    check: Box<dyn UnitCheck + Send>,
    mode: Mode,
    /// Largest video unit of the current run: a picture start found
    /// across a gap may not be much larger (a false match in audio bytes
    /// reads a random length and would swallow the frames after it).
    largest: u64,
    /// Picture number of the run's last video unit.
    last_order: Option<u32>,
    /// [`UnitCheck::maybe_padding`] of the last unit, not skipped yet.
    padding: u64,
}

/// Floor of the size a picture start across a gap may have.
const GAP_UNIT_FLOOR: u64 = 512 * 1024;

/// Where the search goes on after `run` closed at `at`: a run too short
/// to be footage may have started on a false match, so its own bytes are
/// searched again.
fn search_from(run: &FrameRun, at: u64) -> u64 {
    if run.proven() { at } else { run.start + 1 }
}

impl Tracker {
    fn new(check: Box<dyn UnitCheck + Send>, from: u64) -> Self {
        Self {
            check,
            mode: Mode::Search(from),
            largest: 0,
            last_order: None,
            padding: 0,
        }
    }
}

/// Codec configurations taken from one stream.
const MAX_INBAND_CONFIGS: usize = 8;

/// A [`FrameScanner`] that also learns codec configurations from the
/// parameter sets inside the stream, so footage is found without any
/// healthy video of the same camera.
pub(crate) struct FootageScanner {
    scanner: FrameScanner,
    /// Bytes looked at but not yet fed: a configuration is known before its
    /// first frame reaches the scanner.
    held: Vec<u8>,
    held_at: u64,
    learned: Vec<VideoConfig>,
}

impl FootageScanner {
    /// The first byte fed is stream offset `offset`.
    pub(crate) fn new(avcc: impl IntoIterator<Item = AvccProbe>, offset: u64) -> Self {
        Self {
            scanner: FrameScanner::new(avcc).starting_at(offset),
            held: Vec::new(),
            held_at: offset,
            learned: Vec::new(),
        }
    }

    pub(crate) fn feed(&mut self, bytes: &[u8]) {
        self.held.extend_from_slice(bytes);
        self.learn();
        self.release(self.held.len().saturating_sub(INBAND_PEEK));
    }

    /// Every run long enough to be footage, in order, none overlapping:
    /// of two readings of the same bytes the one with more frames.
    pub(crate) fn finish(mut self) -> Vec<FrameRun> {
        self.release(self.held.len());
        let mut out: Vec<FrameRun> = Vec::new();
        for run in self.scanner.finish() {
            match out.last_mut() {
                Some(last) if run.start < last.end => {
                    if run.video_frames > last.video_frames {
                        *last = run;
                    }
                }
                _ => out.push(run),
            }
        }
        out
    }

    fn learn(&mut self) {
        for at in 0..self.held.len() {
            if self.learned.len() >= MAX_INBAND_CONFIGS {
                return;
            }
            if let Some(config) = inband_config(&self.held[at..])
                && !self.learned.contains(&config)
            {
                self.scanner
                    .track(AvccProbe::new(&config), self.held_at + at as u64);
                self.learned.push(config);
            }
        }
    }

    fn release(&mut self, count: usize) {
        self.scanner.feed(&self.held[..count]);
        self.held.drain(..count);
        self.held_at += count as u64;
    }
}

/// Non-picture units allowed before the first picture. A validated HEVC
/// VPS/SPS/PPS sequence counts as one, leaving room for prefix SEIs.
const LEAD_UNITS: usize = 4;

/// Follows AVI-chunk and AVCC-NAL chains (one tracker per codec
/// configuration given) through a byte stream fed in order.
pub struct FrameScanner {
    trackers: Vec<Tracker>,
    /// Buffered stream bytes; `buffer[0]` is stream offset `base`.
    buffer: Vec<u8>,
    base: u64,
    runs: Vec<FrameRun>,
}

impl FrameScanner {
    /// AVI chunks always; AVCC NAL units for every configuration in
    /// `avcc` (a healthy MP4 of the same card, or an assumed one).
    pub(crate) fn new(avcc: impl IntoIterator<Item = AvccProbe>) -> Self {
        let mut trackers = vec![Tracker::new(Box::new(AviCheck), 0)];
        trackers.extend(
            avcc.into_iter()
                .map(|probe| Tracker::new(Box::new(AvccCheck(probe)), 0)),
        );
        Self {
            trackers,
            buffer: Vec::new(),
            base: 0,
            runs: Vec::new(),
        }
    }

    /// The first byte fed is stream offset `offset` (a resumed scan).
    pub(crate) fn starting_at(mut self, offset: u64) -> Self {
        self.base = offset;
        for tracker in &mut self.trackers {
            tracker.mode = Mode::Search(offset);
        }
        self
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        self.buffer.extend_from_slice(bytes);
        self.advance(false);
        self.trim();
    }

    /// Ends the stream; returns every run long enough to be footage.
    pub fn finish(mut self) -> Vec<FrameRun> {
        self.advance(true);
        let mut runs = self.runs;
        runs.sort_by_key(|run| run.start);
        runs
    }

    /// Follows NAL units of one more configuration from stream offset
    /// `from` on (not yet fed).
    fn track(&mut self, probe: AvccProbe, from: u64) {
        self.trackers
            .push(Tracker::new(Box::new(AvccCheck(probe)), from));
    }

    /// Earliest stream offset a tracker still needs.
    fn pending_from(&self) -> u64 {
        self.trackers
            .iter()
            .map(|tracker| match &tracker.mode {
                Mode::Search(pos) => *pos,
                // A run too short to be footage is searched again from its
                // start when it breaks (see `search_from`).
                Mode::Follow { run, .. } | Mode::Gap { run, .. } if !run.proven() => run.start,
                Mode::Follow { next, .. } => *next,
                // A failed gap restarts the search at `from`.
                Mode::Gap { from, .. } => *from,
            })
            .min()
            .unwrap_or(self.end())
            .min(self.end())
    }

    /// `at` follows the first non-picture unit at `start`. Require a
    /// strictly checked picture start (`None`: more bytes needed).
    fn leads_to_picture(
        &self,
        check: &dyn UnitCheck,
        start: u64,
        mut at: u64,
        eof: bool,
    ) -> Option<bool> {
        let peek = check.peek();
        for i in 0..LEAD_UNITS + 2 {
            // Only look past the usual limit for a complete parameter-set
            // sequence, not arbitrary chains of plausible non-picture NALs.
            if i == LEAD_UNITS
                && !(check.hevc()
                    && inband_config(&self.buffer[(start - self.base) as usize..])
                        .is_some_and(|config| config.hevc))
            {
                return Some(false);
            }
            if at + peek as u64 > self.end() {
                return if eof { Some(false) } else { None };
            }
            match check.unit(self.peek(at, peek), true) {
                Some((_, UnitKind::PictureStart)) => return Some(true),
                Some((len, _)) => at += len,
                None => return Some(false),
            }
        }
        Some(false)
    }

    fn end(&self) -> u64 {
        self.base + self.buffer.len() as u64
    }

    fn peek(&self, at: u64, len: usize) -> &[u8] {
        if at < self.base || at + len as u64 > self.end() {
            return &[];
        }
        let from = (at - self.base) as usize;
        &self.buffer[from..from + len]
    }

    fn advance(&mut self, eof: bool) {
        let end = self.end();
        for index in 0..self.trackers.len() {
            loop {
                let check = &self.trackers[index].check;
                let peek = check.peek();
                match &self.trackers[index].mode {
                    // No footage in that much data: a chain of look-alikes.
                    Mode::Follow { next, run }
                        if !run.proven() && *next - run.start > MAX_UNPROVEN_BYTES =>
                    {
                        self.trackers[index].mode = Mode::Search(*next);
                    }
                    Mode::Follow { next, run } => {
                        let next = *next;
                        if next >= end || (!eof && next + peek as u64 > end) {
                            if eof {
                                let mut run = run.clone();
                                run.end = run.end.min(end);
                                self.close(run);
                                self.trackers[index].mode = Mode::Search(end);
                            }
                            break;
                        }
                        let padding = self.trackers[index].padding;
                        // PEEK bounds header parsing, not the minimum NAL size.
                        // At EOF a shorter lookahead can still hold complete units.
                        let head = self.peek(next, peek.min((end - next) as usize));
                        match check
                            .unit(head, false)
                            .filter(|(len, _)| head.len() == peek || *len <= end - next)
                        {
                            None if padding > 0 => {
                                let tracker = &mut self.trackers[index];
                                tracker.padding = 0;
                                if let Mode::Follow { next, .. } = &mut tracker.mode {
                                    *next += padding;
                                }
                            }
                            Some((len, kind)) => {
                                let video = kind != UnitKind::Other;
                                let padding = check.maybe_padding(len);
                                let order = if video { check.order(head) } else { None };
                                let tracker = &mut self.trackers[index];
                                tracker.padding = padding;
                                if video {
                                    tracker.largest = tracker.largest.max(len);
                                    tracker.last_order = order.or(tracker.last_order);
                                }
                                if let Mode::Follow { next, run } = &mut tracker.mode {
                                    run.units += 1;
                                    run.video_units += u64::from(video);
                                    run.video_frames += u64::from(kind == UnitKind::PictureStart);
                                    run.end = *next + len;
                                    *next += len;
                                }
                            }
                            None if check.max_gap() > 0 => {
                                let run = run.clone();
                                self.trackers[index].mode = Mode::Gap {
                                    from: next,
                                    pos: next + 1,
                                    run,
                                };
                            }
                            None => {
                                let run = run.clone();
                                self.trackers[index].mode = Mode::Search(search_from(&run, next));
                                self.close(run);
                            }
                        }
                    }
                    Mode::Gap { from, pos, run } => {
                        let (from, run) = (*from, run.clone());
                        let limit = from + check.max_gap();
                        let cap = (self.trackers[index].largest * 4).max(GAP_UNIT_FLOOR);
                        let last = self.trackers[index].last_order;
                        let mut pos = *pos;
                        let mut resumed = None;
                        while pos <= limit && pos < end && (eof || pos + peek as u64 <= end) {
                            // Only a strictly checked picture start that
                            // continues the numbering resumes the chain.
                            let head = self.peek(pos, peek.min((end - pos) as usize));
                            if let Some((len, UnitKind::PictureStart)) = check.unit(head, true)
                                && (head.len() == peek || len <= end - pos)
                                && len <= cap
                                && check.continues(last, head)
                            {
                                resumed = Some(pos);
                                break;
                            }
                            pos += 1;
                        }
                        match resumed {
                            Some(at) => {
                                self.trackers[index].mode = Mode::Follow { next: at, run };
                            }
                            None if pos > limit || eof => {
                                self.trackers[index].mode = Mode::Search(search_from(&run, from));
                                self.close(run);
                            }
                            None => {
                                self.trackers[index].mode = Mode::Gap { from, pos, run };
                                break;
                            }
                        }
                    }
                    Mode::Search(from) => {
                        let mut pos = *from;
                        let mut started = None;
                        while pos + peek as u64 <= end {
                            let ahead = &self.buffer[(pos - self.base) as usize..];
                            match check.find_start(ahead) {
                                Some(skip) => pos += skip as u64,
                                None => pos = end + 1 - peek as u64,
                            }
                            if pos + peek as u64 > end {
                                break;
                            }
                            if let Some((len, unit)) = check.unit(self.peek(pos, peek), true) {
                                let video = unit == UnitKind::PictureStart;
                                let next = pos + len;
                                if check.max_gap() > 0 {
                                    // A chain that skips gaps (MP4 audio after
                                    // every sample) starts on one strictly
                                    // checked picture start, or on the
                                    // parameter sets right before it (in-band
                                    // SPS/PPS); a stray match never reaches
                                    // MIN_VIDEO_FRAMES.
                                    if video {
                                        started = Some((pos, len, video));
                                        break;
                                    }
                                    match self.leads_to_picture(check.as_ref(), pos, next, eof) {
                                        Some(true) => {
                                            started = Some((pos, len, video));
                                            break;
                                        }
                                        Some(false) => {}
                                        None => break,
                                    }
                                } else if next + check.maybe_padding(len) + peek as u64 > end {
                                    // A start counts once the following unit
                                    // also parses (one stray match is noise);
                                    // until it is buffered the search waits.
                                    if !eof {
                                        break;
                                    }
                                } else if (0..=check.maybe_padding(len)).any(|pad| {
                                    check.unit(self.peek(next + pad, peek), false).is_some()
                                }) {
                                    started = Some((pos, len, video));
                                    break;
                                }
                            }
                            pos += 1;
                        }
                        let kind = check.kind();
                        let hevc = check.hevc();
                        match started {
                            Some((start, len, video)) => {
                                let order = check.order(self.peek(start, peek));
                                let padding = check.maybe_padding(len);
                                self.trackers[index].padding = padding;
                                self.trackers[index].largest = if video { len } else { 0 };
                                self.trackers[index].last_order = order;
                                self.trackers[index].mode = Mode::Follow {
                                    next: start + len,
                                    run: FrameRun {
                                        kind,
                                        start,
                                        end: start + len,
                                        units: 1,
                                        video_units: u64::from(video),
                                        video_frames: u64::from(video),
                                        hevc,
                                    },
                                };
                            }
                            None => {
                                self.trackers[index].mode = Mode::Search(pos);
                                break;
                            }
                        }
                    }
                }
            }
        }
    }
    fn close(&mut self, run: FrameRun) {
        if run.proven() {
            self.runs.push(run);
        }
    }

    /// Drops bytes no tracker can look at again.
    fn trim(&mut self) {
        let keep_from = self.pending_from();
        // Compacted in large steps: a drain moves the whole tail.
        if keep_from > self.base + 8 * 1024 * 1024 {
            let drop = (keep_from - self.base) as usize;
            self.buffer.drain(..drop.min(self.buffer.len()));
            self.base += drop as u64;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(id: &[u8; 4], len: usize, fill: u8) -> Vec<u8> {
        let mut out = id.to_vec();
        out.extend_from_slice(&(len as u32).to_le_bytes());
        out.extend(std::iter::repeat_n(fill, len));
        if len % 2 == 1 {
            out.push(0);
        }
        out
    }

    fn avi_frames(frames: usize) -> Vec<u8> {
        let mut out = Vec::new();
        for i in 0..frames {
            out.extend(chunk(b"00dc", 3000 + i * 7, 0x11));
            out.extend(chunk(b"01wb", 1001, 0x22));
        }
        out
    }

    /// A dashcam that never pads odd chunks and writes sensor data between
    /// the frames (GX5): one run, whole.
    #[test]
    fn unpadded_chunks_and_side_data_keep_the_run_together() {
        let mut footage = Vec::new();
        for i in 0..40usize {
            for (id, len) in [
                (b"03st", 80),
                (b"00dc", 3001 + i),
                (b"01dc", 900 + i),
                (b"02wb", 1001),
            ] {
                footage.extend_from_slice(id);
                footage.extend_from_slice(&(len as u32).to_le_bytes());
                footage.extend(std::iter::repeat_n(0x11u8, len));
            }
        }
        // It starts on the first frame: side data never starts a run.
        let lead = 88;
        let mut stream = vec![0xA5u8; 5_001];
        stream.extend(&footage);
        stream.extend(vec![0x5Au8; 9_000]);
        for feed in [1, 4093, 1 << 20] {
            let mut scanner = FrameScanner::new(None::<AvccProbe>);
            for piece in stream.chunks(feed) {
                scanner.feed(piece);
            }
            let runs = scanner.finish();
            assert_eq!(runs.len(), 1, "{runs:?}");
            assert_eq!(runs[0].start, 5_001 + lead);
            assert_eq!(runs[0].end, 5_001 + footage.len() as u64);
            assert_eq!(runs[0].video_frames, 80);
        }
    }

    #[test]
    fn finds_headerless_avi_runs_between_foreign_bytes() {
        let mut stream = vec![0xA5u8; 5_001];
        let first = stream.len() as u64;
        stream.extend(avi_frames(40));
        // The padding after the last chunk belongs to no chunk.
        let first_end = stream.len() as u64 - 1;
        stream.extend(vec![0x5Au8; 70_000]);
        let second = stream.len() as u64;
        stream.extend(avi_frames(35));
        // Too short to be footage.
        stream.extend(vec![0x33u8; 999]);
        stream.extend(avi_frames(5));
        stream.extend(vec![0x44u8; 1000]);
        let mut scanner = FrameScanner::new(None::<AvccProbe>);
        // Odd-sized feeds: chains cross every feed boundary.
        for piece in stream.chunks(4093) {
            scanner.feed(piece);
        }
        let runs = scanner.finish();
        assert_eq!(runs.len(), 2, "{runs:?}");
        assert_eq!((runs[0].start, runs[0].end), (first, first_end));
        assert_eq!(runs[0].video_frames, 40);
        assert_eq!(runs[0].units, 80);
        assert_eq!(runs[1].start, second);
        assert_eq!(runs[1].video_frames, 35);
    }

    fn hevc_run(pictures: usize) -> Vec<u8> {
        let mut data = Vec::new();
        for header in [0x40, 0x42, 0x44] {
            data.extend([0, 0, 0, 3, header, 1, 0x80]);
        }
        for _ in 0..pictures {
            data.extend([0, 0, 0, 27, 2, 1, 0xC0]);
            data.extend([0x55; 24]);
        }
        data
    }

    #[test]
    fn hevc_metadata_before_the_first_picture_keeps_the_parameter_sets() {
        let mut bytes = hevc_run(0);
        let sets = bytes.len();
        // Content light level, mastering display, user data: three prefix SEIs.
        for (kind, len) in [(144, 4), (137, 24), (5, 64)] {
            bytes.extend([0, 0, 0, len + 5, 0x4E, 1, kind, len]);
            bytes.extend(std::iter::repeat_n(0x55, len as usize));
            bytes.push(0x80);
        }
        bytes.extend_from_slice(&hevc_run(45)[sets..]);
        for chunk in [17, bytes.len()] {
            let mut scanner = FootageScanner::new(None, 0);
            for part in bytes.chunks(chunk) {
                scanner.feed(part);
            }
            let runs = scanner.finish();
            assert_eq!(runs.len(), 1);
            assert_eq!(runs[0].start, 0, "the rebuilt stream needs the VPS");
            assert_eq!(runs[0].end, bytes.len() as u64);
            assert_eq!(runs[0].video_frames, 45);
        }
    }

    #[test]
    fn multi_slice_pictures_count_once_without_losing_short_runs() {
        for pictures in [15, 45] {
            for hevc in [true, false] {
                let (mut bytes, probe) = if hevc {
                    (hevc_run(0), None)
                } else {
                    let config = crate::video_repair::test_config();
                    (Vec::new(), Some(AvccProbe::new(&config)))
                };
                for _ in 0..pictures {
                    for first in [true, false] {
                        // HEVC: first_slice_segment_in_pic_flag, PPS 0.
                        // AVC: first_mb_in_slice 0 or 1, P slice, PPS 0.
                        if hevc {
                            bytes.extend([0, 0, 0, 67, 2, 1, if first { 0xC0 } else { 0x40 }]);
                        } else {
                            bytes.extend([0, 0, 0, 66, 0x41, if first { 0xE0 } else { 0x58 }]);
                        }
                        bytes.extend([0x55; 64]);
                    }
                }
                let mut scanner = FootageScanner::new(probe, 0);
                scanner.feed(&bytes);
                let runs = scanner.finish();
                assert_eq!(runs.len(), 1);
                assert_eq!(runs[0].end, bytes.len() as u64);
                assert_eq!(runs[0].video_frames, pictures, "hevc={hevc}");
            }
        }
    }

    #[test]
    fn short_last_hevc_picture_completes_the_run_at_eof() {
        for gap in [0, 9] {
            let mut bytes = hevc_run(30);
            let end = bytes.len() - 31;
            bytes.splice(end..end, std::iter::repeat_n(0xFF, gap));
            let scan = |data: &[u8]| {
                let mut scanner = FootageScanner::new(None, 0);
                for part in data.chunks(17) {
                    scanner.feed(part);
                }
                scanner.finish()
            };
            assert!(scan(&bytes[..end + gap + 7]).is_empty());
            let runs = scan(&bytes);
            assert_eq!(runs.len(), 1, "gap={gap}");
            assert_eq!(runs[0].video_frames, 30);
            assert_eq!(runs[0].end, bytes.len() as u64);
        }
    }

    /// AVCC with audio interleaved after every sample (ffmpeg/dashcam MP4).
    #[test]
    fn avcc_runs_continue_across_interleaved_audio() {
        let config_bytes = {
            // Minimal moov-free config: 4-byte lengths, PPS id 0 (SPS/PPS
            // content is not inspected by the probe beyond the PPS id).
            crate::video_repair::test_config()
        };
        let probe = crate::video_repair::AvccProbe::new(&config_bytes);
        let slice = |header: u8, bits: &[u8]| {
            let mut nal = vec![header];
            nal.extend_from_slice(bits);
            nal.extend(std::iter::repeat_n(0x5Au8, 900));
            let mut out = (nal.len() as u32).to_be_bytes().to_vec();
            out.extend(nal);
            out
        };
        let mut stream = vec![0x11u8; 3001];
        let start = stream.len() as u64;
        stream.extend(slice(0x65, &[0x88, 0x80]));
        for _ in 0..40 {
            stream.extend_from_slice(&[0xFF, 0xF1, 0x50, 0x80, 0x10, 0x1F, 0xFC, 0x21, 0x10]);
            stream.extend(slice(0x41, &[0x9A]));
        }
        let end = stream.len() as u64;
        stream.extend(vec![0xEEu8; 600_000]);
        let mut scanner = FrameScanner::new(Some(probe));
        for piece in stream.chunks(65_537) {
            scanner.feed(piece);
        }
        let runs: Vec<FrameRun> = scanner
            .finish()
            .into_iter()
            .filter(|run| run.kind == RunKind::AvccNals)
            .collect();
        assert_eq!(runs.len(), 1, "{runs:?}");
        assert_eq!((runs[0].start, runs[0].end), (start, end));
        assert_eq!(runs[0].video_frames, 41);
    }

    /// Audio bytes that happen to read as a picture start with a huge
    /// length must not swallow the frames after them.
    #[test]
    fn a_false_picture_start_in_audio_does_not_end_the_run() {
        let probe = crate::video_repair::AvccProbe::new(&crate::video_repair::test_config());
        let slice = |header: u8, bits: &[u8]| {
            let mut nal = vec![header];
            nal.extend_from_slice(bits);
            nal.extend(std::iter::repeat_n(0x5Au8, 900));
            let mut out = (nal.len() as u32).to_be_bytes().to_vec();
            out.extend(nal);
            out
        };
        let mut stream = vec![0x11u8; 2001];
        let start = stream.len() as u64;
        stream.extend(slice(0x65, &[0x88, 0x80]));
        for i in 0..40 {
            stream.extend_from_slice(&[0xFF, 0xF1, 0x50, 0x80]);
            if i == 10 {
                // A 3 MB "IDR slice" inside the audio chunk.
                stream.extend_from_slice(&[0x00, 0x30, 0x00, 0x00, 0x65, 0x88, 0x80]);
            }
            stream.extend(slice(0x41, &[0x9A]));
        }
        let end = stream.len() as u64;
        stream.extend(vec![0xEEu8; 600_000]);
        let mut scanner = FrameScanner::new(Some(probe));
        for piece in stream.chunks(65_537) {
            scanner.feed(piece);
        }
        let runs: Vec<FrameRun> = scanner
            .finish()
            .into_iter()
            .filter(|run| run.kind == RunKind::AvccNals)
            .collect();
        assert_eq!(runs.len(), 1, "{runs:?}");
        assert_eq!((runs[0].start, runs[0].end), (start, end));
        assert_eq!(runs[0].video_frames, 41);
    }

    #[test]
    fn a_run_cut_by_the_stream_end_is_kept() {
        let mut stream = avi_frames(50);
        stream.truncate(stream.len() - 500);
        let mut scanner = FrameScanner::new(None::<AvccProbe>);
        scanner.feed(&stream);
        let runs = scanner.finish();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].video_frames, 50);
        assert_eq!(runs[0].end, stream.len() as u64);
    }

    /// No reference video: the configuration comes from the parameter sets
    /// in the stream, wherever the reads happen to split them; bytes that
    /// only resemble frames stay unclaimed.
    #[test]
    fn footage_is_followed_with_its_own_parameter_sets() {
        let mut body = Vec::new();
        // Baseline SPS and PPS, both id 0.
        let parameter_sets = [
            &[0x67u8, 0x42, 0, 0x1E, 0xD8, 0x80, 0x80][..],
            &[0x68, 0x80, 0x80],
        ];
        for set in parameter_sets {
            body.extend((set.len() as u32).to_be_bytes());
            body.extend(set);
        }
        let sets = body.len();
        for n in 0..40u32 {
            // IDR, then P slices: first_mb 0, slice type I/P, PPS 0.
            let mut nal = if n == 0 {
                vec![0x65, 0xB8]
            } else {
                vec![0x41, 0xE0]
            };
            nal.extend(std::iter::repeat_n(0x55, 900));
            body.extend((nal.len() as u32).to_be_bytes());
            body.extend(nal);
        }
        for feed in [1, 7, 4096, 1 << 20] {
            let mut stream = vec![0x33u8; 5000];
            stream.extend(&body);
            stream.extend(vec![0x44u8; 700]);
            let mut scanner = FootageScanner::new(None, 1_000_000);
            for piece in stream.chunks(feed) {
                scanner.feed(piece);
            }
            let runs = scanner.finish();
            assert_eq!(runs.len(), 1, "fed {feed} bytes at a time: {runs:?}");
            assert_eq!(runs[0].start, 1_005_000);
            assert_eq!(runs[0].end, 1_005_000 + body.len() as u64);
            assert_eq!(runs[0].signature(), "h264-frames");
        }
        // The same frames without their parameter sets are not guessed at.
        let mut scanner = FootageScanner::new(None, 0);
        scanner.feed(&body[sets..]);
        assert!(scanner.finish().is_empty());
    }
}
