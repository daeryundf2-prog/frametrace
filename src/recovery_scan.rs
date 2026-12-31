//! Deleted-video triage for an inspected image: lists what can be
//! recovered without reading it out, so the review shows deleted videos
//! next to the live ones and only the clips examined or selected are read.
//!
//! Two sources, both from the newest filesystem inspection:
//!
//! * **Deleted directory entries** (fls `*`): `istat` names the units
//!   `icat -r` would read. Compared with the units unallocated now
//!   (`blkls -l`), each entry is graded — `intact` (no unit reused by a live
//!   file), `partial`, `overwritten` — and its first unit is checked against
//!   the extension's container signature.
//! * **Unallocated space**: `blkls` streams only the free units of the image
//!   (no raw export) through the carve signature scanner; each hit is mapped
//!   back to its image position. A hit inside a deleted entry's own units is
//!   that entry, never a second candidate.
//!
//! Nothing but the candidate list is written. [`ensure_candidate`] reads a
//! candidate out — `icat -r`, or the unit runs via `blkcat` trimmed by the
//! carve extent rules — the first time it is played or exported, logs it in
//! `evidence/logs/tsk-audit.jsonl` and validates it with ffprobe.
//!
//! Without Sleuth Kit ([`Backend::Native`]) a FAT32 / exFAT volume is read
//! by [`crate::fatfs`] instead: deleted directory entries (plus the ones
//! left in deleted folders and in free clusters) become the same candidate
//! rows with source [`SOURCE_FAT_ENTRY`], graded against the allocation
//! state now, and are read out of the image by their recorded byte runs.
//! The unallocated space is not carved on that path.

use crate::lazy_extract::path_key;
use crate::tool_policy::resolve_tool_binary;
use crate::util::{json_escape, now_unix, write_text};
use crate::volume_identity::{stored, volume_key};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

/// Marker the viewer splits these rows out of `flsEntries` by (the rows
/// ride in that array so the bundle format stays unchanged).
pub const ROW_KIND: &str = "recovery-candidate";
/// Most signature hits one unallocated scan keeps.
const MAX_HITS: usize = 50_000;
/// Upper bound read out for one unallocated candidate (the carve default).
const MAX_CARVE_SPAN: u64 = 512 * 1024 * 1024;
/// Smaller unallocated hits are noise for video review.
const MIN_CARVE_SPAN: u64 = 16 * 1024;
/// Parallel istat/blkcat probes for deleted entries.
const PROBE_WORKERS: usize = 4;

const PREVIEW_FILESYSTEM: &str = "artifacts/Recovery/Filesystem";
const PREVIEW_UNALLOCATED: &str = "artifacts/Recovery/Unallocated";
const PREVIEW_TAILS: &str = "artifacts/Recovery/AllocatedTails";
/// Allocated files smaller than this are not checked for an older tail.
const MIN_TAIL_FILE: u64 = 1024 * 1024;
/// Tails smaller than this are not scanned.
const MIN_TAIL_BYTES: u64 = 1024 * 1024;

/// One deleted video the review can show before it is read out.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RecoveryCandidate {
    /// Suffix shared with the two block maps published by this run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub map_run: Option<String>,
    /// Always [`ROW_KIND`].
    pub kind: String,
    /// `fls:<inode>` (the id the viewer always gave deleted entries, so
    /// marks stay attached) or `ucarve:<image byte offset>`.
    pub id: String,
    /// `deleted-entry` or `unallocated`.
    pub source: String,
    #[serde(default)]
    pub inode: Option<String>,
    #[serde(default)]
    pub card_path: Option<String>,
    pub name: String,
    pub extension: String,
    #[serde(default)]
    pub signature: Option<String>,
    /// Entry: its recorded size. Unallocated: bytes up to the next
    /// signature (an upper bound until the candidate is read out).
    pub size_bytes: u64,
    pub size_exact: bool,
    /// Byte offset of the first data byte in the image; `None` when the
    /// entry's first cluster is not on the volume (the place is unknown).
    #[serde(default)]
    pub image_offset: Option<u64>,
    /// Unallocated: offset in the `blkls` stream (maps through the map file).
    #[serde(default)]
    pub stream_offset: Option<u64>,
    pub total_units: u64,
    pub overwritten_units: u64,
    /// [`SOURCE_FAT_ENTRY`] rows: clusters of the file behind the end of the
    /// image. They are missing, but nothing says they were overwritten.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub beyond_image_units: u64,
    /// `intact` | `partial` | `overwritten` | `unknown` | `unallocated`.
    pub grade: String,
    #[serde(default)]
    pub header_ok: Option<bool>,
    /// Where the candidate is read out to (case-relative, `/`-separated).
    pub preview_path: String,
    pub note: String,
    pub image_path: String,
    /// The volume that was searched ([`crate::volume_identity`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_key: Option<String>,
    /// [`crate::card_volume::image_stamp`] of the image that was searched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_stamp: Option<String>,
    /// Partition offset in 512-byte sectors (TSK `-o`).
    pub partition_offset: u64,
    pub unit_bytes: u64,
    /// The scanned region `stream_offset` refers to: [`STREAM_UNALLOCATED`]
    /// or [`STREAM_TAILS`].
    #[serde(default = "default_stream")]
    pub stream: String,
    /// Headerless frame runs: video frames in the run.
    #[serde(default)]
    pub video_frames: Option<u64>,
    /// [`SOURCE_FAT_ENTRY`] rows: the `(image byte offset, bytes)` runs the
    /// read-out copies, in file order — what was graded is what is read.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub byte_runs: Vec<(u64, u64)>,
    /// [`SOURCE_FAT_ENTRY`] rows: the entry's own times (FAT32: no zone;
    /// exFAT: with the recorder's UTC offset when stated).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub times: Option<crate::fatfs::EntryTimes>,
    /// Built-in reader, deleted entries: the later recordings its place went
    /// to, in the order they were written, as far as entries remain.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub replaced_by: Vec<crate::place_history::Occupant>,
    /// Built-in reader, footage without an entry of its own: the deleted
    /// files recorded at its place, newest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub former_files: Vec<crate::place_history::Occupant>,
}

/// Source of a candidate row the built-in FAT32 / exFAT reader produced
/// (`deleted-entry` rows come from Sleuth Kit).
pub const SOURCE_FAT_ENTRY: &str = "fat-entry";

/// The free units of the partition (`blkls`).
pub const STREAM_UNALLOCATED: &str = "unallocated";
/// Allocated files past their current content: preallocated (format-free)
/// recordings' older footage, reserved recording files.
pub const STREAM_TAILS: &str = "allocated-tails";

fn is_zero(count: &u64) -> bool {
    *count == 0
}

fn default_stream() -> String {
    STREAM_UNALLOCATED.to_string()
}

/// Free units of the partition as sorted runs, in `blkls` stream order.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
struct UnitRuns {
    /// `(first unit address, unit count)`, ascending and non-adjacent.
    runs: Vec<(u64, u64)>,
}

impl UnitRuns {
    fn from_sorted(addresses: impl IntoIterator<Item = u64>) -> Self {
        let mut runs: Vec<(u64, u64)> = Vec::new();
        for address in addresses {
            match runs.last_mut() {
                Some((start, count)) if *start + *count == address => *count += 1,
                Some((start, count)) if address < *start + *count => {}
                _ => runs.push((address, 1)),
            }
        }
        Self { runs }
    }

    fn total(&self) -> u64 {
        self.runs.iter().map(|(_, count)| count).sum()
    }

    fn contains(&self, unit: u64) -> bool {
        let at = self.runs.partition_point(|(start, _)| *start <= unit);
        at > 0 && {
            let (start, count) = self.runs[at - 1];
            unit < start + count
        }
    }

    /// Image units holding stream units `[first, first + count)`.
    fn physical(&self, first: u64, count: u64) -> Vec<(u64, u64)> {
        let mut out = Vec::new();
        let mut skipped = 0u64;
        let mut wanted = count;
        let mut first = first;
        for &(start, run) in &self.runs {
            if wanted == 0 {
                break;
            }
            if first >= skipped + run {
                skipped += run;
                continue;
            }
            let inside = first - skipped;
            let take = (run - inside).min(wanted);
            out.push((start + inside, take));
            wanted -= take;
            first += take;
            skipped += run;
        }
        out
    }
}

/// The unit map of one scanned stream (free units, or allocated tails, in
/// stream order); its candidates are read through it.
#[derive(Debug, Serialize, Deserialize)]
struct UnallocMap {
    image_path: String,
    partition_offset: u64,
    unit_bytes: u64,
    stream_bytes: u64,
    runs: UnitRuns,
}

/// Map file name prefix of each stream.
fn map_prefix(stream: &str) -> &'static str {
    if stream == STREAM_TAILS {
        "tail-map-"
    } else {
        "unalloc-map-"
    }
}

/// What [`scan_deleted`] found.
#[derive(Debug, Default)]
pub struct ScanSummary {
    pub deleted_entries: usize,
    pub intact: usize,
    pub partial: usize,
    /// Of the partial ones, those that only lack what lies behind the end of
    /// the image.
    pub cut: usize,
    pub overwritten: usize,
    pub unknown: usize,
    pub unallocated_bytes: u64,
    pub carved: usize,
    /// Headerless frame runs (all regions).
    pub frame_runs: usize,
    /// Allocated files whose tail (past their current content) was scanned.
    pub tail_files: usize,
    pub tail_bytes: u64,
    /// Candidates found in those tails (signature + frame runs).
    pub tail_candidates: usize,
    pub warnings: Vec<String>,
    pub candidates_path: PathBuf,
    /// [`Backend::label`] of the reader that produced the scan.
    pub backend: String,
}

impl ScanSummary {
    /// The files cut off by the end of the image, to follow the other counts;
    /// empty when there are none.
    pub fn cut_count(&self) -> String {
        match self.cut {
            0 => String::new(),
            cut => format!(", 이미지가 여기서 끝나 일부를 읽을 수 없음 {cut}"),
        }
    }
}

/// Which reader a scan uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    /// Sleuth Kit (fsstat / blkls / istat / blkcat; icat for the read-out):
    /// every filesystem it knows, NTFS included, with the unallocated
    /// space and the allocated tails carved too.
    SleuthKit,
    /// The built-in FAT32 / exFAT reader ([`crate::fatfs`]): directory
    /// entries only, read out without any tool.
    Native,
}

impl Backend {
    /// What the summary and the audit events call the reader.
    pub fn label(self) -> &'static str {
        match self {
            Backend::SleuthKit => "sleuthkit",
            Backend::Native => "fat-native",
        }
    }
}

/// Whether every Sleuth Kit tool the scan and the read-out need resolves.
fn sleuth_kit_present() -> bool {
    ["fsstat", "blkls", "istat", "blkcat", "icat"]
        .iter()
        .all(|name| resolve_tool_binary(name, &[name]).is_ok())
}

/// Progress: `(done, total)` in abstract units (entries + scanned MiB).
pub type ScanProgress<'a> = dyn Fn(u64, u64) + Send + Sync + 'a;

/// Inspection facts a scan needs.
struct ImageTarget {
    image: String,
    offset: u64,
}

fn newest_inspection(case_dir: &Path) -> Result<ImageTarget, String> {
    let missing = || {
        "no filesystem inspection found; run inspect-image or inspect-e01 --filesystem first"
            .to_string()
    };
    let summary_path = newest_named(case_dir, "tsk-inspection-", ".json").ok_or_else(missing)?;
    let summary: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(&summary_path)
            .map_err(|err| format!("failed to read {}: {err}", summary_path.display()))?,
    )
    .map_err(|err| format!("invalid {}: {err}", summary_path.display()))?;
    let image_path = summary
        .get("image_path")
        .and_then(|v| v.as_str())
        .map(PathBuf::from)
        .ok_or_else(missing)?;
    let offset = summary
        .get("partition_offset")
        .and_then(|v| v.as_u64())
        .ok_or_else(missing)?;
    let image_path = crate::tsk::canonical_image_path(&image_path)?;
    Ok(ImageTarget {
        image: crate::tsk::tsk_path_string(&image_path),
        offset,
    })
}

fn tool(name: &str) -> Result<Command, String> {
    let binary = resolve_tool_binary(name, &[name])
        .map_err(|err| format!("{err} (install Sleuth Kit and ensure {name} is in PATH)"))?;
    let mut command = Command::new(binary);
    crate::util::hide_console(&mut command);
    Ok(command)
}

fn run_tool(name: &str, args: &[String]) -> Result<Vec<u8>, String> {
    let output = tool(name)?
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|err| format!("failed to run {name}: {err}"))?;
    if !output.status.success() {
        return Err(format!(
            "{name} failed: {}",
            crate::util::tool_output_text(&output.stderr).trim()
        ));
    }
    Ok(output.stdout)
}

fn spawn_tool(name: &str, args: &[String]) -> Result<Child, String> {
    tool(name)?
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| format!("failed to run {name}: {err}"))
}

/// Bytes of one `blkls` unit: a sector on FAT/exFAT, a cluster/block
/// elsewhere (from `fsstat`).
fn unit_bytes(fsstat: &str, unit_name: &str) -> u64 {
    let field = |label: &str| {
        fsstat.lines().find_map(|line| {
            line.trim()
                .strip_prefix(label)
                .and_then(|rest| rest.trim().parse::<u64>().ok())
        })
    };
    if unit_name.eq_ignore_ascii_case("sector") {
        field("Sector Size:").unwrap_or(512)
    } else {
        field("Cluster Size:")
            .or_else(|| field("Block Size:"))
            .unwrap_or(4096)
    }
}

/// Unit name from the `blkls -l` header (`class|host|image|first_time|unit`).
fn parse_blkls_list(text: impl BufRead) -> (String, UnitRuns) {
    let mut unit = String::new();
    let mut runs: Vec<(u64, u64)> = Vec::new();
    let mut header_next = false;
    for line in text.lines().map_while(Result::ok) {
        let line = line.trim();
        if line.starts_with("class|") {
            header_next = true;
            continue;
        }
        if header_next {
            unit = line.rsplit('|').next().unwrap_or_default().to_string();
            header_next = false;
            continue;
        }
        if let Some((address, flag)) = line.split_once('|')
            && let Ok(address) = address.parse::<u64>()
            && flag == "f"
        {
            match runs.last_mut() {
                Some((start, count)) if start.checked_add(*count) == Some(address) => *count += 1,
                _ => runs.push((address, 1)),
            }
        }
    }
    runs.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::new();
    for (at, len) in runs {
        if let Some((start, count)) = merged.last_mut()
            && at - *start <= *count
        {
            *count = (*count).max(at - *start + len);
        } else {
            merged.push((at, len));
        }
    }
    (unit, UnitRuns { runs: merged })
}

/// Unit addresses `istat` lists for an entry (FAT/exFAT `Sectors:`;
/// `Direct Blocks:` elsewhere).
fn parse_istat_units(text: &str) -> Vec<u64> {
    let mut units = Vec::new();
    let mut collecting = false;
    for line in text.lines() {
        let line = line.trim();
        if line == "Sectors:" || line.starts_with("Direct Blocks:") {
            collecting = true;
            continue;
        }
        if !collecting || line.is_empty() {
            continue;
        }
        if line.contains(':') {
            break;
        }
        // istat pads the last cluster's unused slots with 0 (the boot
        // sector, never file data).
        units.extend(
            line.split_whitespace()
                .filter_map(|token| token.parse::<u64>().ok())
                .filter(|unit| *unit != 0),
        );
    }
    units
}

/// Whether `head` starts like the container `extension` names (`None`
/// when the extension has no signature rule).
fn header_matches(extension: &str, head: &[u8]) -> Option<bool> {
    match extension {
        "mp4" | "mov" | "m4v" | "3gp" => Some(
            head.len() >= 8
                && matches!(
                    &head[4..8],
                    b"ftyp" | b"moov" | b"mdat" | b"free" | b"wide" | b"skip"
                ),
        ),
        "avi" => Some(head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"AVI "),
        "ts" | "mts" | "m2ts" => Some(head.first() == Some(&0x47)),
        "dav" => Some(head.starts_with(b"DHAV")),
        _ => None,
    }
}

/// Units missing between consecutive listed units (the clusters TSK
/// skipped because a live file holds them).
fn skipped_units(units: &[u64]) -> u64 {
    units
        .windows(2)
        .map(|pair| pair[1].saturating_sub(pair[0]).saturating_sub(1))
        .sum()
}

fn grade(total: u64, overwritten: u64) -> &'static str {
    if total == 0 {
        "unknown"
    } else if overwritten == 0 {
        "intact"
    } else if overwritten >= total {
        "overwritten"
    } else {
        "partial"
    }
}

fn extension_of(path: &str) -> String {
    Path::new(path.trim_end_matches("(deleted)").trim())
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
}

/// Where a deleted entry is read out to: `<inode>_<card file name>`,
/// keeping the name and its extension.
fn entry_preview_path(inode: &str, card_path: &str) -> String {
    let leaf = Path::new(card_path.trim_end_matches("(deleted)").trim())
        .file_name()
        .map(|name| crate::util::sanitize_path_component(&name.to_string_lossy()))
        .filter(|name| !name.is_empty());
    let inode = crate::util::sanitize_filename(inode);
    match leaf {
        Some(leaf) => format!("{PREVIEW_FILESYSTEM}/{inode}_{leaf}"),
        None => format!("{PREVIEW_FILESYSTEM}/inode_{inode}.bin"),
    }
}

/// A deleted entry of the newest listing worth probing.
struct DeletedEntry {
    inode: String,
    path: String,
    size: Option<u64>,
    /// No video extension: kept only when its first bytes are a video
    /// container (a dashcam's extensionless in-progress recording).
    sniff: bool,
}

/// Deleted files without a video extension smaller than this are not
/// probed (config/log files).
const MIN_SNIFF_BYTES: u64 = 256 * 1024;

fn deleted_video_entries(text: &str) -> Vec<DeletedEntry> {
    let mut seen = std::collections::HashSet::new();
    text.lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line.trim()).ok())
        .filter(|row| row.get("deleted").and_then(|v| v.as_bool()) == Some(true))
        .filter_map(|row| {
            let video = row.get("video_candidate").and_then(|v| v.as_bool()) == Some(true);
            let file = row
                .get("file_type")
                .and_then(|v| v.as_str())
                .is_some_and(|kind| kind.ends_with('r'));
            let size = row.get("size_bytes").and_then(|v| v.as_u64());
            if !(video || file && size.is_none_or(|size| size >= MIN_SNIFF_BYTES)) {
                return None;
            }
            let inode = row.get("inode")?.as_str()?.to_string();
            // `1234(realloc)`: the inode now belongs to another file.
            if inode.is_empty() || !inode.chars().all(|c| c.is_ascii_digit() || c == '-') {
                return None;
            }
            seen.insert(inode.clone()).then(|| DeletedEntry {
                inode,
                path: row
                    .get("path")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
                size,
                sniff: !video,
            })
        })
        .collect()
}

/// `len` bytes at `stream_offset` of the unallocated stream, read with
/// blkcat from the units holding them (`None` when they cannot be read).
fn read_stream_bytes(
    image: &str,
    offset_arg: &str,
    free: &UnitRuns,
    unit: u64,
    stream_offset: u64,
    len: u64,
) -> Option<Vec<u8>> {
    let intra = stream_offset % unit;
    let units = (intra + len).div_ceil(unit);
    let mut data = Vec::new();
    for (address, count) in free.physical(stream_offset / unit, units) {
        data.extend(
            run_tool(
                "blkcat",
                &[
                    "-o".into(),
                    offset_arg.to_string(),
                    image.to_string(),
                    address.to_string(),
                    count.to_string(),
                ],
            )
            .ok()?,
        );
    }
    let start = intra as usize;
    let end = (start + len as usize).min(data.len());
    (start <= end).then(|| data[start..end].to_vec())
}

/// Structural size of an unallocated hit within `span`: RIFF declares it,
/// MP4 is walked box by box (only box headers are read). `None` when the
/// signature has no such rule or the first header does not parse, and for an
/// MP4 without ftyp whose boxes hold no complete file: its frames are then
/// footage without a header, not a container.
fn probe_extent(
    read: &dyn Fn(u64, u64) -> Option<Vec<u8>>,
    offset: u64,
    signature: &str,
    span: u64,
) -> Option<u64> {
    match signature {
        "riff-avi" => {
            let head = read(offset, 8)?;
            let declared = u32::from_le_bytes(head.get(4..8)?.try_into().ok()?) as u64 + 8;
            (declared >= 12).then(|| declared.min(span))
        }
        "mp4-ftyp" | "mp4-moov" | "mp4-mdat" => {
            let mut cursor = 0u64;
            let (mut moov, mut mdat) = (false, false);
            for _ in 0..64 {
                if cursor.saturating_add(8) > span {
                    break;
                }
                let Some(head) = read(offset + cursor, 16) else {
                    break;
                };
                if head.len() < 8
                    || !head[4..8]
                        .iter()
                        .all(|byte| byte.is_ascii_alphanumeric() || *byte == b' ')
                {
                    break;
                }
                let size = match u32::from_be_bytes(head[0..4].try_into().ok()?) as u64 {
                    1 if head.len() >= 16 => u64::from_be_bytes(head[8..16].try_into().ok()?),
                    0 => span - cursor,
                    size => size,
                };
                if size < 8 {
                    break;
                }
                moov |= &head[4..8] == b"moov";
                mdat |= &head[4..8] == b"mdat";
                cursor = cursor.saturating_add(size);
            }
            (cursor > 0 && (signature == "mp4-ftyp" || (moov && mdat))).then(|| cursor.min(span))
        }
        _ => None,
    }
}

/// One probed deleted entry: (entry index, istat units, header check,
/// sniffed container of an extensionless entry).
type Probed = (
    usize,
    Vec<u64>,
    Option<bool>,
    Option<&'static str>,
    Option<String>,
);

/// Read counter around a scanned stream: progress, and every byte handed
/// to the frame-run scanner as the signature scan reads it (one pass).
struct Counting<'a, R> {
    inner: R,
    read: u64,
    reported: u64,
    on_bytes: &'a dyn Fn(u64),
    /// Bytes read, on their way to the frame scan's thread.
    frames: std::sync::mpsc::SyncSender<Vec<u8>>,
    pending: Vec<u8>,
}

/// Bytes handed to the frame scan at a time.
const FRAME_BATCH: usize = 1024 * 1024;

impl<R> Counting<'_, R> {
    /// Fails only when the frame scan crashed, which its join reports.
    fn hand_on(&mut self) {
        let _ = self.frames.send(std::mem::take(&mut self.pending));
    }
}

impl<R: Read> Read for Counting<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let read = self.inner.read(buf)?;
        self.pending.extend_from_slice(&buf[..read]);
        if self.pending.len() >= FRAME_BATCH || read == 0 {
            self.hand_on();
        }
        self.read += read as u64;
        if self.read - self.reported >= 64 * 1024 * 1024 || read == 0 {
            self.reported = self.read;
            (self.on_bytes)(self.read);
        }
        Ok(read)
    }
}

/// What one stream pass found.
struct RegionScan {
    hits: Vec<crate::carve::CarveHit>,
    frames: Vec<crate::frame_carve::FrameRun>,
    stream_bytes: u64,
    hit_cap: bool,
}

/// Signature scan + frame-run scan of one stream in a single read, side by
/// side: together they must keep up with a card reader.
fn scan_region(
    reader: impl Read,
    avcc: Option<crate::video_repair::AvccProbe>,
    on_bytes: &dyn Fn(u64),
) -> Result<RegionScan, String> {
    std::thread::scope(|scope| {
        let (frames, batches) = std::sync::mpsc::sync_channel::<Vec<u8>>(4);
        let frames_found = scope.spawn(move || {
            let mut scanner = crate::frame_carve::FootageScanner::new(avcc, 0);
            for batch in batches {
                scanner.feed(&batch);
            }
            scanner.finish()
        });
        let mut counting = Counting {
            inner: BufReader::with_capacity(4 * 1024 * 1024, reader),
            read: 0,
            reported: 0,
            on_bytes,
            frames,
            pending: Vec::new(),
        };
        let hits = crate::carve::find_video_signatures_in(&mut counting, MAX_HITS)?;
        // The signature scan stops at its hit cap; the frame scan reads on.
        let mut rest = vec![0u8; 4 * 1024 * 1024];
        while counting
            .read(&mut rest)
            .map_err(|err| format!("failed to read the scan stream: {err}"))?
            > 0
        {}
        let hit_cap = hits.len() >= MAX_HITS;
        let stream_bytes = counting.read;
        drop(counting);
        Ok(RegionScan {
            hits,
            stream_bytes,
            frames: frames_found
                .join()
                .map_err(|_| "the frame scan crashed".to_string())?,
            hit_cap,
        })
    })
}

/// Reads the units of `runs` in order, one blkcat per run.
struct RunsReader<'a> {
    image: &'a str,
    offset_arg: &'a str,
    runs: std::vec::IntoIter<(u64, u64)>,
    child: Option<(Child, std::process::ChildStdout)>,
}

impl Read for RunsReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            if let Some((_, stdout)) = &mut self.child {
                let read = stdout.read(buf)?;
                if read > 0 {
                    return Ok(read);
                }
                if let Some((mut child, _)) = self.child.take() {
                    let _ = child.wait();
                }
            }
            let Some((address, count)) = self.runs.next() else {
                return Ok(0);
            };
            let mut child = spawn_tool(
                "blkcat",
                &[
                    "-o".into(),
                    self.offset_arg.to_string(),
                    self.image.to_string(),
                    address.to_string(),
                    count.to_string(),
                ],
            )
            .map_err(std::io::Error::other)?;
            let stdout = child.stdout.take().expect("piped blkcat stdout");
            self.child = Some((child, stdout));
        }
    }
}

/// Sniffs a container from a file's first bytes (deleted entries without a
/// video extension: an in-progress recording's temp file).
fn sniff_video(head: &[u8]) -> Option<&'static str> {
    if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"AVI " {
        Some("avi")
    } else if head.len() >= 8 && matches!(&head[4..8], b"ftyp" | b"mdat" | b"moov" | b"wide") {
        Some("mp4")
    } else if head.starts_with(b"DHAV") {
        Some("dav")
    } else if head.len() > 376 && head[0] == 0x47 && head[188] == 0x47 && head[376] == 0x47 {
        Some("ts")
    } else {
        None
    }
}

/// One scanned region and how its candidates are named.
struct Region<'a> {
    stream: &'static str,
    /// Image units of the region in stream order.
    runs: &'a UnitRuns,
    /// `(stream offset, file path)` of the allocated file each tail
    /// starts — empty for unallocated space.
    owners: &'a [(u64, String)],
    preview_dir: &'static str,
    /// Id/name prefix letter: `u` (unallocated) or `t` (allocated tails).
    prefix: &'static str,
    label: &'static str,
}

impl Region<'_> {
    fn owner(&self, stream_offset: u64) -> Option<&str> {
        let at = self
            .owners
            .partition_point(|(start, _)| *start <= stream_offset);
        at.checked_sub(1).map(|at| self.owners[at].1.as_str())
    }

    /// Where the part of the stream that belongs together ends: what follows
    /// a file's tail is the tail of another file.
    fn end(&self, stream_offset: u64) -> u64 {
        let next = self
            .owners
            .partition_point(|(start, _)| *start <= stream_offset);
        self.owners.get(next).map_or(u64::MAX, |owner| owner.0)
    }
}

/// Candidate rows for one scanned region: container signatures (sized by
/// their structure) and headerless frame runs not inside one of them.
#[allow(clippy::too_many_arguments)]
fn add_region_candidates(
    target: &ImageTarget,
    read: &dyn Fn(u64, u64) -> Option<Vec<u8>>,
    unit: u64,
    region: &Region<'_>,
    scan: &RegionScan,
    excluded: &dyn Fn(u64) -> bool,
    entry_by_first: Option<&HashMap<u64, usize>>,
    candidates: &mut Vec<RecoveryCandidate>,
    summary: &mut ScanSummary,
) {
    let grade = if region.stream == STREAM_TAILS {
        "tail"
    } else {
        "unallocated"
    };
    let owner_note = |offset: u64| {
        region
            .owner(offset)
            .map(|owner| format!(" · 위치: {owner} 안쪽"))
            .unwrap_or_default()
    };
    let address_of = |offset: u64| region.runs.physical(offset / unit, 1).first().map(|r| r.0);
    let boundaries: Vec<u64> = scan
        .hits
        .iter()
        .filter(|hit| hit.signature != "jpeg" && hit.nested_in.is_none())
        .map(|hit| hit.offset)
        .collect();
    // Stream spans the signature candidates claim: a frame run inside one
    // is that container's own frames.
    let mut covered: Vec<(u64, u64)> = Vec::new();
    // Of these the ones only bounded by the next signature: such a span
    // proves nothing about AVI chunks inside it.
    let mut assumed: Vec<(u64, u64)> = Vec::new();
    // A raw H.264/H.265 start-code anchor inside a frame run is one of that
    // run's frames (AVI stores them Annex-B), not a second video.
    let inside_frame_run = |offset: u64| {
        scan.frames
            .iter()
            .any(|run| offset >= run.start && offset < run.end)
    };
    // In an unbroken chain of AVI chunks no other file can start: a match
    // there is a coincidence in the picture data.
    let inside_avi_run = |offset: u64| {
        scan.frames.iter().any(|run| {
            run.kind == crate::frame_carve::RunKind::AviChunks
                && offset > run.start
                && offset < run.end
        })
    };
    for hit in scan.hits.iter().filter(|hit| {
        hit.signature != "jpeg"
            && hit.nested_in.is_none()
            && !(hit.signature.ends_with("annexb") && inside_frame_run(hit.offset))
            && !inside_avi_run(hit.offset)
    }) {
        let intra = hit.offset % unit;
        let Some(address) = address_of(hit.offset) else {
            continue;
        };
        if intra == 0
            && let Some(at) = entry_by_first.and_then(|map| map.get(&address))
        {
            candidates[*at]
                .note
                .push_str(" · 빈 영역 스캔에서도 같은 위치에 영상 시그니처가 확인됐습니다");
            let row = &candidates[*at];
            let bytes = if row.source == SOURCE_FAT_ENTRY {
                row.byte_runs.iter().map(|run| run.1).sum()
            } else {
                row.size_bytes
            };
            covered.push((hit.offset, hit.offset.saturating_add(bytes)));
            continue;
        }
        // A start code inside a container is that container's payload.
        let inside_container = hit.signature.ends_with("annexb")
            && covered
                .iter()
                .any(|(start, end)| hit.offset >= *start && hit.offset < *end);
        if inside_container || excluded(address) {
            continue;
        }
        let next = boundaries
            .iter()
            .find(|offset| **offset > hit.offset)
            .copied()
            .unwrap_or(scan.stream_bytes)
            .min(region.end(hit.offset));
        let span = (next - hit.offset).min(MAX_CARVE_SPAN);
        // The container's own structure (RIFF size, MP4 box chain) bounds
        // it far tighter than the next signature: shown as the size, and
        // what is read out on playback.
        let probed = probe_extent(read, hit.offset, &hit.signature, span);
        if probed.is_none() && matches!(hit.signature.as_str(), "mp4-moov" | "mp4-mdat") {
            continue;
        }
        let size = probed.unwrap_or(span);
        if size < MIN_CARVE_SPAN {
            continue;
        }
        covered.push((hit.offset, hit.offset + size));
        if probed.is_none() {
            assumed.push((hit.offset, hit.offset + size));
        }
        let image_offset = target.offset * 512 + address * unit + intra;
        let extension = if hit.extension.is_empty() {
            "bin".to_string()
        } else {
            hit.extension.clone()
        };
        let name = format!("{}carve_{image_offset}.{extension}", region.prefix);
        candidates.push(RecoveryCandidate {
            map_run:None,
            kind: ROW_KIND.to_string(),
            id: format!("{}carve:{image_offset}", region.prefix),
            source: region.stream.to_string(),
            inode: None,
            card_path: region.owner(hit.offset).map(str::to_string),
            name: name.clone(),
            extension: extension.clone(),
            signature: Some(hit.signature.clone()),
            size_bytes: size,
            size_exact: probed.is_some(),
            image_offset: Some(image_offset),
            stream_offset: Some(hit.offset),
            total_units: size.div_ceil(unit),
            overwritten_units: 0,
            beyond_image_units: 0,
            grade: grade.to_string(),
            header_ok: Some(true),
            preview_path: format!("{}/{name}", region.preview_dir),
            note: if probed.is_some() {
                format!(
                    "{} {} 시그니처 — 크기는 컨테이너 구조(헤더)로 정했습니다; 조각났다면 실제 내용과 다를 수 있습니다{}",
                    region.label,
                    hit.signature,
                    owner_note(hit.offset)
                )
            } else {
                format!(
                    "{} {} 시그니처 — 크기는 다음 시그니처까지의 상한이며, 재생할 때 컨테이너 구조로 끝을 확정합니다{}",
                    region.label,
                    hit.signature,
                    owner_note(hit.offset)
                )
            },
            image_path: target.image.clone(),
            volume_key: None,
            image_stamp: None,
            partition_offset: target.offset,
            unit_bytes: unit,
            stream: region.stream.to_string(),
            video_frames: None,
            byte_runs: Vec::new(),
            times: None,
            replaced_by: Vec::new(),
            former_files: Vec::new(),
        });
        summary.carved += 1;
    }

    for run in &scan.frames {
        // An AVI frame run's H.264 payload can read as length-prefixed
        // NAL units too: the AVI run is the video.
        let inside_avi_run = run.kind == crate::frame_carve::RunKind::AvccNals
            && scan.frames.iter().any(|avi| {
                avi.kind == crate::frame_carve::RunKind::AviChunks
                    && run.start < avi.end
                    && avi.start < run.end
            });
        if inside_avi_run
            || covered
                .iter()
                .filter(|span| {
                    run.kind != crate::frame_carve::RunKind::AviChunks || !assumed.contains(span)
                })
                .any(|(start, end)| run.start >= *start && run.start < *end)
        {
            continue;
        }
        let Some(address) = address_of(run.start) else {
            continue;
        };
        if excluded(address) {
            continue;
        }
        let intra = run.start % unit;
        let image_offset = target.offset * 512 + address * unit + intra;
        let (extension, what) = match run.kind {
            crate::frame_carve::RunKind::AviChunks => ("avi", "AVI 프레임 청크"),
            crate::frame_carve::RunKind::AvccNals => ("mp4", "H.264/H.265 프레임(NAL)"),
        };
        let size = run.end - run.start;
        let name = format!("{}frames_{image_offset}.{extension}", region.prefix);
        candidates.push(RecoveryCandidate {
            map_run: None,
            kind: ROW_KIND.to_string(),
            id: format!("{}frames:{image_offset}", region.prefix),
            source: region.stream.to_string(),
            inode: None,
            card_path: region.owner(run.start).map(str::to_string),
            name: name.clone(),
            extension: extension.to_string(),
            signature: Some(run.signature().to_string()),
            size_bytes: size,
            size_exact: true,
            image_offset: Some(image_offset),
            stream_offset: Some(run.start),
            total_units: size.div_ceil(unit),
            overwritten_units: 0,
            beyond_image_units: 0,
            grade: "frames".to_string(),
            header_ok: None,
            preview_path: format!("{}/{name}", region.preview_dir),
            note: format!(
                "{} 헤더 없이 남은 {what} 구간 — 영상 {}프레임; 재생용 파일로 다시 묶습니다{}",
                region.label,
                run.video_frames,
                owner_note(run.start)
            ),
            image_path: target.image.clone(),
            volume_key: None,
            image_stamp: None,
            partition_offset: target.offset,
            unit_bytes: unit,
            stream: region.stream.to_string(),
            video_frames: Some(run.video_frames),
            byte_runs: Vec::new(),
            times: None,
            replaced_by: Vec::new(),
            former_files: Vec::new(),
        });
        summary.frame_runs += 1;
    }
}

/// The allocated-tail region: for each allocated file of at least
/// [`MIN_TAIL_FILE`], its units past its current content — the structural
/// end of an AVI/MP4 (RIFF size, box chain), or the whole file when it is
/// no video (a reserved recording file).
struct Tails {
    runs: UnitRuns,
    owners: Vec<(u64, String)>,
    files: usize,
}

fn allocated_tails(
    listing: &str,
    target: &ImageTarget,
    offset_arg: &str,
    unit: u64,
    tick: &(dyn Fn(u64) + Sync),
) -> Tails {
    let files: Vec<(String, String, u64)> = listing
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|row| row.get("deleted").and_then(|v| v.as_bool()) != Some(true))
        .filter(|row| {
            row.get("file_type")
                .and_then(|v| v.as_str())
                .is_some_and(|kind| kind.ends_with('r'))
        })
        .filter_map(|row| {
            let size = row.get("size_bytes")?.as_u64()?;
            let path = row.get("path")?.as_str()?.to_string();
            let inode = row.get("inode")?.as_str()?.to_string();
            (size >= MIN_TAIL_FILE && !path.starts_with('$')).then_some((inode, path, size))
        })
        .collect();
    let found: std::sync::Mutex<Vec<FileTail>> = std::sync::Mutex::new(Vec::new());
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..(PROBE_WORKERS * 2).min(files.len()).max(1) {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let Some((inode, path, size)) = files.get(index) else {
                        break;
                    };
                    if let Some(tail) = file_tail(target, offset_arg, unit, inode, path, *size) {
                        found
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push((index, tail.0, tail.1));
                    }
                }
            });
        }
    });
    tick(0);
    let mut found = found.into_inner().unwrap_or_else(|e| e.into_inner());
    found.sort_by_key(|(index, ..)| *index);
    let mut runs = Vec::new();
    let mut owners = Vec::new();
    let mut stream = 0u64;
    for (index, file_runs, bytes) in &found {
        owners.push((stream, files[*index].1.clone()));
        runs.extend(file_runs.iter().copied());
        stream += bytes;
    }
    Tails {
        runs: UnitRuns { runs },
        owners,
        files: found.len(),
    }
}

/// One file's tail: (file index, unit runs, bytes).
type FileTail = (usize, Vec<(u64, u64)>, u64);

/// `(unit runs, bytes)` of one allocated file past its current content.
fn file_tail(
    target: &ImageTarget,
    offset_arg: &str,
    unit: u64,
    inode: &str,
    path: &str,
    size: u64,
) -> Option<(Vec<(u64, u64)>, u64)> {
    let mut units = run_tool(
        "istat",
        &[
            "-o".into(),
            offset_arg.to_string(),
            target.image.clone(),
            inode.to_string(),
        ],
    )
    .map(|out| parse_istat_units(&String::from_utf8_lossy(&out)))
    .ok()?;
    units.truncate(size.div_ceil(unit) as usize);
    let file_runs = UnitRuns {
        runs: compress_units(&units),
    };
    let spans = unused_spans(&extension_of(path), size, &|offset, len| {
        read_stream_bytes(&target.image, offset_arg, &file_runs, unit, offset, len)
    });
    let tail: Vec<u64> = spans
        .iter()
        .flat_map(|(from, to)| {
            let to = if *to >= size {
                size.div_ceil(unit)
            } else {
                to / unit
            };
            units
                .iter()
                .skip((from / unit) as usize)
                .take(to.saturating_sub(from / unit) as usize)
        })
        .copied()
        .collect();
    let bytes = tail.len() as u64 * unit;
    (bytes >= MIN_TAIL_BYTES).then(|| (compress_units(&tail), bytes))
}

/// Reads `len` bytes at an offset of a file.
type ReadAt<'a> = dyn Fn(u64, u64) -> Option<Vec<u8>> + 'a;

/// The spans of an allocated file its present recording does not use, by the
/// structure of its container. A file that is no video (a reserved recording
/// file) is unused as a whole; one that cannot be read has no known span.
fn unused_spans(extension: &str, size: u64, read: &ReadAt<'_>) -> Vec<(u64, u64)> {
    let Some(head) = read(0, 64 * 1024) else {
        return Vec::new();
    };
    let end = match extension {
        "avi" if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"AVI " => {
            let declared = u64::from(le32(&head, 4)) + 8;
            let mut spans = Vec::new();
            let end = match movi_use(size, read) {
                // The size field can be stale: what the list and its index
                // hold is in use whatever it says.
                Some(movi) => {
                    spans.push((movi.used, movi.end));
                    if declared > size {
                        size
                    } else {
                        declared.max(movi.content_end)
                    }
                }
                // Still 0 while recording: no end is known.
                None if (12..size).contains(&declared) => declared,
                None => size,
            };
            spans.push((after_avix(end, size, read), size));
            spans.retain(|(from, to)| from < to);
            return spans;
        }
        "mp4" | "mov" | "m4v"
            if head.len() >= 8 && matches!(&head[4..8], b"ftyp" | b"mdat" | b"moov" | b"wide") =>
        {
            probe_extent(read, 0, "mp4-ftyp", size).unwrap_or(size)
        }
        // Other video containers: their end is not modelled here.
        ext if VIDEO_EXTENSIONS_NO_TAIL.contains(&ext) => size,
        _ => 0,
    };
    if end < size {
        vec![(end, size)]
    } else {
        Vec::new()
    }
}

fn le32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4 bytes"))
}

/// Largest AVI index read for its last chunk.
const MAX_INDEX: u64 = 64 * 1024 * 1024;
/// Chunks followed when a recording has no index.
const MAX_CHAIN: usize = 1_000_000;
/// Top-level chunks looked at for the `movi` list.
const MAX_TOP_CHUNKS: usize = 64;

/// How much of an AVI's `movi` list its recording uses.
struct MoviUse {
    /// Where the last recorded chunk ends.
    used: u64,
    /// Where the list ends by its size field.
    end: u64,
    /// Where the list and the index behind it end.
    content_end: u64,
}

/// A preallocated `movi` list is longer than its recording: the index names
/// the last chunk; without one (power cut) the chunks are followed until
/// they stop.
fn movi_use(size: u64, read: &ReadAt<'_>) -> Option<MoviUse> {
    let mut at = 12u64;
    let mut list = None;
    // `hdrl`, `JUNK` and `movi` are the first few chunks. Zeros or other
    // bytes that name no chunk end the walk: read 8 bytes at a time, a
    // preallocated file cut off after its header would take hours.
    for _ in 0..MAX_TOP_CHUNKS {
        let id = read(at, 12).filter(|id| id.len() == 12)?;
        if !id[..4].iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
            return None;
        }
        let length = u64::from(le32(&id, 4));
        if &id[..4] == b"LIST" && &id[8..] == b"movi" {
            list = Some((at, length));
            break;
        }
        at = at.checked_add(8 + length + (length & 1))?;
    }
    let (list, length) = list?;
    let fourcc = list + 8;
    let end = list + 8 + length;
    if end > size || length <= 4 {
        return None;
    }
    let index_at = end + (end & 1);
    let index_bytes = read(index_at, 8)
        .filter(|next| next.len() == 8 && &next[..4] == b"idx1")
        .map(|next| u64::from(le32(&next, 4)))
        .filter(|len| (16..=MAX_INDEX).contains(len));
    let indexed = || -> Option<u64> {
        let index = read(index_at + 8, index_bytes?)?;
        let first = index.get(..16)?;
        // Offsets count from the list's name, in some files from byte 0.
        let from = [fourcc, 0].into_iter().find(|from| {
            read(from + u64::from(le32(first, 8)), 4).is_some_and(|id| id == first[..4])
        })?;
        index
            .chunks_exact(16)
            .map(|entry| from + u64::from(le32(entry, 8)) + 8 + u64::from(le32(entry, 12)))
            .max()
    };
    let chained = || -> Option<u64> {
        let mut at = fourcc + 4;
        for _ in 0..MAX_CHAIN {
            let next = read(at, 9)?;
            let is_chunk = |id: Option<&[u8]>| id.is_some_and(crate::video_repair::is_movi_id);
            // A chunk of odd length may or may not be padded.
            let pad = u64::from(!is_chunk(next.get(..4)));
            if pad == 1 && !is_chunk(next.get(1..5)) {
                break;
            }
            let Some(header) = read(at + pad, 8).filter(|header| header.len() == 8) else {
                break;
            };
            let to = at + pad + 8 + u64::from(le32(&header, 4));
            if to > end {
                break;
            }
            at = to;
        }
        (at > fourcc + 4).then_some(at)
    };
    let used = indexed().or_else(chained)?.min(end);
    Some(MoviUse {
        used,
        end,
        content_end: index_bytes.map_or(end, |len| index_at + 8 + len).min(size),
    })
}

/// Long recordings go on in further `RIFF AVIX` parts: the end of the last.
fn after_avix(mut end: u64, size: u64, read: &ReadAt<'_>) -> u64 {
    while end + 12 <= size {
        let Some(next) = read(end, 12)
            .filter(|next| next.len() == 12 && &next[..4] == b"RIFF" && &next[8..] == b"AVIX")
        else {
            break;
        };
        end += 8 + u64::from(le32(&next, 4));
    }
    end.min(size)
}

/// Video containers whose content end is not modelled (no tail scan).
const VIDEO_EXTENSIONS_NO_TAIL: &[&str] = &[
    "ts", "mts", "m2ts", "dav", "h264", "h265", "264", "265", "mkv", "wmv", "asf", "flv", "3gp",
    "webm", "mpg", "mpeg",
];

/// Consecutive unit addresses as `(first, count)` runs, order kept.
fn compress_units(units: &[u64]) -> Vec<(u64, u64)> {
    let mut runs: Vec<(u64, u64)> = Vec::new();
    for &unit in units {
        match runs.last_mut() {
            Some((start, count)) if *start + *count == unit => *count += 1,
            _ => runs.push((unit, 1)),
        }
    }
    runs
}

/// Grades every deleted video entry and carves the unallocated space of
/// the newest inspected image; writes `db/filesystem/recovery-candidates-
/// <unix>.jsonl` (plus the free-unit map and a summary) and one
/// `recovery-scan` event in `evidence/logs/tsk-audit.jsonl`.
///
/// Sleuth Kit is the reader whenever it is installed; without it a FAT32 /
/// exFAT image is read by the built-in reader ([`Backend::Native`]).
pub fn scan_deleted(
    case_dir: &Path,
    progress: Option<&ScanProgress<'_>>,
) -> Result<ScanSummary, String> {
    // An image the built-in reader listed has no inodes Sleuth Kit knows.
    let backend = if sleuth_kit_present() && !crate::native_image::listed_natively(case_dir) {
        Backend::SleuthKit
    } else {
        Backend::Native
    };
    scan_deleted_with(case_dir, progress, backend)
}

/// [`scan_deleted`] with the reader chosen by the caller.
pub fn scan_deleted_with(
    case_dir: &Path,
    progress: Option<&ScanProgress<'_>>,
    backend: Backend,
) -> Result<ScanSummary, String> {
    // The finds are named by the listing: it must be this image's.
    if let Ok(target) = newest_inspection(case_dir) {
        crate::card_volume::require_inspected(case_dir, Path::new(&target.image), target.offset)?;
    }
    match backend {
        Backend::SleuthKit => scan_deleted_tsk(case_dir, progress),
        Backend::Native => scan_deleted_native(case_dir, progress),
    }
}

/// Writes the candidate rows of a scan as JSONL and returns the path.
pub(crate) fn write_candidates(
    case_dir: &Path,
    scanned_unix: u64,
    candidates: &[RecoveryCandidate],
) -> Result<PathBuf, String> {
    write_run(case_dir, &scanned_unix.to_string(), candidates)
}

/// The volume of an image, whatever its path or container. Read once per
/// image file: playback asks for it again and again.
pub(crate) fn image_key(path: &Path, offset: u64) -> Option<String> {
    type Seen = HashMap<(PathBuf, u64), (String, String)>;
    static SEEN: std::sync::LazyLock<std::sync::Mutex<Seen>> =
        std::sync::LazyLock::new(Default::default);
    let seen = || SEEN.lock().unwrap_or_else(|e| e.into_inner());
    let stamp = crate::card_volume::image_stamp(path);
    let at = (path.to_owned(), offset);
    if let Some((before, key)) = seen().get(&at)
        && stamp.as_ref() == Some(before)
    {
        return Some(key.clone());
    }
    let mut reader = crate::ewf::open_image(path).ok()?;
    let key = volume_key(&mut reader, offset.checked_mul(512)?)?;
    if let Some(stamp) = stamp {
        seen().insert(at, (stamp, key.clone()));
    }
    Some(key)
}

fn scope_candidates(
    case_dir: &Path,
    rows: &mut [RecoveryCandidate],
    key: Option<String>,
) -> Result<(), String> {
    let Some(first) = rows.first() else {
        return Ok(());
    };
    let stamp = crate::card_volume::image_stamp(Path::new(&first.image_path));
    let card = crate::card_volume::CardVolume::load(
        case_dir,
        Path::new(&first.image_path),
        first.partition_offset,
        key.clone(),
    )?;
    let dir = case_dir.join("db/filesystem");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let origin = dir.join("recovery-origin.json");
    let mut original: serde_json::Value = match fs::read(&origin) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| e.to_string())?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let previous = checked_candidates(case_dir)?;
            let initial = previous.first().unwrap_or(first);
            serde_json::json!([initial.image_path, initial.partition_offset])
        }
        Err(e) => return Err(e.to_string()),
    };
    let offset = original[1].as_u64().ok_or("invalid recovery origin")?;
    let path = original[0]
        .as_str()
        .ok_or("invalid recovery origin")?
        .to_owned();
    let same_path = path == first.image_path;
    if stored(original[2].as_str()).is_none() {
        let known = if same_path && offset == first.partition_offset {
            key.clone()
        } else {
            image_key(Path::new(&path), offset).or_else(|| {
                (offset == first.partition_offset && card.has_image(&path))
                    .then(|| key.clone())
                    .flatten()
            })
        };
        original = serde_json::json!([path, offset, known]);
        crate::util::write_text_atomic(&origin, &original.to_string())
            .map_err(|e| e.to_string())?;
    }
    let original_volume = offset == first.partition_offset
        && match (original[2].as_str(), key.as_deref()) {
            (Some(a), Some(b)) => a == b,
            _ => same_path,
        };
    let source = crate::sha256::digest_bytes(
        format!(
            "{}:{}",
            first.partition_offset,
            key.as_deref().unwrap_or(&first.image_path)
        )
        .as_bytes(),
    );
    for row in rows {
        row.volume_key.clone_from(&key);
        row.image_stamp.clone_from(&stamp);
        let scope = &source[..24];
        // The preview directory belongs to the recovery run. A directory
        // entry's record id belongs to the inspection, even on the first scan.
        if row.source == "deleted-entry"
            && let Some(inode) = &row.inode
        {
            row.id = card.record_id(inode);
        } else if !original_volume {
            row.id = format!("{}:{scope}", row.id);
        }
        if original_volume {
            continue;
        }
        row.preview_path = row.preview_path.replacen(
            "artifacts/Recovery/",
            &format!("artifacts/Recovery/{scope}/"),
            1,
        );
    }
    Ok(())
}

fn write_run(
    case_dir: &Path,
    run: &str,
    candidates: &[RecoveryCandidate],
) -> Result<PathBuf, String> {
    let candidates_path = case_dir
        .join("db/filesystem")
        .join(format!("recovery-candidates-{run}.jsonl"));
    let mut jsonl = String::new();
    for candidate in candidates {
        jsonl.push_str(&serde_json::to_string(candidate).map_err(|err| err.to_string())?);
        jsonl.push('\n');
    }
    crate::util::write_text_atomic(&candidates_path, &jsonl)
        .map_err(|err| format!("failed to write {}: {err}", candidates_path.display()))?;
    Ok(candidates_path)
}

/// The image and volume the built-in reader scans: the newest inspection's
/// image and partition offset when an inspection exists, else the newest
/// registered forensic image with the first FAT32 / exFAT volume its
/// partition table (or bare boot sector) names.
fn native_target(case_dir: &Path) -> Result<(ImageTarget, Vec<String>), String> {
    if newest_named(case_dir, "tsk-inspection-", ".json").is_some() {
        return newest_inspection(case_dir).map(|target| (target, Vec::new()));
    }
    let Some(registered) = crate::case_db::newest_source_path(case_dir, "forensic-image")? else {
        return Err(
            "no filesystem inspection and no registered forensic image; run inspect-image first"
                .to_string(),
        );
    };
    let image_path = crate::tsk::canonical_image_path(Path::new(&registered))?;
    let mut file = crate::ewf::open_image(&image_path)?;
    let volumes = crate::fatfs::find_volumes(&mut file)
        .map_err(|err| format!("{}: {err}", image_path.display()))?;
    let Some((chosen, kind)) = volumes
        .iter()
        .find(|(partition, _)| partition.kind != "EFI System")
        .or(volumes.first())
    else {
        return Err(format!(
            "{}: no FAT32/exFAT volume in the partition table (NTFS and other filesystems need Sleuth Kit)",
            image_path.display()
        ));
    };
    let mut warnings = Vec::new();
    for (partition, other) in &volumes {
        if partition.start != chosen.start {
            warnings.push(format!(
                "이미지에 {} 볼륨이 더 있습니다 (오프셋 {} 바이트, {}) — 첫 {} 볼륨만 검사했습니다",
                other.label(),
                partition.start,
                partition.kind,
                kind.label()
            ));
        }
    }
    Ok((
        ImageTarget {
            image: crate::tsk::tsk_path_string(&image_path),
            offset: chosen.start / 512,
        },
        warnings,
    ))
}

/// Trims `runs` to their first `limit` bytes.
fn trim_runs(runs: &[(u64, u64)], limit: u64) -> Vec<(u64, u64)> {
    let mut left = limit;
    runs.iter()
        .filter_map(|&(offset, bytes)| {
            let take = bytes.min(left);
            left -= take;
            (take > 0).then_some((offset, take))
        })
        .collect()
}

/// The examiner's note for one native candidate: how the entry was found,
/// how its location was decided, what is overwritten, and the entry's own
/// times.
fn native_note(
    entry: &crate::fatfs::Entry,
    layout: &crate::fatfs::Layout,
    grade: &str,
    header: Option<bool>,
    missing_start: bool,
    sniffed: Option<&str>,
    kind: crate::fatfs::FsKind,
) -> String {
    let mut notes = Vec::new();
    notes.push(if entry.orphan_cluster.is_some() {
        "현재 어느 폴더에도 속하지 않는(빈 클러스터에 남은) 디렉터리의 엔트리 — 원래 경로는 알 수 없습니다".to_string()
    } else if entry.deleted {
        format!("{} 삭제 엔트리", kind.label())
    } else if entry.stale {
        "디렉터리 끝 표시 뒤에 남은 엔트리 (삭제 표시는 없음)".to_string()
    } else {
        "삭제된 폴더 안의 엔트리 (자체 삭제 표시는 없음)".to_string()
    });
    notes.push(if layout.exact && layout.outside_units > 0 {
        "exFAT NoFatChain — 엔트리에는 연속 저장으로 기록되어 있습니다".to_string()
    } else if layout.exact {
        "exFAT NoFatChain — 데이터 위치가 정확합니다".to_string()
    } else if kind == crate::fatfs::FsKind::Exfat {
        "FAT 체인을 쓰는 exFAT 파일이라 첫 클러스터부터 연속 저장을 가정했습니다 (지금의 FAT 체인은 다른 파일의 것일 수 있습니다)".to_string()
    } else {
        "FAT 체인이 남아 있지 않아 첫 클러스터부터 연속 저장을 가정했습니다".to_string()
    });
    let overwritten = layout.overwritten_units - layout.outside_units;
    let total = layout.total_units;
    notes.push(match grade {
        "intact" if layout.exact => "데이터 영역을 현재 다른 파일이 쓰고 있지 않습니다".to_string(),
        "intact" => "가정한 데이터 영역을 현재 다른 파일이 쓰고 있지 않습니다 — 나뉘어 저장된 파일이었다면 뒷부분이 다른 내용일 수 있습니다".to_string(),
        "partial" if overwritten == 0 && layout.outside_units > 0 => {
            "읽을 수 있는 앞부분을 현재 다른 파일이 쓰고 있지 않습니다".to_string()
        }
        "partial" if layout.exact => format!(
            "데이터 영역 {overwritten}/{total} 클러스터를 현재 다른 파일이 쓰고 있어 건너뛰었습니다 — 그 부분은 빠져 있습니다"
        ),
        "partial" => format!(
            "데이터 영역 {overwritten}/{total} 클러스터는 현재 다른 파일이 쓰고 있거나 읽을 수 없어 그 앞까지만 읽습니다"
        ),
        "overwritten" => "데이터 영역 전체를 현재 다른 파일이 쓰고 있습니다 — 원래 내용은 남아 있지 않을 가능성이 큽니다".to_string(),
        _ if layout.unplaced() => "데이터 위치를 정할 수 없어 읽지 않습니다".to_string(),
        _ if layout.outside_units > 0 => format!(
            "데이터 영역 {total} 클러스터 중 현재 다른 파일이 쓰는 것으로 확인된 수: {overwritten}"
        ),
        _ if total > 0 => "읽는 자리를 현재 다른 파일이 쓰고 있지 않지만, 이 파일이 있던 자리인지는 확실하지 않습니다".to_string(),
        _ => "유효 길이가 0이라 읽을 데이터가 없습니다".to_string(),
    });
    // The image ends partway through the file.
    let cut = if layout.runs.is_empty() {
        0
    } else {
        layout.beyond_image_units
    };
    if cut > 0 {
        notes.push(format!(
            "이미지가 여기서 끝나 {total} 클러스터 중 {cut}개는 읽을 수 없고, 덮어쓰기 여부도 알 수 없습니다"
        ));
    }
    if layout.outside_units > cut {
        notes.push(format!(
            "{} 클러스터는 읽을 수 있는 볼륨 범위 밖이라 덮어쓰기 여부를 확인할 수 없습니다",
            layout.outside_units - cut
        ));
    } else if layout.truncated && cut == 0 {
        notes.push("기록된 파일 크기가 읽을 수 있는 볼륨 범위를 넘습니다".to_string());
    }
    use crate::fatfs::AliasRefusal;
    match layout.alias {
        Some(_) if layout.alias_refused == Some(AliasRefusal::Superseded) => notes.push(
            "첫 클러스터 상위 워드가 0으로 지워져 있고, 컨테이너 헤더가 맞는 클러스터를 더 나중에 기록된 다른 파일도 가리킵니다 — 남은 영상은 그 파일의 것으로 보고 이 이름으로는 읽지 않습니다".to_string(),
        ),
        Some(_) if layout.alias_refused == Some(AliasRefusal::Owned) => notes.push(
            "첫 클러스터 상위 워드가 0으로 지워져 있고, 컨테이너 헤더가 맞는 클러스터는 다른 엔트리가 자기 시작 위치로 기록한 곳이라 제외했습니다. 기록된 값을 그대로 썼습니다 — 위치가 틀릴 수 있습니다".to_string(),
        ),
        Some((tried, 1)) if layout.last_of_several => notes.push(format!(
            "첫 클러스터 상위 워드가 0으로 지워져 있어 후보 {tried}개 중 컨테이너 헤더가 맞는 클러스터를 골랐습니다. 같은 위치를 가리킬 수 있는 다른 파일이 있어, 기록 시각이 가장 늦은 이 파일의 영상으로 보았습니다"
        )),
        Some((tried, 1)) if layout.unplaced() => notes.push(format!(
            "첫 클러스터 상위 워드가 0으로 지워져 있어 후보 {tried}개 중 컨테이너 헤더가 맞는 클러스터를 찾았지만, 둘 이상의 엔트리가 같은 위치를 가리킬 수 있어 어느 파일의 영상인지 알 수 없습니다"
        )),
        Some((tried, 1)) => notes.push(format!(
            "첫 클러스터 상위 워드가 0으로 지워져 있어 후보 {tried}개 중 컨테이너 헤더가 맞는 클러스터를 골랐습니다"
        )),
        Some((tried, found @ 2..)) => notes.push(format!(
            "첫 클러스터 상위 워드가 0으로 지워져 있고 후보 {tried}개 중 {found}개에 컨테이너 헤더가 있어 어느 것이 이 파일의 영상인지 알 수 없습니다"
        )),
        Some((tried, 0)) => notes.push(format!(
            "첫 클러스터 상위 워드가 0으로 지워져 있고 후보 {tried}개 중 헤더가 맞는 것이 없어 기록된 값을 그대로 썼습니다 — 위치가 틀릴 수 있습니다"
        )),
        None => {}
    }
    if missing_start {
        notes.push("첫 클러스터가 없어 원래 파일의 헤더를 확인할 수 없습니다".to_string());
    } else if header == Some(false) {
        notes.push("첫 단위가 확장자의 컨테이너 시그니처와 맞지 않습니다".to_string());
    }
    if let Some(ext) = sniffed {
        let ext = ext.to_uppercase();
        notes.push(if entry.written_bytes() == 0 {
            format!("이 자리에 {ext} 영상 구조가 보이지만 이 파일이 기록한 것인지는 알 수 없습니다")
        } else if missing_start {
            format!("남은 부분에서 {ext} 영상 구조가 보입니다")
        } else {
            format!("확장자가 없지만 첫 부분이 {ext} 영상 구조입니다 (녹화 중 임시 파일일 수 있음)")
        });
    }
    if let Some(valid) = entry.valid_data_length
        && valid < entry.size
    {
        notes.push(format!(
            "기록된 유효 길이 {valid} B < 크기 {} B — 그 뒤는 기록되지 않은 영역이라 읽지 않습니다",
            entry.size
        ));
    }
    if entry.times.modified.is_some() || entry.times.created.is_some() {
        let zone = match kind {
            crate::fatfs::FsKind::Fat32 => "FAT 시각, 시간대 정보 없음",
            crate::fatfs::FsKind::Exfat => "엔트리에 기록된 시각",
        };
        notes.push(format!(
            "수정 {} · 생성 {} ({zone})",
            entry.times.modified.as_deref().unwrap_or("-"),
            entry.times.created.as_deref().unwrap_or("-")
        ));
    }
    notes.join(" · ")
}

/// [`Backend::Native`]: the deleted / lost directory entries of a FAT32 or
/// exFAT image as candidate rows, graded against the allocation now.
fn scan_deleted_native(
    case_dir: &Path,
    progress: Option<&ScanProgress<'_>>,
) -> Result<ScanSummary, String> {
    let scanned_unix = now_unix()?;
    let (target, warnings) = native_target(case_dir)?;
    let mut summary = ScanSummary {
        backend: Backend::Native.label().to_string(),
        warnings,
        ..ScanSummary::default()
    };
    let file = crate::ewf::open_image(Path::new(&target.image))?;
    let base = target
        .offset
        .checked_mul(512)
        .ok_or("partition offset overflows")?;
    let mut volume = crate::fatfs::Volume::open(file, base).map_err(|err| {
        format!(
            "{} @ sector {}: {err} (Sleuth Kit이 없어 내장 FAT32/exFAT 리더를 썼습니다 — NTFS 등 다른 파일시스템은 Sleuth Kit을 설치해야 검사할 수 있습니다)",
            target.image, target.offset
        )
    })?;
    let (candidates, scan) = native_candidates(
        case_dir,
        &mut volume,
        &target.image,
        target.offset,
        &mut summary,
        progress,
    )?;
    publish_native(
        case_dir,
        scanned_unix,
        &volume,
        (&target.image, target.offset),
        &candidates,
        &scan,
        &mut summary,
    )?;
    Ok(summary)
}

/// The deleted / lost video entries of an open volume as candidate rows;
/// counts them into `summary`.
pub(crate) fn native_candidates<R: Read + std::io::Seek>(
    case_dir: &Path,
    volume: &mut crate::fatfs::Volume<R>,
    image: &str,
    partition_offset: u64,
    summary: &mut ScanSummary,
    progress: Option<&ScanProgress<'_>>,
) -> Result<(Vec<RecoveryCandidate>, crate::fatfs::Scan), String> {
    let kind = volume.kind();
    let unit = volume.cluster_bytes();
    let (scan, free, region) =
        scan_free_space(case_dir, volume, progress).map_err(|err| format!("{}: {err}", image))?;
    summary.unallocated_bytes = scan.free_clusters * unit;
    for limit in &scan.limits {
        summary.warnings.push(format!("리더 한계: {limit}"));
    }

    let base = partition_offset * 512;
    let mut candidates = Vec::new();
    let mut entry_by_first = HashMap::new();
    // Bytes known to belong to an entry. An assumed layout proves nothing:
    // another video starting inside it stays a candidate of its own.
    let mut entry_units = Vec::new();
    let mut history = crate::place_history::PlaceHistory::new(unit);
    let mut places = Vec::new();
    let heap = volume.cluster_count() * unit;
    // A recorder that leaves the high cluster word of its deleted entries
    // alone shows it on the entries of the higher clusters; a zero is then
    // likely the recorded value and no trace of the deletion.
    let keeps_high_word = scan
        .entries
        .iter()
        .any(|entry| entry.deleted && !entry.hi_word_zero);
    for entry in &scan.entries {
        let extension = extension_of(&entry.name);
        let video = crate::tsk::path_has_video_extension(&entry.name);
        if !video && entry.size < MIN_SNIFF_BYTES {
            continue;
        }
        let layout = volume
            .layout(entry, &header_matches)
            .map_err(|err| format!("{}: {err}", entry.name))?;
        // Space set aside with no byte recorded as written: nothing is read
        // as this file, but footage at its place may be linked to its name.
        let reserved = entry.size > 0 && entry.written_bytes() == 0;
        let sniffed = if video {
            None
        } else if reserved {
            volume
                .free_head(layout.first_cluster)
                .map_err(|err| format!("{}: {err}", entry.name))?
                .as_deref()
                .and_then(sniff_video)
        } else {
            sniff_video(&layout.head)
        };
        if !video && sniffed.is_none() {
            continue;
        }
        summary.deleted_entries += 1;
        let overwritten = layout.overwritten_units - layout.outside_units;
        let grade = if layout.unplaced() || layout.outside_units > 0 && layout.runs.is_empty() {
            "unknown"
        } else if layout.outside_units > 0 {
            // Some of it can be read, the rest cannot.
            "partial"
        } else {
            match grade(layout.total_units, overwritten) {
                "intact" if layout.doubtful() => "unknown",
                grade => grade,
            }
        };
        match grade {
            "intact" => summary.intact += 1,
            "partial" => summary.partial += 1,
            "overwritten" => summary.overwritten += 1,
            _ => summary.unknown += 1,
        }
        if grade == "partial" && overwritten == 0 && layout.beyond_image_units > 0 {
            summary.cut += 1;
        }
        // The first surviving run may start in the middle of an exFAT file.
        // Keep sniffed footage, but don't test it as the original header.
        let image_offset = volume
            .cluster_offset(layout.first_cluster)
            .filter(|_| !layout.unplaced());
        let missing_start = layout
            .runs
            .first()
            .is_some_and(|run| Some(run.0) != image_offset);
        let header = if layout.head.is_empty() || missing_start {
            None
        } else if video {
            header_matches(&extension, &layout.head)
        } else {
            Some(true)
        };
        let folder = match entry.orphan_cluster {
            Some(cluster) if entry.folder.is_empty() => format!("[분리된 폴더 #{cluster}]"),
            Some(cluster) => format!("[분리된 폴더 #{cluster}]/{}", entry.folder),
            None => entry.folder.clone(),
        };
        let card_path = if folder.is_empty() {
            entry.name.clone()
        } else {
            format!("{folder}/{}", entry.name)
        };
        // The slot of a directory entry is used again by later recordings,
        // often with the same name and size: another recording, another id.
        let identity = crate::sha256::digest_bytes(
            format!(
                "{}|{}|{}|{:?}|{:?}",
                card_path,
                layout.first_cluster,
                entry.size,
                entry.times.created,
                entry.times.modified
            )
            .as_bytes(),
        );
        let slot = format!("{}-{}", entry.offset, &identity[..8]);
        let key = format!("fat{slot}");
        let (extension, preview_path) = match sniffed {
            Some(ext) => (
                ext.to_string(),
                format!("{}.{ext}", entry_preview_path(&key, &card_path)),
            ),
            None => (extension, entry_preview_path(&key, &card_path)),
        };
        let note = native_note(entry, &layout, grade, header, missing_start, sniffed, kind);
        // A place the zeroed cluster word leaves open is not lined up.
        let lined_up = !layout.doubtful() || keeps_high_word && layout.alias_refused.is_none();
        let byte_runs = layout.runs;
        if !missing_start && let Some((start, _)) = byte_runs.first() {
            entry_by_first.insert((start - base) / SECTOR, candidates.len());
        }
        if layout.exact {
            entry_units.extend(byte_runs.iter().flat_map(|(start, bytes)| {
                let first = (start - base) / SECTOR;
                first..first + bytes.div_ceil(SECTOR)
            }));
        }
        let place = image_offset
            .filter(|_| lined_up)
            // A damaged 64-bit size claims no more than the volume holds.
            .map(|start| (start, entry.written_bytes().min(heap), layout.exact));
        if let Some((start, bytes, _)) = place {
            let modified = entry.times.modified.as_deref();
            if reserved {
                history.add_reserved(&card_path, modified, (start, entry.size.min(heap)));
            } else {
                history.add(&card_path, modified, false, &[(start, bytes)]);
            }
        }
        places.push(place);
        candidates.push(RecoveryCandidate {
            map_run: None,
            kind: ROW_KIND.to_string(),
            id: format!("fat:{slot}"),
            source: SOURCE_FAT_ENTRY.to_string(),
            inode: None,
            card_path: Some(card_path),
            name: entry.name.clone(),
            extension,
            signature: None,
            size_bytes: entry.size,
            size_exact: true,
            image_offset,
            stream_offset: None,
            total_units: layout.total_units,
            overwritten_units: overwritten,
            beyond_image_units: layout.beyond_image_units,
            grade: grade.to_string(),
            header_ok: header,
            preview_path,
            note,
            image_path: image.to_string(),
            volume_key: None,
            image_stamp: None,
            partition_offset,
            unit_bytes: unit,
            stream: default_stream(),
            video_frames: None,
            byte_runs,
            times: Some(entry.times.clone()),
            replaced_by: Vec::new(),
            former_files: Vec::new(),
        });
    }

    if region.hit_cap {
        summary.warnings.push(format!(
            "빈 영역에서 시그니처가 {MAX_HITS}개를 넘어 시그니처 스캔을 멈췄습니다 — 이후 영역은 프레임 구간 스캔만 했습니다"
        ));
    }
    let live = live_files(volume, &scan.live)?;
    for file in &live {
        history.add(&file.path, file.modified.as_deref(), true, &file.runs);
    }
    let history = history.finish();
    for (row, place) in candidates.iter_mut().zip(&places) {
        let Some((start, bytes, exact)) = place else {
            continue;
        };
        let modified = row.times.as_ref().and_then(|t| t.modified.as_deref());
        let replaced = history.replaced(*start, *bytes, modified);
        if !replaced.by.is_empty() {
            row.note.push_str(&format!(
                " · 기록상 이 자리에 나중에 저장된 파일({}순서대로): {}{}",
                if *exact {
                    ""
                } else {
                    "지워진 파일의 위치는 연속 저장으로 가정, "
                },
                if replaced.omitted > 0 {
                    format!("(먼저 저장된 {}개 생략) ", replaced.omitted)
                } else {
                    String::new()
                },
                crate::place_history::names(&replaced.by)
            ));
        }
        if replaced.unordered_units > 0 {
            row.note.push_str(&format!(
                " · {} 클러스터는 시각 기록이 이 영상보다 늦지 않은 파일이 쓰고 있어 순서를 정할 수 없습니다 — 이 영상이 나뉘어 저장되었거나 카메라 시계가 바뀐 경우입니다",
                replaced.unordered_units
            ));
        }
        row.replaced_by = replaced.by;
    }

    entry_units.sort_unstable();
    let entry_units = UnitRuns::from_sorted(entry_units);
    let entries = candidates.len();
    let bytes_at = |region: &UnitRuns, offset: u64, len: u64| -> Vec<(u64, u64)> {
        let intra = offset % SECTOR;
        let units = (intra + len).div_ceil(SECTOR);
        let runs = region
            .physical(offset / SECTOR, units)
            .into_iter()
            .map(|(address, count)| (base + address * SECTOR, count * SECTOR))
            .collect::<Vec<_>>();
        window_runs(runs, intra, len)
    };
    let reader = std::cell::RefCell::new(volume);
    add_region_candidates(
        &ImageTarget {
            image: image.to_string(),
            offset: partition_offset,
        },
        &|offset, len| {
            let mut out = Vec::new();
            let mut volume = reader.borrow_mut();
            volume
                .copy_runs(&bytes_at(&free, offset, len), &mut out)
                .ok()?;
            Some(out)
        },
        SECTOR,
        &Region {
            stream: STREAM_UNALLOCATED,
            runs: &free,
            owners: &[],
            preview_dir: PREVIEW_UNALLOCATED,
            prefix: "u",
            label: "빈 영역",
        },
        &region,
        &|address| entry_units.contains(address),
        Some(&entry_by_first),
        &mut candidates,
        summary,
    );
    for row in &mut candidates[entries..] {
        row.byte_runs = bytes_at(&free, row.stream_offset.unwrap_or(0), row.size_bytes);
    }

    // The part of the live files their recording does not use: a camera that
    // allocates every file at full size leaves older footage there.
    let volume = reader.into_inner();
    let tails = live_tails(volume, &live);
    if !tails.runs.runs.is_empty() {
        let bytes = tails.runs.total() * SECTOR;
        summary.tail_files = tails.files;
        summary.tail_bytes = bytes;
        let probe = crate::video_repair::reference_config(case_dir)
            .map(|(config, _)| crate::video_repair::AvccProbe::new(&config));
        let found = scan_region(
            crate::ewf::RunReader::new(
                volume.reader_mut(),
                tails
                    .runs
                    .runs
                    .iter()
                    .map(|(first, count)| (base + first * SECTOR, count * SECTOR)),
                &|read| {
                    if let Some(progress) = progress {
                        progress(read >> 20, bytes.div_ceil(1 << 20));
                    }
                },
            ),
            probe,
            &|_| {},
        )
        .map_err(|err| format!("{image}: {err}"))?;
        if found.stream_bytes != bytes {
            return Err(format!(
                "남은 파일 뒷부분 {bytes} B 중 {} B만 검사했습니다",
                found.stream_bytes
            ));
        }
        let first = candidates.len();
        let reader = std::cell::RefCell::new(&mut *volume);
        add_region_candidates(
            &ImageTarget {
                image: image.to_string(),
                offset: partition_offset,
            },
            &|offset, len| {
                let mut out = Vec::new();
                let mut volume = reader.borrow_mut();
                volume
                    .copy_runs(&bytes_at(&tails.runs, offset, len), &mut out)
                    .ok()?;
                Some(out)
            },
            SECTOR,
            &Region {
                stream: STREAM_TAILS,
                runs: &tails.runs,
                owners: &tails.owners,
                preview_dir: PREVIEW_TAILS,
                prefix: "t",
                label: "할당 파일 내부(현재 녹화 뒤)",
            },
            &found,
            &|_| false,
            None,
            &mut candidates,
            summary,
        );
        summary.tail_candidates = candidates.len() - first;
        for row in &mut candidates[first..] {
            row.byte_runs = bytes_at(&tails.runs, row.stream_offset.unwrap_or(0), row.size_bytes);
        }
    }

    for row in &mut candidates[entries..] {
        // Where the piece really lies: the stream skips what live files hold.
        // An open end says nothing about the place behind the start.
        let runs = match row.byte_runs.first() {
            Some(&(start, _)) if !row.size_exact => vec![(start, 1)],
            Some(_) => row.byte_runs.clone(),
            None => row
                .image_offset
                .map(|start| vec![(start, if row.size_exact { row.size_bytes } else { 1 })])
                .unwrap_or_default(),
        };
        row.former_files = history.former(&runs);
        if !row.former_files.is_empty() {
            row.note.push_str(&format!(
                " · 기록상 이 자리에 있었던 삭제 파일(최근 순): {}",
                crate::place_history::names(&row.former_files).replace(" → ", ", ")
            ));
        }
    }
    // Direct cards use the serial, size and previous deleted recordings
    // in recover_from_card. Their display label includes the current slot.
    if !image.starts_with(crate::card_recovery::CARD_PREFIX) {
        let base = volume.base();
        let key = crate::card_volume::present(case_dir, Path::new(image), partition_offset).key;
        let key = key.or_else(|| volume_key(volume.reader_mut(), base));
        scope_candidates(case_dir, &mut candidates, key)?;
    }
    Ok((candidates, scan))
}

/// A live file of the volume and where it is.
struct LiveFile {
    path: String,
    size: u64,
    modified: Option<String>,
    runs: Vec<(u64, u64)>,
}

fn live_files<R: Read + std::io::Seek>(
    volume: &mut crate::fatfs::Volume<R>,
    entries: &[crate::fatfs::Entry],
) -> Result<Vec<LiveFile>, String> {
    entries
        .iter()
        .map(|entry| {
            Ok(LiveFile {
                path: entry.card_path(),
                size: entry.size,
                modified: entry.times.modified.clone(),
                runs: volume
                    .file_runs(entry)
                    .map_err(|err| format!("{}: {err}", entry.name))?,
            })
        })
        .collect()
}

/// The unused parts of the live video files, as one stream of sectors.
fn live_tails<R: Read + std::io::Seek>(
    volume: &mut crate::fatfs::Volume<R>,
    files: &[LiveFile],
) -> Tails {
    let base = volume.base();
    let mut tails = Tails {
        runs: UnitRuns::default(),
        owners: Vec::new(),
        files: 0,
    };
    let mut stream = 0u64;
    for file in files.iter().filter(|file| file.size >= MIN_TAIL_FILE) {
        // Only a video says where its recording ends.
        if !crate::tsk::path_has_video_extension(&file.path) {
            continue;
        }
        let stored: u64 = file.runs.iter().map(|run| run.1).sum();
        let reader = std::cell::RefCell::new(&mut *volume);
        let spans = unused_spans(&extension_of(&file.path), stored, &|offset, len| {
            let mut out = Vec::new();
            reader
                .borrow_mut()
                .copy_runs(&slice_runs(&file.runs, offset, len), &mut out)
                .ok()?;
            Some(out)
        });
        let runs: Vec<(u64, u64)> = spans
            .iter()
            .flat_map(|(from, to)| {
                let from = from - from % SECTOR;
                slice_runs(&file.runs, from, to.saturating_sub(from))
            })
            .map(|(start, bytes)| ((start - base) / SECTOR, bytes / SECTOR))
            .filter(|run| run.1 > 0)
            .collect();
        let bytes: u64 = runs.iter().map(|run| run.1 * SECTOR).sum();
        if bytes < MIN_TAIL_BYTES {
            continue;
        }
        tails.owners.push((stream, file.path.clone()));
        tails.files += 1;
        stream += bytes;
        tails.runs.runs.extend(runs);
    }
    tails
}

/// `len` bytes of a file from `skip` on, as reader runs.
fn slice_runs(runs: &[(u64, u64)], skip: u64, len: u64) -> Vec<(u64, u64)> {
    let mut skip = skip;
    let rest: Vec<(u64, u64)> = runs
        .iter()
        .filter_map(|&(start, bytes)| {
            let dropped = skip.min(bytes);
            skip -= dropped;
            (bytes > dropped).then_some((start + dropped, bytes - dropped))
        })
        .collect();
    trim_runs(&rest, len)
}

/// Unit of the built-in reader's free-space addresses.
const SECTOR: u64 = 512;

/// The part of `runs` that holds `len` bytes after the first `skip`.
fn window_runs(mut runs: Vec<(u64, u64)>, skip: u64, len: u64) -> Vec<(u64, u64)> {
    if let Some((start, bytes)) = runs.first_mut() {
        *start += skip;
        *bytes -= skip;
    }
    trim_runs(&runs, len)
}

/// Walks the volume and searches its free space for video in the same read:
/// a card is read once, not twice.
fn scan_free_space<R: Read + std::io::Seek>(
    case_dir: &Path,
    volume: &mut crate::fatfs::Volume<R>,
    progress: Option<&ScanProgress<'_>>,
) -> Result<(crate::fatfs::Scan, UnitRuns, RegionScan), String> {
    let base = volume.base();
    let probe = crate::video_repair::reference_config(case_dir)
        .map(|(config, _)| crate::video_repair::AvccProbe::new(&config));
    let (output, mut input) =
        std::io::pipe().map_err(|err| format!("failed to start the video search: {err}"))?;
    let mut free = UnitRuns::default();
    let (scan, region) = std::thread::scope(|scope| {
        let search = scope.spawn(move || scan_region(output, probe, &|_| {}));
        let scan = volume.scan(
            &mut |done, total| {
                if let Some(progress) = progress {
                    progress(done, total);
                }
            },
            &mut |offset, bytes| {
                let (first, count) = ((offset - base) / SECTOR, bytes.len() as u64 / SECTOR);
                match free.runs.last_mut() {
                    Some((start, run)) if *start + *run == first => *run += count,
                    _ => free.runs.push((first, count)),
                }
                // Fails only when the search ended early; its error is
                // reported below.
                let _ = input.write_all(bytes);
            },
        );
        drop(input);
        let region = search
            .join()
            .unwrap_or_else(|_| Err("the video search of the free space crashed".to_string()));
        (scan, region)
    });
    let (scan, region) = (scan?, region?);
    if region.stream_bytes != free.total() * SECTOR {
        return Err(format!(
            "빈 영역 {} B 중 {} B만 검사했습니다",
            free.total() * SECTOR,
            region.stream_bytes
        ));
    }
    Ok((scan, free, region))
}

/// Writes the rows of [`native_candidates`] and the scan's audit event.
pub(crate) fn publish_native<R: Read + std::io::Seek>(
    case_dir: &Path,
    scanned_unix: u64,
    volume: &crate::fatfs::Volume<R>,
    (image, partition_offset): (&str, u64),
    candidates: &[RecoveryCandidate],
    scan: &crate::fatfs::Scan,
    summary: &mut ScanSummary,
) -> Result<(), String> {
    let unit = volume.cluster_bytes();
    summary.warnings.push(format!(
        "Sleuth Kit 없이 내장 {} 리더로 디렉터리 엔트리, 빈 영역, 남은 영상 파일의 쓰지 않은 뒷부분을 찾았습니다",
        volume.kind().label()
    ));
    let candidates_path = write_candidates(case_dir, scanned_unix, candidates)?;
    summary.candidates_path = candidates_path.clone();
    crate::tsk::append_tsk_audit(
        case_dir,
        &format!(
            "{{\"schema_version\":1,\"event\":\"recovery-scan\",\"backend\":\"fat-native\",\"filesystem\":\"{}\",\"scanned_unix\":{scanned_unix},\"image_path\":\"{}\",\"partition_offset\":{},\"unit_bytes\":{unit},\"unallocated_bytes\":{},\"deleted_entries\":{},\"intact\":{},\"partial\":{},\"overwritten\":{},\"unknown\":{},\"directories\":{},\"orphan_directories\":{},\"live_files\":{},\"carved_candidates\":{},\"frame_runs\":{},\"tail_files\":{},\"tail_bytes\":{},\"tail_candidates\":{},\"candidates_path\":\"{}\",\"reader_limits\":{},\"warnings\":{}}}",
            volume.kind().label(),
            json_escape(image),
            partition_offset,
            summary.unallocated_bytes,
            summary.deleted_entries,
            summary.intact,
            summary.partial,
            summary.overwritten,
            summary.unknown,
            scan.directories,
            scan.orphan_dirs,
            scan.live.len(),
            summary.carved,
            summary.frame_runs,
            summary.tail_files,
            summary.tail_bytes,
            summary.tail_candidates,
            json_escape(&candidates_path.to_string_lossy()),
            crate::audit::json_string_array(&scan.limits),
            crate::audit::json_string_array(&summary.warnings),
        ),
    )?;
    Ok(())
}

/// [`Backend::SleuthKit`]: see [`scan_deleted`].
fn scan_deleted_tsk(
    case_dir: &Path,
    progress: Option<&ScanProgress<'_>>,
) -> Result<ScanSummary, String> {
    let target = newest_inspection(case_dir)?;
    let offset_arg = target.offset.to_string();
    let scanned_unix = now_unix()?;
    let mut summary = ScanSummary {
        backend: Backend::SleuthKit.label().to_string(),
        ..ScanSummary::default()
    };

    let fsstat = crate::util::tool_output_text(&run_tool(
        "fsstat",
        &["-o".into(), offset_arg.clone(), target.image.clone()],
    )?);
    let mut list = spawn_tool(
        "blkls",
        &[
            "-l".into(),
            "-o".into(),
            offset_arg.clone(),
            target.image.clone(),
        ],
    )?;
    let (unit_name, free) = parse_blkls_list(BufReader::new(
        list.stdout.take().expect("piped blkls stdout"),
    ));
    let listed = list.wait().map_err(|err| format!("blkls -l: {err}"))?;
    if !listed.success() {
        return Err("blkls -l failed to list the unallocated units".to_string());
    }
    let unit = unit_bytes(&fsstat, &unit_name);
    let unit_hint = unit.max(1);
    let free_bytes = free.total() * unit;
    summary.unallocated_bytes = free_bytes;

    // Without the listing the free space can still be searched.
    let checked = match crate::lazy_extract::checked_listing(case_dir) {
        Ok(listing) => listing.unwrap_or_default(),
        Err(err) => {
            summary.warnings.push(err);
            Default::default()
        }
    };
    summary.warnings.extend(checked.warning);
    let listing = checked.text;
    let entries = deleted_video_entries(&listing);
    summary.deleted_entries = entries.len();
    // Grows once the allocated-tail region is known.
    let total_work =
        std::sync::atomic::AtomicU64::new(entries.len() as u64 + free_bytes / (1024 * 1024) + 1);
    let done = std::sync::atomic::AtomicU64::new(0);
    let tick = |add: u64| {
        let now = done.fetch_add(add, std::sync::atomic::Ordering::SeqCst) + add;
        let total = total_work.load(std::sync::atomic::Ordering::SeqCst);
        if let Some(report) = progress {
            report(now.min(total), total);
        }
    };

    // Deleted entries: istat + first-unit header, on a small worker pool.
    let probed: std::sync::Mutex<Vec<Probed>> = std::sync::Mutex::new(Vec::new());
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..PROBE_WORKERS.min(entries.len()).max(1) {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let Some(entry) = entries.get(index) else {
                        break;
                    };
                    let mut failure = None;
                    let units = run_tool(
                        "istat",
                        &[
                            "-o".into(),
                            offset_arg.clone(),
                            target.image.clone(),
                            entry.inode.clone(),
                        ],
                    )
                    .inspect_err(|e| failure = Some(e.clone()))
                    .map(|out| parse_istat_units(&String::from_utf8_lossy(&out)))
                    .unwrap_or_default();
                    // Only the units holding the file's bytes matter.
                    let mut units = units;
                    if let Some(size) = entry.size {
                        units.truncate(size.div_ceil(unit_hint).max(1) as usize);
                    }
                    let head = units.first().and_then(|first| {
                        run_tool(
                            "blkcat",
                            &[
                                "-o".into(),
                                offset_arg.clone(),
                                target.image.clone(),
                                first.to_string(),
                                "1".into(),
                            ],
                        )
                        .inspect_err(|e| failure = Some(e.clone()))
                        .ok()
                    });
                    let sniffed = if entry.sniff {
                        head.as_deref().and_then(sniff_video)
                    } else {
                        None
                    };
                    let header = if entry.sniff {
                        sniffed.map(|_| true)
                    } else {
                        head.as_deref()
                            .and_then(|head| header_matches(&extension_of(&entry.path), head))
                    };
                    probed
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push((index, units, header, sniffed, failure));
                    tick(1);
                }
            });
        }
    });
    let mut probed = probed.into_inner().unwrap_or_else(|e| e.into_inner());
    probed.sort_by_key(|(index, ..)| *index);

    let mut candidates = Vec::new();
    let mut entry_units: Vec<u64> = Vec::new();
    let mut entry_by_first: HashMap<u64, usize> = HashMap::new();
    summary.deleted_entries = 0;
    let mut unread = Vec::new();
    for (index, units, header, sniffed, failure) in probed {
        let entry = &entries[index];
        // An extensionless deleted file whose head is no video container is
        // not a video candidate.
        if entry.sniff && sniffed.is_none() && failure.is_none() {
            continue;
        }
        summary.deleted_entries += 1;
        // TSK recovers a deleted FAT file as one run from its first cluster
        // but SKIPS clusters a live file holds now: a jump in the unit list
        // is data of the original file that is gone, and the run continues
        // past it into unrelated free space.
        let skipped = skipped_units(&units);
        let overwritten =
            units.iter().filter(|unit| !free.contains(**unit)).count() as u64 + skipped;
        let total = units.len() as u64 + skipped;
        let grade = if entry.sniff && failure.is_some() {
            "unknown"
        } else {
            grade(total, overwritten)
        };
        match grade {
            "intact" => summary.intact += 1,
            "partial" => summary.partial += 1,
            "overwritten" => summary.overwritten += 1,
            _ => summary.unknown += 1,
        }
        if let Some(first) = units.first() {
            entry_by_first.insert(*first, candidates.len());
        }
        entry_units.extend(&units);
        let mut notes = Vec::new();
        if let Some(error) = failure {
            notes.push(format!(
                "inode {}: 파일 헤더 확인 불가 ({error})",
                entry.inode
            ));
            unread.push(entry.inode.as_str());
        }
        match grade {
            "intact" => notes.push("삭제 엔트리의 데이터 영역을 현재 다른 파일이 쓰고 있지 않습니다 (덮어쓰기 흔적 없음)".to_string()),
            "partial" if skipped > 0 => notes.push(format!(
                "데이터 영역 {overwritten}/{total} 단위를 현재 다른 파일이 쓰고 있어 건너뛰었습니다 — 그 뒤로 읽히는 부분은 원래 영상이 아닐 수 있습니다"
            )),
            "partial" => notes.push(format!(
                "데이터 영역 {overwritten}/{total} 단위를 현재 다른 파일이 쓰고 있습니다 — 그 부분은 다른 내용입니다"
            )),
            "overwritten" => notes.push("데이터 영역 전체를 현재 다른 파일이 쓰고 있습니다 — 원래 내용은 남아 있지 않을 가능성이 큽니다".to_string()),
            _ => notes.push("데이터 위치를 확인하지 못했습니다".to_string()),
        }
        if header == Some(false) {
            notes.push("첫 단위가 확장자의 컨테이너 시그니처와 맞지 않습니다".to_string());
        }
        // An extensionless entry is read out under its sniffed container's
        // extension so it plays as what it is.
        let (extension, preview_path) = match sniffed {
            Some(ext) => {
                notes.push(format!(
                    "확장자가 없지만 첫 부분이 {} 영상 구조입니다 (녹화 중 임시 파일일 수 있음)",
                    ext.to_uppercase()
                ));
                (
                    ext.to_string(),
                    format!("{}.{ext}", entry_preview_path(&entry.inode, &entry.path)),
                )
            }
            None => (
                extension_of(&entry.path),
                entry_preview_path(&entry.inode, &entry.path),
            ),
        };
        candidates.push(RecoveryCandidate {
            map_run: None,
            kind: ROW_KIND.to_string(),
            id: format!("fls:{}", entry.inode),
            source: "deleted-entry".to_string(),
            inode: Some(entry.inode.clone()),
            card_path: Some(entry.path.clone()),
            name: entry.path.trim_end_matches("(deleted)").trim().to_string(),
            extension,
            signature: None,
            size_bytes: entry.size.unwrap_or(total * unit),
            size_exact: entry.size.is_some(),
            image_offset: units
                .first()
                .map(|first| target.offset * 512 + first * unit),
            stream_offset: None,
            total_units: total,
            overwritten_units: overwritten,
            beyond_image_units: 0,
            grade: grade.to_string(),
            header_ok: header,
            preview_path,
            note: notes.join(" · "),
            image_path: target.image.clone(),
            volume_key: None,
            image_stamp: None,
            partition_offset: target.offset,
            unit_bytes: unit,
            stream: default_stream(),
            video_frames: None,
            byte_runs: Vec::new(),
            times: None,
            replaced_by: Vec::new(),
            former_files: Vec::new(),
        });
    }
    if !unread.is_empty() {
        summary.warnings.push(format!(
            "삭제 파일 {}개의 헤더를 읽지 못했습니다. inode(최대 10개) {}",
            unread.len(),
            unread[..unread.len().min(10)].join(", ")
        ));
    }
    entry_units.sort_unstable();
    let entry_set = UnitRuns::from_sorted(entry_units);

    // Healthy videos of this card are the reference: headerless H.264/H.265
    // frames are recognised by their codec configuration (and AVI frames
    // later rebuilt with their header).
    let avcc_config = crate::video_repair::reference_config(case_dir).map(|(config, _)| config);
    let probe = || {
        avcc_config
            .as_ref()
            .map(crate::video_repair::AvccProbe::new)
    };
    let scanned_mib = std::cell::Cell::new(0u64);
    let on_bytes = |bytes: u64| {
        let mib = bytes / (1024 * 1024);
        let before = scanned_mib.get();
        if mib > before {
            scanned_mib.set(mib);
            tick(mib - before);
        }
    };

    // Region 1 — unallocated space: every free unit through the signature
    // scan and the frame-run scan in one read.
    let mut stream = spawn_tool(
        "blkls",
        &["-o".into(), offset_arg.clone(), target.image.clone()],
    )?;
    let region = scan_region(
        stream.stdout.take().expect("piped blkls stdout"),
        probe(),
        &on_bytes,
    );
    let _ = stream.kill();
    let _ = stream.wait();
    let region = region?;
    let stream_bytes = region.stream_bytes;
    if region.hit_cap {
        summary.warnings.push(format!(
            "빈 영역에서 시그니처가 {MAX_HITS}개를 넘어 시그니처 스캔을 멈췄습니다 — 이후 영역은 프레임 구간 스캔만 했습니다"
        ));
    }
    let mapping_ok = stream_bytes == free_bytes;
    if !mapping_ok {
        summary.warnings.push(format!(
            "빈 영역 스트림 크기({stream_bytes} B)가 빈 단위 목록({free_bytes} B)과 달라 위치를 확정할 수 없습니다 — 빈 영역 카빙 후보를 만들지 않았습니다"
        ));
    } else {
        let unallocated = Region {
            stream: STREAM_UNALLOCATED,
            runs: &free,
            owners: &[],
            preview_dir: PREVIEW_UNALLOCATED,
            prefix: "u",
            label: "빈 영역",
        };
        add_region_candidates(
            &target,
            &|offset, len| read_stream_bytes(&target.image, &offset_arg, &free, unit, offset, len),
            unit,
            &unallocated,
            &region,
            &|address| entry_set.contains(address),
            Some(&entry_by_first),
            &mut candidates,
            &mut summary,
        );
    }

    // Region 2 — allocated files past their current content: a format-free
    // recorder overwrites a preallocated file from its start and leaves the
    // older recording behind it; reserved recording files hold whole ones.
    let tails = allocated_tails(&listing, &target, &offset_arg, unit, &tick);
    summary.tail_files = tails.files;
    summary.tail_bytes = tails.runs.total() * unit;
    total_work.fetch_add(
        summary.tail_bytes / (1024 * 1024),
        std::sync::atomic::Ordering::SeqCst,
    );
    let mut tail_stream_bytes = 0;
    if !tails.runs.runs.is_empty() {
        scanned_mib.set(0);
        let reader = RunsReader {
            image: &target.image,
            offset_arg: &offset_arg,
            runs: tails.runs.runs.clone().into_iter(),
            child: None,
        };
        let tail_scan = scan_region(reader, probe(), &on_bytes)?;
        tail_stream_bytes = tail_scan.stream_bytes;
        let before = candidates.len();
        let region = Region {
            stream: STREAM_TAILS,
            runs: &tails.runs,
            owners: &tails.owners,
            preview_dir: PREVIEW_TAILS,
            prefix: "t",
            label: "할당 파일 내부(현재 녹화 뒤)",
        };
        add_region_candidates(
            &target,
            &|offset, len| {
                read_stream_bytes(&target.image, &offset_arg, &tails.runs, unit, offset, len)
            },
            unit,
            &region,
            &tail_scan,
            &|_| false,
            None,
            &mut candidates,
            &mut summary,
        );
        summary.tail_candidates = candidates.len() - before;
    }

    let dir = case_dir.join("db/filesystem");
    let run = format!(
        "{scanned_unix}-{:09}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|e| e.to_string())?
            .subsec_nanos()
    );
    scope_candidates(
        case_dir,
        &mut candidates,
        crate::card_volume::present(case_dir, Path::new(&target.image), target.offset).key,
    )?;
    for row in &mut candidates {
        row.map_run = Some(run.clone());
    }
    let map_path = dir.join(format!("unalloc-map-{run}.json"));
    let map = UnallocMap {
        image_path: target.image.clone(),
        partition_offset: target.offset,
        unit_bytes: unit,
        stream_bytes,
        runs: free,
    };
    write_text(
        &map_path,
        &serde_json::to_string(&map).map_err(|err| err.to_string())?,
    )
    .map_err(|err| format!("failed to write {}: {err}", map_path.display()))?;
    let tail_map_path = dir.join(format!("tail-map-{run}.json"));
    let tail_map = UnallocMap {
        image_path: target.image.clone(),
        partition_offset: target.offset,
        unit_bytes: unit,
        stream_bytes: tail_stream_bytes,
        runs: tails.runs,
    };
    write_text(
        &tail_map_path,
        &serde_json::to_string(&tail_map).map_err(|err| err.to_string())?,
    )
    .map_err(|err| format!("failed to write {}: {err}", tail_map_path.display()))?;
    let candidates_path = write_run(case_dir, &run, &candidates)?;
    summary.candidates_path = candidates_path.clone();

    crate::tsk::append_tsk_audit(
        case_dir,
        &format!(
            "{{\"schema_version\":1,\"event\":\"recovery-scan\",\"backend\":\"sleuthkit\",\"scanned_unix\":{scanned_unix},\"image_path\":\"{}\",\"partition_offset\":{},\"unit_bytes\":{unit},\"unallocated_bytes\":{free_bytes},\"stream_bytes\":{stream_bytes},\"deleted_entries\":{},\"intact\":{},\"partial\":{},\"overwritten\":{},\"unknown\":{},\"carved_candidates\":{},\"frame_runs\":{},\"tail_files\":{},\"tail_bytes\":{},\"tail_candidates\":{},\"candidates_path\":\"{}\",\"unalloc_map_path\":\"{}\",\"tail_map_path\":\"{}\",\"blkls_version\":\"{}\",\"warnings\":{}}}",
            json_escape(&target.image),
            target.offset,
            summary.deleted_entries,
            summary.intact,
            summary.partial,
            summary.overwritten,
            summary.unknown,
            summary.carved,
            summary.frame_runs,
            summary.tail_files,
            summary.tail_bytes,
            summary.tail_candidates,
            json_escape(&candidates_path.to_string_lossy()),
            json_escape(&map_path.to_string_lossy()),
            json_escape(&tail_map_path.to_string_lossy()),
            json_escape(&crate::tsk::tsk_command_version("blkls", &["blkls"])),
            crate::audit::json_string_array(&summary.warnings),
        ),
    )?;
    Ok(summary)
}

pub(crate) fn newest_named(case_dir: &Path, prefix: &str, suffix: &str) -> Option<PathBuf> {
    fs::read_dir(case_dir.join("db/filesystem"))
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(prefix) && name.ends_with(suffix))
        })
        .max()
}

pub(crate) fn checked_candidates(case_dir: &Path) -> Result<Vec<RecoveryCandidate>, String> {
    let (rows, error) = readable_candidates(case_dir);
    match error {
        Some(err) => Err(err),
        None => Ok(rows),
    }
}

// The viewer and individual reads can use independently valid rows.
// Summaries and scans still require an intact snapshot.
pub(crate) fn readable_candidates(case_dir: &Path) -> (Vec<RecoveryCandidate>, Option<String>) {
    let mut warning = None;
    match read_candidates(case_dir, &mut warning) {
        Ok(rows) => (rows, warning),
        Err(e) => (Vec::new(), Some(e)),
    }
}
fn read_candidates(
    case_dir: &Path,
    warning: &mut Option<String>,
) -> Result<Vec<RecoveryCandidate>, String> {
    let dir = case_dir.join("db/filesystem");
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    };
    let mut best = None;
    for entry in entries {
        let path = entry.map_err(|e| format!("{}: {e}", dir.display()))?.path();
        if let Some(run) = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_prefix("recovery-candidates-"))
            .and_then(|n| n.strip_suffix(".jsonl"))
        {
            let mut parts = run.split('-').map(|v| v.parse::<u64>().unwrap_or_default());
            let key = (parts.next(), parts.next());
            best = best.max(Some((key, path)));
        }
    }
    let Some((_, path)) = best else {
        return Ok(vec![]);
    };
    let text = fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let run = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap()
        .trim_start_matches("recovery-candidates-");
    let mut rows = Vec::new();
    for (i, line) in text.split(|b| *b == b'\n').enumerate() {
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let parsed = serde_json::from_slice::<RecoveryCandidate>(line)
            .map_err(|e| e.to_string())
            .and_then(|mut row| {
                if row.map_run.as_ref().is_some_and(|v| v != run) {
                    return Err("map run mismatch".into());
                }
                if row.byte_runs.is_empty() && row.stream_offset.is_some() {
                    row.map_run = Some(run.into());
                }
                Ok(row)
            });
        match parsed {
            Ok(row) => rows.push(row),
            Err(err) => {
                warning.get_or_insert_with(|| {
                    format!(
                        "{}:{}: {err} (partial recovery listing)",
                        path.display(),
                        i + 1
                    )
                });
            }
        }
    }
    Ok(rows)
}

/// `(image, partition offset, inode, id)` of the deleted entries an older
/// version gave an id of its own (`fls:<inode>:<24 hex>`), in any search.
pub(crate) fn searched_ids(case_dir: &Path) -> Vec<(String, u64, String, String)> {
    let Ok(entries) = fs::read_dir(case_dir.join("db/filesystem")) else {
        return Vec::new();
    };
    let mut paths: Vec<_> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("recovery-candidates-"))
        })
        .collect();
    paths.sort();
    let mut found = Vec::new();
    for text in paths
        .iter()
        .filter_map(|path| fs::read_to_string(path).ok())
    {
        for line in text.lines().filter(|line| line.contains("deleted-entry")) {
            let row: serde_json::Value = serde_json::from_str(line).unwrap_or_default();
            if let (Some(image), Some(offset), Some(inode), Some(id)) = (
                row["image_path"].as_str(),
                row["partition_offset"].as_u64(),
                row["inode"].as_str(),
                row["id"].as_str(),
            ) && id
                .strip_prefix(&format!("fls:{inode}:"))
                .is_some_and(|tag| tag.len() == 24 && tag.bytes().all(|b| b.is_ascii_hexdigit()))
            {
                found.push((image.into(), offset, inode.into(), id.into()));
            }
        }
    }
    found
}

pub(crate) fn viewer_candidates(case_dir: &Path) -> Vec<serde_json::Value> {
    let (mut rows, warning) = readable_candidates(case_dir);
    // Reopening a pre-fix case must also display the listing's marks before
    // another scan. Keep the on-disk scan and its preview receipts intact.
    if let Some(first) = rows.iter().find(|r| r.source == "deleted-entry")
        && let Ok(volume) = crate::card_volume::CardVolume::load(
            case_dir,
            Path::new(&first.image_path),
            first.partition_offset,
            stored(first.volume_key.as_deref()),
        )
    {
        for row in &mut rows {
            if row.source == "deleted-entry"
                && row.partition_offset == volume.offset
                && volume.holds(&row.image_path, row.volume_key.as_deref())
                && let Some(inode) = &row.inode
            {
                row.id = volume.record_id(inode);
            }
        }
    }
    let mut entries: Vec<_> = rows
        .into_iter()
        .map(|r| serde_json::to_value(r).expect("candidate"))
        .collect();
    if let Some(w) = warning {
        eprintln!("warning: {w}");
        entries.push(serde_json::json!({"kind":"recovery-warning","message":w}));
    }
    entries
}

pub fn latest_candidates_jsonl(case_dir: &Path) -> String {
    let (rows, warning) = readable_candidates(case_dir);
    if let Some(w) = warning {
        eprintln!("warning: {w}");
    }
    rows.iter()
        .map(|r| serde_json::to_string(r).expect("candidate"))
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) fn scanned(case_dir: &Path) -> bool {
    newest_named(case_dir, "recovery-candidates-", ".jsonl").is_some()
}

#[cfg(test)]
pub(crate) fn latest_candidates(case_dir: &Path) -> Vec<RecoveryCandidate> {
    checked_candidates(case_dir).unwrap()
}

pub(crate) fn verify_preview(
    case_dir: &Path,
    row: &RecoveryCandidate,
    target: &Path,
) -> Result<(), String> {
    let lane = crate::audit::read_lane_rows(&case_dir.join("evidence/logs/tsk-audit.jsonl"))?;
    // Audit paths are absolute, but the case root may have moved.
    let relative = |path: &str| {
        let path = path.replace('\\', "/");
        path.rsplit_once("/artifacts/Recovery/")
            .map(|(_, tail)| tail.to_owned())
            .or_else(|| path.strip_prefix("artifacts/Recovery/").map(str::to_owned))
    };
    let logged = |path: &Path| {
        let key = relative(path.to_str()?)?;
        lane.usable()
            .rev()
            .find(|entry| {
                entry.value["output_path"]
                    .as_str()
                    .and_then(relative)
                    .as_ref()
                    == Some(&key)
            })
            .map(|entry| &entry.value)
    };
    let same_volume = |entry: &serde_json::Value| {
        let read = stored(entry["volume_key"].as_str());
        if let (Some(read), Some(searched)) = (read, stored(row.volume_key.as_deref())) {
            return read == searched;
        }
        entry["image_path"] == row.image_path
            || entry["image_path"].as_str().is_some_and(|old| {
                if old.starts_with(crate::card_recovery::CARD_PREFIX) {
                    return false;
                }
                let Ok(bytes) = fs::read(case_dir.join("db/filesystem/recovery-origin.json"))
                else {
                    return false;
                };
                let Ok(origin) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
                    return false;
                };
                origin[0] == old
                    && origin[1] == row.partition_offset
                    && origin[2].is_string()
                    && image_key(Path::new(&row.image_path), row.partition_offset).as_deref()
                        == origin[2].as_str()
            })
    };
    let matches = |entry: &serde_json::Value| {
        same_volume(entry)
            && entry["partition_offset"] == row.partition_offset
            && (entry["id"] == row.id
                || entry["candidate_id"] == row.id
                || (entry["event"] == "recover-inode"
                    && entry.get("candidate_id").is_none()
                    && row.source == "deleted-entry"
                    && row.inode.is_some()
                    && entry["inode"].as_str() == row.inode.as_deref()))
    };
    if let Some(entry) = logged(target)
        && entry["sha256"] == crate::media_receipt::review_digest(target)?
        && let Some(read) = [Some(entry), logged(&target.with_extension("raw"))]
            .into_iter()
            .flatten()
            .find(|read| {
                matches(read)
                    && (*read == entry
                        || entry["event"] == "repair-video"
                            && read["sha256"] == entry["source_sha256"])
            })
    {
        return compare_with_image(case_dir, row, read, target);
    }
    Err(format!(
        "{}: recovery source or output hash unverified",
        target.display()
    ))
}

/// The image of this scan may be another file than the one `read` was read
/// from. Equal digests of the volume leave a difference in places they do
/// not cover, such as sectors only one of the two could read.
fn compare_with_image(
    case_dir: &Path,
    row: &RecoveryCandidate,
    read: &serde_json::Value,
    target: &Path,
) -> Result<(), String> {
    // Playback asks for every byte range; a file is compared once.
    static COMPARED: std::sync::LazyLock<std::sync::Mutex<HashMap<PathBuf, [String; 2]>>> =
        std::sync::LazyLock::new(Default::default);
    let compared = || COMPARED.lock().unwrap_or_else(|e| e.into_inner());
    let image = Path::new(&row.image_path);
    // Not at hand (or a card): the record above is what there is.
    let (Some(now), Some(file)) = (
        crate::card_volume::image_stamp(image),
        crate::media_receipt::stamp(target),
    ) else {
        return Ok(());
    };
    let stamps = [now, file];
    if read["image_stamp"] == stamps[0] || compared().get(target) == Some(&stamps) {
        return Ok(());
    }
    if crate::card_volume::settled(case_dir, image, row.partition_offset).is_some_and(|key| {
        row.volume_key
            .as_ref()
            .is_some_and(|searched| *searched != key)
    }) {
        // Another image was saved over the one searched.
        return Ok(());
    }
    let digest = crate::tsk::recorded_digest(image, read);
    match digest {
        Ok(digest) if read["sha256"] == digest => {
            compared().insert(target.to_owned(), stamps);
            Ok(())
        }
        Ok(_) => Err(format!(
            "{}: differs from what {} holds at this place; move the file away to read it again",
            target.display(),
            image.display()
        )),
        Err(err) => {
            eprintln!(
                "warning: {}: not compared with the image: {err}",
                target.display()
            );
            Ok(())
        }
    }
}

/// Makes `path` exist when it is the preview path of a candidate of the
/// newest scan, reading that one candidate out of the image. `Ok(false)`
/// when `path` is no such candidate.
pub fn ensure_candidate(case_dir: &Path, path: &Path) -> Result<bool, String> {
    let wanted = path_key(&crate::util::strip_windows_extended_prefix(path));
    let roots: Vec<PathBuf> = [
        Some(case_dir.to_path_buf()),
        crate::util::canonicalize_display(case_dir).ok(),
    ]
    .into_iter()
    .flatten()
    .collect();
    let recovery_root = |root: &Path| path_key(&root.join("artifacts").join("Recovery"));
    if !roots
        .iter()
        .any(|root| wanted.starts_with(&recovery_root(root)))
    {
        return Ok(false);
    }
    let (candidates, warning) = readable_candidates(case_dir);
    if let Some(w) = &warning {
        eprintln!("warning: {w}");
    }
    let Some((target, candidate)) = candidates.iter().find_map(|candidate| {
        roots
            .iter()
            .map(|root| root.join(&candidate.preview_path))
            .find(|full| path_key(full) == wanted)
            .map(|full| (full, candidate))
    }) else {
        return warning.map_or(Ok(false), Err);
    };
    let lock = crate::lazy_extract::lock_target(case_dir, &wanted)?;
    if target.is_file() {
        verify_preview(case_dir, candidate, &target)?;
        return Ok(true);
    }
    if candidate.volume_key.is_some() {
        let image = Path::new(&candidate.image_path);
        crate::card_volume::require_same(
            image,
            candidate.volume_key.as_deref(),
            &crate::card_volume::present(case_dir, image, candidate.partition_offset),
        )?;
    }
    let read = match candidate.source.as_str() {
        "deleted-entry" => read_deleted_entry(case_dir, candidate, &target),
        SOURCE_FAT_ENTRY => read_fat_entry(case_dir, candidate, &target),
        _ => read_unallocated(case_dir, candidate, &target),
    };
    drop(lock);
    match read {
        Ok(()) => {
            validate_in_background(case_dir, &target);
            Ok(true)
        }
        Err(_) if target.is_file() => verify_preview(case_dir, candidate, &target).map(|()| true),
        Err(err) => Err(format!("{}: {err}", candidate.name)),
    }
}

/// Reads a [`SOURCE_FAT_ENTRY`] candidate out by its recorded byte runs
/// (no tool), publishes it under `target` and logs a `recover-fat-entry`
/// event with the bytes read and their SHA-256.
fn read_fat_entry(
    case_dir: &Path,
    candidate: &RecoveryCandidate,
    target: &Path,
) -> Result<(), String> {
    if candidate.byte_runs.is_empty() {
        return Err(format!(
            "읽을 수 있는 데이터 영역이 없습니다 (등급 {}: {})",
            candidate.grade, candidate.note
        ));
    }
    let mut image = open_image(candidate)?;
    publish_fat_entry(case_dir, candidate, target, &mut |sink| {
        crate::fatfs::copy_runs(&mut image, &candidate.byte_runs, sink).map(|written| (written, 0))
    })
}

/// The image a candidate of the built-in reader is read from. A card is
/// not read again: what matters was read out while it was plugged in.
fn open_image(candidate: &RecoveryCandidate) -> Result<Box<dyn crate::ewf::ImageRead>, String> {
    if candidate
        .image_path
        .starts_with(crate::card_recovery::CARD_PREFIX)
    {
        return Err(
            "카드를 분석할 때 꺼내지 못한 영상입니다 — 같은 카드를 꽂고 작업 메뉴의 '삭제 영상 찾기'를 다시 실행하십시오"
                .to_string(),
        );
    }
    crate::ewf::open_image(Path::new(&candidate.image_path))
}

/// Copies an entry's bytes to the sink; answers `(bytes written, of them
/// unreadable and zeroed)`.
pub(crate) type CopyEntry<'a> = dyn FnMut(&mut dyn Write) -> Result<(u64, u64), String> + 'a;

/// Writes what `copy` reads for `candidate` to `target` and logs it.
pub(crate) fn publish_fat_entry(
    case_dir: &Path,
    candidate: &RecoveryCandidate,
    target: &Path,
    copy: &mut CopyEntry<'_>,
) -> Result<(), String> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| format!("failed to create {}: {err}", parent.display()))?;
    }
    let part = crate::join::pid_part_path(target, std::process::id());
    crate::join::remove_file_retry(&part)?;
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part)
        .map_err(|err| format!("failed to create {}: {err}", part.display()))?;
    let mut sink = std::io::BufWriter::with_capacity(1024 * 1024, file);
    let copied = copy(&mut sink).and_then(|written| {
        sink.flush()
            .map(|()| written)
            .map_err(|err| format!("write failed: {err}"))
    });
    drop(sink);
    let (written, unreadable) = match copied {
        Ok(counts) => counts,
        Err(err) => {
            let _ = fs::remove_file(&part);
            return Err(err);
        }
    };
    let sha256 = crate::audit::digest_file(&part)?;
    match crate::join::publish_part_as(&part, target) {
        Ok(true) => {}
        Ok(false) => {
            let _ = fs::remove_file(&part);
            return Ok(());
        }
        Err(err) => {
            let _ = fs::remove_file(&part);
            return Err(err);
        }
    }
    let runs: Vec<String> = candidate
        .byte_runs
        .iter()
        .map(|(offset, bytes)| format!("[{offset},{bytes}]"))
        .collect();
    crate::tsk::append_tsk_audit(
        case_dir,
        &format!(
            "{{\"schema_version\":1,\"event\":\"recover-fat-entry\",\"backend\":\"fat-native\",\"recovered_unix\":{},\"id\":\"{}\",\"image_path\":\"{}\",{},\"partition_offset\":{},\"card_path\":\"{}\",\"byte_runs\":[{}],\"declared_size\":{},\"size_bytes\":{written},\"unreadable_bytes\":{unreadable},\"total_units\":{},\"overwritten_units\":{},\"beyond_image_units\":{},\"grade\":\"{}\",\"output_path\":\"{}\",\"sha256\":\"{sha256}\",\"validation_status\":\"candidate-unvalidated\"}}",
            now_unix()?,
            json_escape(&candidate.id),
            json_escape(&candidate.image_path),
            source_fields(candidate),
            candidate.partition_offset,
            json_escape(candidate.card_path.as_deref().unwrap_or_default()),
            runs.join(","),
            candidate.size_bytes,
            candidate.total_units,
            candidate.overwritten_units,
            candidate.beyond_image_units,
            json_escape(&candidate.grade),
            json_escape(&target.to_string_lossy()),
        ),
    )
}

fn read_deleted_entry(
    case_dir: &Path,
    candidate: &RecoveryCandidate,
    target: &Path,
) -> Result<(), String> {
    let context = crate::tsk::RecoverContext::new(Path::new(&candidate.image_path), "icat")?;
    let options = deleted_entry_options(candidate, target);
    crate::tsk::recover_candidate(case_dir, &context, &options, true, Some(candidate)).map(|_| ())
}

fn deleted_entry_options(
    candidate: &RecoveryCandidate,
    target: &Path,
) -> crate::tsk::TskRecoverOptions {
    crate::tsk::TskRecoverOptions {
        partition_offset: candidate.partition_offset,
        inode: candidate.inode.clone().unwrap_or_default(),
        output_path: Some(target.to_path_buf()),
        recover_deleted: true,
        include_slack: false,
        skip_sparse_holes: false,
        icat_bin: "icat".to_string(),
        timeout_secs: None,
        extract: false,
    }
}

/// What a read-out record says about the image it was read from.
fn source_fields(candidate: &RecoveryCandidate) -> String {
    let stamp = crate::card_volume::image_stamp(Path::new(&candidate.image_path));
    format!(
        "\"volume_key\":{},\"image_stamp\":{}",
        crate::audit::optional_string(candidate.volume_key.as_deref()),
        crate::audit::optional_string(stamp.as_deref())
    )
}

/// Writes at most `limit` bytes after skipping `skip` (an unallocated
/// candidate starts inside its first unit and ends at its span).
struct Window<W> {
    inner: W,
    skip: u64,
    limit: u64,
}

impl<W: Write> Window<W> {
    fn feed(&mut self, mut bytes: &[u8]) -> std::io::Result<()> {
        if self.skip > 0 {
            let drop = (self.skip as usize).min(bytes.len());
            bytes = &bytes[drop..];
            self.skip -= drop as u64;
        }
        let take = (self.limit as usize).min(bytes.len());
        self.inner.write_all(&bytes[..take])?;
        self.limit -= take as u64;
        Ok(())
    }
}

/// Streams `(address, count)` units into the sink; answers how many of the
/// bytes were unreadable and zeroed.
type ReadUnits<'a> =
    dyn FnMut(u64, u64, &mut dyn FnMut(&[u8]) -> std::io::Result<()>) -> Result<u64, String> + 'a;

/// Where the units of a free-space candidate are.
struct UnitSpan {
    unit: u64,
    /// Bytes to skip in the first unit.
    intra: u64,
    runs: Vec<(u64, u64)>,
    /// `blkcat` version, `None` for the built-in reader.
    tool: Option<String>,
}

/// A sink closure as a writer.
struct Feed<'a>(&'a mut dyn FnMut(&[u8]) -> std::io::Result<()>);

impl Write for Feed<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        (self.0)(bytes).map(|()| bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Reads a free-space candidate of the built-in reader out with `copy`
/// (which copies `(byte offset, bytes)` runs, see [`CopyEntry`]).
pub(crate) fn read_native_region(
    case_dir: &Path,
    candidate: &RecoveryCandidate,
    target: &Path,
    copy: &mut CopyRuns<'_>,
) -> Result<(), String> {
    let span = UnitSpan {
        unit: 1,
        intra: 0,
        runs: candidate.byte_runs.clone(),
        tool: None,
    };
    publish_region(
        case_dir,
        candidate,
        target,
        &span,
        &mut |at, count, sink| {
            copy(&[(at, count)], &mut Feed(sink)).map(|(_, unreadable)| unreadable)
        },
    )
}

/// Reads the bytes of a headerless frame run out as they are, to `.raw`
/// next to `target`.
pub(crate) fn read_native_frames(
    case_dir: &Path,
    candidate: &RecoveryCandidate,
    target: &Path,
    copy: &mut CopyRuns<'_>,
) -> Result<(), String> {
    let raw = target.with_extension("raw");
    if raw.is_file() {
        return Ok(());
    }
    let as_read = RecoveryCandidate {
        signature: Some("frame-run".to_string()),
        ..candidate.clone()
    };
    read_native_region(case_dir, &as_read, &raw, copy)
}

/// Copies byte runs to the sink; answers like [`CopyEntry`].
pub(crate) type CopyRuns<'a> =
    dyn FnMut(&[(u64, u64)], &mut dyn Write) -> Result<(u64, u64), String> + 'a;

/// How a headerless frame run is rebuilt (`None`: the candidate is a file).
pub(crate) fn frame_kind(candidate: &RecoveryCandidate) -> Option<crate::frame_carve::RunKind> {
    match candidate.signature.as_deref() {
        Some("avi-frames") => Some(crate::frame_carve::RunKind::AviChunks),
        Some("h264-frames" | "h265-frames") => Some(crate::frame_carve::RunKind::AvccNals),
        _ => None,
    }
}

/// Streams `count` units from `address` (blkcat) into `sink`.
fn blkcat_into(
    map: &UnallocMap,
    address: u64,
    count: u64,
    sink: &mut dyn FnMut(&[u8]) -> std::io::Result<()>,
) -> Result<(), String> {
    let mut child = spawn_tool(
        "blkcat",
        &[
            "-o".into(),
            map.partition_offset.to_string(),
            map.image_path.clone(),
            address.to_string(),
            count.to_string(),
        ],
    )?;
    let mut stdout = child.stdout.take().expect("piped blkcat stdout");
    let mut buffer = vec![0u8; 1024 * 1024];
    let copied = (|| -> Result<(), String> {
        loop {
            let read = stdout
                .read(&mut buffer)
                .map_err(|err| format!("blkcat read failed: {err}"))?;
            if read == 0 {
                return Ok(());
            }
            sink(&buffer[..read]).map_err(|err| format!("write failed: {err}"))?;
        }
    })();
    drop(stdout);
    let status = child.wait().map_err(|err| format!("blkcat: {err}"))?;
    copied?;
    if !status.success() {
        return Err(format!("blkcat failed at unit {address}"));
    }
    Ok(())
}

/// An AVI candidate read in 16 MiB steps until its chunk chain breaks:
/// `(bytes read, where the intact chain ends)`.
fn read_avi_chain(
    span: &UnitSpan,
    limit: u64,
    read: &mut ReadUnits<'_>,
) -> Result<(Vec<u8>, usize), String> {
    let step = (16 * 1024 * 1024 / span.unit).max(1);
    let mut window = Window {
        inner: Vec::new(),
        skip: span.intra,
        limit,
    };
    for &(address, count) in &span.runs {
        let mut offset = 0;
        while offset < count {
            let take = (count - offset).min(step);
            read(address + offset, take, &mut |bytes| window.feed(bytes))?;
            offset += take;
            if let Some(end) = crate::video_repair::avi_data_end(&window.inner, false) {
                return Ok((window.inner, end));
            }
            if window.limit == 0 {
                break;
            }
        }
    }
    let end = crate::video_repair::avi_data_end(&window.inner, true).unwrap_or(window.inner.len());
    Ok((window.inner, end))
}

fn read_unallocated(
    case_dir: &Path,
    candidate: &RecoveryCandidate,
    target: &Path,
) -> Result<(), String> {
    // A headerless frame run: its bytes are read out as they are (the
    // evidence, `.raw`), then rebuilt into a playable file with a healthy
    // video's header at `target`.
    if let Some(kind) = frame_kind(candidate) {
        let raw = target.with_extension("raw");
        if raw.is_file() {
            verify_preview(case_dir, candidate, &raw)?;
        } else {
            let as_read = RecoveryCandidate {
                signature: Some("frame-run".to_string()),
                ..candidate.clone()
            };
            read_unallocated(case_dir, &as_read, &raw)?;
        }
        return crate::video_repair::rebuild_frames(
            case_dir,
            Some((&candidate.image_path, candidate.partition_offset)),
            &raw,
            kind,
            target,
        )
        .map(|_| ());
    }
    if !candidate.byte_runs.is_empty() {
        let mut image = open_image(candidate)?;
        return read_native_region(case_dir, candidate, target, &mut |runs, sink| {
            crate::fatfs::copy_runs(&mut image, runs, sink).map(|written| (written, 0))
        });
    }
    let run = candidate
        .map_run
        .as_deref()
        .ok_or("candidate lacks scan run")?;
    if !run.bytes().all(|b| b.is_ascii_digit() || b == b'-') {
        return Err("invalid map run".into());
    }
    let map_path = case_dir
        .join("db/filesystem")
        .join(format!("{}{run}.json", map_prefix(&candidate.stream)));
    let map: UnallocMap = serde_json::from_str(
        &fs::read_to_string(&map_path)
            .map_err(|err| format!("failed to read {}: {err}", map_path.display()))?,
    )
    .map_err(|err| format!("invalid {}: {err}", map_path.display()))?;
    let stream_offset = candidate
        .stream_offset
        .ok_or_else(|| "candidate has no stream offset".to_string())?;
    if map.unit_bytes == 0
        || map.unit_bytes != candidate.unit_bytes
        || map.partition_offset != candidate.partition_offset
        || map.image_path != candidate.image_path
        || stream_offset
            .checked_add(candidate.size_bytes)
            .is_none_or(|end| end > map.stream_bytes)
    {
        return Err(format!(
            "{}: candidate and block map disagree",
            map_path.display()
        ));
    }
    let unit = map.unit_bytes;
    let intra = stream_offset % unit;
    let units = (intra + candidate.size_bytes).div_ceil(unit);
    let span = UnitSpan {
        unit,
        intra,
        runs: map.runs.physical(stream_offset / unit, units),
        tool: Some(crate::tsk::tsk_command_version("blkcat", &["blkcat"])),
    };
    publish_region(
        case_dir,
        candidate,
        target,
        &span,
        &mut |address, count, sink| blkcat_into(&map, address, count, sink).map(|()| 0),
    )
}

/// Reads the units of `span` for `candidate`, ends them where its structure
/// ends, publishes them under `target` and logs a `recover-unallocated`
/// event.
fn publish_region(
    case_dir: &Path,
    candidate: &RecoveryCandidate,
    target: &Path,
    span: &UnitSpan,
    read: &mut ReadUnits<'_>,
) -> Result<(), String> {
    let mut unreadable = 0u64;
    let mut read = |address: u64,
                    count: u64,
                    sink: &mut dyn FnMut(&[u8]) -> std::io::Result<()>|
     -> Result<u64, String> {
        let zeroed = read(address, count, sink)?;
        unreadable += zeroed;
        Ok(zeroed)
    };
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| format!("failed to create {}: {err}", parent.display()))?;
    }
    let part = crate::join::pid_part_path(target, std::process::id());
    crate::join::remove_file_retry(&part)?;
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part)
        .map_err(|err| format!("failed to create {}: {err}", part.display()))?;
    let signature = candidate.signature.clone().unwrap_or_default();
    let copied = if signature == "riff-avi" {
        // A cut-off AVI declares no usable size: read 16 MiB at a time
        // and stop where its chunk chain breaks, not at the span's end.
        read_avi_chain(span, candidate.size_bytes, &mut read).and_then(|(bytes, end)| {
            let mut file = file;
            file.write_all(&bytes[..end])
                .map_err(|err| format!("write failed: {err}"))?;
            Ok(Some((
                bytes.len() as u64,
                end as u64,
                format!(
                    "AVI chunk chain followed: the first chunk that does not parse ends the data at {end} bytes (RIFF/movi size fields ignored)"
                ),
            )))
        })
    } else {
        let mut window = Window {
            inner: std::io::BufWriter::with_capacity(1024 * 1024, file),
            skip: span.intra,
            limit: candidate.size_bytes,
        };
        let streamed = span
            .runs
            .iter()
            .try_for_each(|&(address, count)| {
                read(address, count, &mut |bytes| window.feed(bytes)).map(|_| ())
            })
            .and_then(|()| {
                window
                    .inner
                    .flush()
                    .map_err(|err| format!("write failed: {err}"))
            });
        drop(window);
        streamed.map(|()| None)
    };
    let (available, extent, boundary_note) = match copied {
        Err(err) => {
            let _ = fs::remove_file(&part);
            return Err(err);
        }
        Ok(Some(avi)) => avi,
        Ok(None) => {
            let available = fs::metadata(&part).map(|meta| meta.len()).unwrap_or(0);
            let (extent, note) = crate::carve::refine_extent_in_file(
                &part,
                &signature,
                &candidate.extension,
                available,
            );
            (available, extent.min(available), note)
        }
    };
    fs::OpenOptions::new()
        .write(true)
        .open(&part)
        .and_then(|file| file.set_len(extent))
        .map_err(|err| format!("failed to trim {}: {err}", part.display()))?;
    let sha256 = crate::audit::digest_file(&part)?;
    match crate::join::publish_part_as(&part, target) {
        Ok(true) => {}
        Ok(false) => {
            let _ = fs::remove_file(&part);
            return Ok(());
        }
        Err(err) => {
            let _ = fs::remove_file(&part);
            return Err(err);
        }
    }
    let used: Vec<String> = span
        .runs
        .iter()
        .map(|(address, count)| format!("[{address},{count}]"))
        .collect();
    crate::tsk::append_tsk_audit(
        case_dir,
        &format!(
            "{{\"schema_version\":1,\"event\":\"recover-unallocated\",\"recovered_unix\":{},\"id\":\"{}\",\"image_path\":\"{}\",{},\"partition_offset\":{},\"unit_bytes\":{},\"stream_offset\":{},\"image_offset\":{},\"unit_runs\":[{}],\"read_bytes\":{available},\"unreadable_bytes\":{unreadable},\"size_bytes\":{extent},\"signature\":\"{}\",\"boundary_note\":\"{}\",\"output_path\":\"{}\",\"sha256\":\"{sha256}\",\"validation_status\":\"candidate-unvalidated\",\"blkcat_version\":{}}}",
            now_unix()?,
            json_escape(&candidate.id),
            json_escape(&candidate.image_path),
            source_fields(candidate),
            candidate.partition_offset,
            span.unit,
            candidate.stream_offset.unwrap_or(0),
            crate::model::optional_u64_json(candidate.image_offset),
            used.join(","),
            json_escape(&signature),
            json_escape(&boundary_note),
            json_escape(&target.to_string_lossy()),
            crate::audit::optional_string(span.tool.as_deref()),
        ),
    )
}

/// ffprobe check of a candidate just read out, off the caller's thread: the
/// result lands in `evidence/logs/validation-log.jsonl` (the viewer's
/// status badge) without delaying playback.
fn validate_in_background(case_dir: &Path, target: &Path) {
    let case_dir = case_dir.to_path_buf();
    let target = target.to_string_lossy().to_string();
    let _ = std::thread::Builder::new()
        .name("ft-validate-candidate".into())
        .spawn(move || {
            if let Err(err) = crate::validation::validate_artifact(
                &case_dir,
                &target,
                &crate::validation::ValidationOptions::default(),
            ) {
                eprintln!("warning: validation of {target} failed: {err}");
            }
        });
}

#[cfg(test)]
#[path = "recovery_scan_native_tests.rs"]
mod native_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_runs_merge_and_map_stream_ranges() {
        let runs = UnitRuns::from_sorted([10, 11, 12, 20, 21, 30]);
        assert_eq!(runs.runs, [(10, 3), (20, 2), (30, 1)]);
        assert_eq!(runs.total(), 6);
        assert!(runs.contains(11) && runs.contains(21) && runs.contains(30));
        assert!(!runs.contains(13) && !runs.contains(19) && !runs.contains(31));
        // Stream units 2..5 are image units 12, 20, 21, 30.
        assert_eq!(runs.physical(2, 4), [(12, 1), (20, 2), (30, 1)]);
        assert_eq!(runs.physical(0, 1), [(10, 1)]);
        assert!(runs.physical(6, 1).is_empty());
    }

    #[test]
    fn parses_blkls_list_and_istat_sectors() {
        let list = "class|host|image|first_time|unit\nblkls|unknown||1793000274|Sector\naddr|alloc\n368|f\n369|f\n370|f\n409|f\n";
        let (unit, runs) = parse_blkls_list(std::io::Cursor::new(list));
        assert_eq!(unit, "Sector");
        let (_, mixed) = parse_blkls_list(std::io::Cursor::new("3|f\n4|f\n1|f\n2|f\n3|f\n"));
        assert_eq!(mixed.runs, [(1, 4)]);
        assert_eq!(runs.runs, [(368, 3), (409, 1)]);
        let istat = "Directory Entry: 525\nNot Allocated\nSize: 3016\nName: _T0003~1.AVI\n\nSectors:\n368 369 370 371\n372 373 0 0\n";
        assert_eq!(parse_istat_units(istat), [368, 369, 370, 371, 372, 373]);
        let fsstat = "Sector Size: 512\nCluster Size: 32768\n";
        assert_eq!(unit_bytes(fsstat, "Sector"), 512);
        assert_eq!(unit_bytes(fsstat, "Cluster"), 32768);
    }

    #[test]
    fn grades_and_headers() {
        assert_eq!(grade(0, 0), "unknown");
        assert_eq!(grade(6, 0), "intact");
        assert_eq!(grade(6, 2), "partial");
        assert_eq!(grade(6, 6), "overwritten");
        assert_eq!(skipped_units(&[10, 11, 12, 13]), 0);
        // Clusters 14..=19 belong to a live file now: TSK jumped over them.
        assert_eq!(skipped_units(&[10, 11, 12, 13, 20, 21]), 6);
        assert_eq!(header_matches("avi", b"RIFF\0\0\0\0AVI LIST"), Some(true));
        assert_eq!(header_matches("mp4", b"\0\0\0\x18ftypisom"), Some(true));
        assert_eq!(header_matches("mp4", b"\0\0\0\x08mdat...."), Some(true));
        assert_eq!(header_matches("mp4", b"garbage-garbage"), Some(false));
        assert_eq!(header_matches("txt", b"x"), None);
        assert_eq!(
            entry_preview_path("525", "EVENT/20260920_100000_EVT_1.avi"),
            "artifacts/Recovery/Filesystem/525_20260920_100000_EVT_1.avi"
        );
        assert_eq!(
            entry_preview_path("77", "상시/정상.avi (deleted)"),
            "artifacts/Recovery/Filesystem/77_정상.avi"
        );
    }

    #[test]
    fn probes_container_extents_from_headers() {
        // ftyp(24) + free(8) + mdat(1000) + moov(100), then junk.
        let mut mp4 = Vec::new();
        mp4.extend_from_slice(&24u32.to_be_bytes());
        mp4.extend_from_slice(b"ftypisom");
        mp4.extend_from_slice(&[0; 12]);
        mp4.extend_from_slice(&8u32.to_be_bytes());
        mp4.extend_from_slice(b"free");
        mp4.extend_from_slice(&1000u32.to_be_bytes());
        mp4.extend_from_slice(b"mdat");
        mp4.extend(std::iter::repeat_n(7u8, 992));
        mp4.extend_from_slice(&100u32.to_be_bytes());
        mp4.extend_from_slice(b"moov");
        mp4.extend(std::iter::repeat_n(1u8, 92));
        mp4.extend_from_slice(&[0xFF; 64]);
        let read = |offset: u64, len: u64| {
            let start = offset as usize;
            (start <= mp4.len()).then(|| mp4[start..(start + len as usize).min(mp4.len())].to_vec())
        };
        assert_eq!(probe_extent(&read, 0, "mp4-ftyp", 10_000), Some(1132));
        // A box claiming more than the span is cut at the span.
        assert_eq!(probe_extent(&read, 0, "mp4-ftyp", 500), Some(500));
        let riff = [b"RIFF".as_slice(), &4000u32.to_le_bytes(), b"AVI "].concat();
        let read_riff = |_offset: u64, _len: u64| Some(riff.clone());
        assert_eq!(probe_extent(&read_riff, 0, "riff-avi", 1 << 20), Some(4008));
        assert_eq!(probe_extent(&read_riff, 0, "mpegts-sync", 1 << 20), None);
    }

    #[test]
    fn window_skips_and_limits() {
        let mut window = Window {
            inner: Vec::new(),
            skip: 3,
            limit: 5,
        };
        window.feed(b"ab").unwrap();
        window.feed(b"cdefghij").unwrap();
        assert_eq!(window.inner, b"defgh");
    }
}

#[cfg(test)]
mod binding_tests {
    use super::*;
    fn fixture(tag: &str) -> (PathBuf, RecoveryCandidate) {
        let root = std::env::temp_dir().join(format!("ft-binding-{tag}-{}", std::process::id()));
        let dir = root.join("db/filesystem");
        fs::create_dir_all(&dir).unwrap();
        let row: RecoveryCandidate = serde_json::from_value(serde_json::json!({
        "kind":ROW_KIND,"id":"ucarve:8","source":"unallocated","size_bytes":1,"size_exact":true,
        "name":"x","extension":"mp4","image_path":"A","partition_offset":0,"unit_bytes":512,
        "total_units":1,"overwritten_units":0,"stream_offset":0,"grade":"unknown","note":"",
        "preview_path":"artifacts/Recovery/x.mp4"
        }))
        .unwrap();
        write_candidates(&root, 1, std::slice::from_ref(&row)).unwrap();
        (root, row)
    }
    #[test]
    fn redo_wrong_map() {
        let (root, row) = fixture("wrong");
        let wrong = UnallocMap {
            image_path: "B".into(),
            partition_offset: 99,
            unit_bytes: 0,
            stream_bytes: 1,
            runs: UnitRuns::default(),
        };
        fs::write(
            root.join("db/filesystem/unalloc-map-2.json"),
            serde_json::to_vec(&wrong).unwrap(),
        )
        .unwrap();
        assert!(read_unallocated(&root, &row, &root.join("preview")).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn legacy_inode_preview_follows_the_case_only() {
        let (root, mut row) = fixture("legacy");
        row.source = "deleted-entry".into();
        row.id = "fls:74".into();
        row.inode = Some("74".into());
        let out = root.join(&row.preview_path);
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        fs::create_dir_all(root.join("evidence/logs")).unwrap();
        fs::write(&out, b"A").unwrap();
        crate::tsk::append_tsk_audit(&root,&serde_json::json!({
            "event":"recover-inode","image_path":"A","inode":"74","partition_offset":0,
            "output_path":format!("previous/{}",row.preview_path),"sha256":crate::audit::digest_file(&out).unwrap()
        }).to_string()).unwrap();
        verify_preview(&root, &row, &out).unwrap();
        row.image_path = "B".into();
        assert!(verify_preview(&root, &row, &out).is_err());
        row.image_path = "A".into();
        fs::write(&out, b"B").unwrap();
        assert!(verify_preview(&root, &row, &out).is_err());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn redo_existing_preview() {
        let (root, row) = fixture("preview");
        let out = root.join(row.preview_path);
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        fs::write(&out, b"B").unwrap();
        assert!(ensure_candidate(&root, &out).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn a_torn_row_does_not_hide_its_neighbors() {
        let (root, row) = fixture("partial");
        let mut bytes = Vec::new();
        for i in 0..30 {
            let mut row = row.clone();
            row.id = format!("ucarve:{i}");
            if i == 10 {
                bytes.extend_from_slice(b"{\xff\n");
            }
            bytes.extend(serde_json::to_vec(&row).unwrap());
            bytes.push(b'\n');
        }
        fs::write(
            root.join("db/filesystem/recovery-candidates-2.jsonl"),
            bytes,
        )
        .unwrap();
        assert!(checked_candidates(&root).is_err());
        let seen = viewer_candidates(&root);
        assert_eq!(seen.len(), 31);
        assert_eq!(seen[29]["id"], "ucarve:29");
        assert_eq!(seen[30]["kind"], "recovery-warning");
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn redo_failed_listing() {
        let (root, _) = fixture("list");
        fs::write(root.join("db/videos.jsonl"), "").unwrap();
        fs::write(root.join("db/filesystem/recovery-candidates-2.jsonl"), "{").unwrap();
        assert!(
            crate::client_summary::render(
                &root,
                &crate::client_summary::Moment::parse("2026-01-01 10:00", 0, 1).unwrap()
            )
            .is_err()
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
