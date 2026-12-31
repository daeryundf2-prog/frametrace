use crate::audit;
use crate::checkpoint::{self, ResumeMode, RunCheckpoint};
use crate::util::{json_escape, now_unix, unique_path, write_text_atomic};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

mod extent;
mod frames;
mod mp4;
mod output;
mod reassemble;
mod resume;
mod signatures;
#[cfg(test)]
mod test_fixtures;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_recovery;

pub(crate) use extent::refine_extent_in_file;
use extent::*;
use mp4::*;
use output::*;
use reassemble::*;
use resume::*;
use signatures::*;
pub use signatures::{CarveProgress, find_video_signatures_in};

const CHUNK_SIZE: usize = 1024 * 1024;

/// Overlap must cover the longest signature lookahead: MPEG-TS detection
/// needs 3 more 0x47 syncs at +188/+376/+564 (M2TS: +4 then +196/+388/
/// +580), so 4*188 = 752 bytes covers both.
const OVERLAP_SIZE: usize = 4 * 188;

const DEFAULT_MAX_BYTES: u64 = 512 * 1024 * 1024;

/// Video candidates the scan collects before it stops. A 256 GB dashcam
/// or DVR image holds tens of thousands of clips; the old cap of 64 was
/// spent by the live files at the front of the image.
const DEFAULT_MAX_CANDIDATES: usize = 50_000;

/// JPEG stills have their own budget so snapshots and thumbnails never
/// eat into the video candidates; past it JPEG hits are dropped and the
/// result says so.
const DEFAULT_MAX_IMAGE_CANDIDATES: usize = 5_000;

/// Bytes the run may write in total; reaching it stops carving and is
/// reported with the number of candidates left uncarved.
const DEFAULT_MAX_TOTAL_BYTES: u64 = 1024 * 1024 * 1024 * 1024;

const MIN_CARVE_BYTES: u64 = 16;

/// Longest JPEG a structural walk follows for its EOI marker.
const MAX_JPEG_BYTES: u64 = 64 * 1024 * 1024;

/// Longest DHAV frame accepted when following a chain (a 4K key frame
/// stays far below; a corrupt length field must not claim gigabytes).
const MAX_DHAV_FRAME: u64 = 16 * 1024 * 1024;

/// Signature-scan progress is checkpointed every this many 1 MiB chunks,
/// so a resume repeats at most ~64 MiB of scanning on huge images.
const CHECKPOINT_CHUNK_INTERVAL: usize = 64;

/// Consecutive Annex-B SPS anchors closer than this are one stream —
/// every anchor's carved extent already runs to the next container
/// signature, so mid-run anchors can never produce a distinct artifact.
/// Coalescing at scan time keeps `hits` (and every checkpoint line)
/// from flooding with redundant anchors inside contiguous stream data.
const ANNEXB_COALESCE_BYTES: u64 = 4 * 1024 * 1024;

/// Upper bound on the span a single RIFF header or MP4 box header may
/// claim for embedded-payload suppression — a corrupt/false header
/// cannot blind the fragment scan beyond this.
const MAX_RIFF_CLAIM_BYTES: u64 = 1024 * 1024 * 1024;

/// Top-level boxes the scan-time MP4 chain has seen (`ScanSuppress::
/// mp4_seen`): a second moov, a second ftyp, or an mdat after both moov
/// and mdat (without moof) starts another file.
const MP4_SEEN_FTYP: u8 = 1;
const MP4_SEEN_MOOV: u8 = 2;
const MP4_SEEN_MDAT: u8 = 4;
const MP4_SEEN_MOOF: u8 = 8;

/// Scan-time suppression state for fragment-prone signatures (Annex-B
/// anchors, JPEG SOIs). Carve-time suppression cannot run during the
/// scan itself: tens of GB of contiguous AVIs would emit an SPS anchor
/// per GOP — tens of thousands of hits — exhausting the candidate cap
/// mid-scan and bloating every checkpoint line. Two rules keep `hits`
/// honest without losing coverage:
///  - anchors inside a span a RIFF header already declared are that
///    container's payload, never independent files;
///  - Annex-B anchors closer than ANNEXB_COALESCE_BYTES are redundant
///    mid-stream re-sends of SPS/VPS.
#[derive(Default)]
struct ScanSuppress {
    /// Absolute offset through which RIFF-declared container payload runs.
    embedded_until: u64,
    /// Next absolute offset at which an Annex-B anchor may emit.
    annexb_next_emit: u64,
    /// JPEG hits emitted so far (their own budget, see
    /// `ScanRules::max_image_candidates`).
    image_hits: usize,
    /// A JPEG hit was dropped because the image budget was spent.
    image_limit_reached: bool,
    /// Every RIFF-declared span `[riff_offset, end)` inside which
    /// fragment-prone signatures were not emitted (E3), in offset order.
    spans: Vec<(u64, u64)>,
    /// End of the structure the latest frame/pack chain unit claimed
    /// (DHAV frame, PS pack or PES packet, TS packet run): fragment
    /// signatures below it are that stream's payload.
    chain_until: u64,
    /// Absolute offset where the MPEG-PS chain expects its next start
    /// code (0: no chain being followed).
    ps_expect: u64,
    /// Start-code positions below this were already judged by the PS
    /// state machine (the chunk overlap re-scans them).
    ps_seen_until: u64,
    /// Offset of the latest chain hit: a chain running `segment_bytes`
    /// past it gets another hit so long recordings are carved in
    /// consecutive --max-bytes pieces.
    segment_start: u64,
    /// Absolute offset where the MP4 top-level box chain expects its next
    /// box header (0: none), the positions already judged, and the
    /// MP4_SEEN_* flags of the boxes seen in the chain so far.
    mp4_expect: u64,
    mp4_seen_until: u64,
    mp4_seen: u8,
}

/// Scan-time limits derived from the options.
pub(super) struct ScanRules {
    /// Length after which a frame/pack chain is split into another
    /// candidate (= `max_bytes`, so each piece is carved whole).
    segment_bytes: u64,
    /// Video hits at which the scan stops.
    max_candidates: usize,
    /// JPEG hits after which further JPEG signatures are dropped (the
    /// scan goes on for videos).
    max_image_candidates: usize,
    /// Chunks between checkpoint lines.
    checkpoint_chunks: usize,
}

impl Default for ScanRules {
    fn default() -> Self {
        Self {
            segment_bytes: DEFAULT_MAX_BYTES,
            max_candidates: DEFAULT_MAX_CANDIDATES,
            max_image_candidates: DEFAULT_MAX_IMAGE_CANDIDATES,
            checkpoint_chunks: CHECKPOINT_CHUNK_INTERVAL,
        }
    }
}

impl ScanRules {
    fn from_options(options: &CarveOptions) -> Self {
        Self {
            segment_bytes: options.max_bytes,
            max_candidates: options.max_candidates,
            max_image_candidates: options.max_image_candidates,
            ..Self::default()
        }
    }
}

fn is_image_hit(hit: &CarveHit) -> bool {
    hit.signature == "jpeg"
}

/// Video hits in `hits` (everything but stills).
fn video_hit_count(hits: &[CarveHit]) -> usize {
    hits.iter().filter(|hit| !is_image_hit(hit)).count()
}

/// Keeps the first `cap` video hits (and every image hit before the
/// last of them): the scan stopped there.
fn truncate_video_hits(hits: &mut Vec<CarveHit>, cap: usize) {
    let mut seen = 0usize;
    hits.retain(|hit| {
        if is_image_hit(hit) {
            return true;
        }
        seen += 1;
        seen <= cap
    });
}

#[derive(Debug, Clone)]
pub struct CarveOptions {
    pub max_bytes: u64,
    /// Video candidates the scan collects before it stops.
    pub max_candidates: usize,
    /// JPEG stills the scan collects; never counted against
    /// `max_candidates`.
    pub max_image_candidates: usize,
    /// Bytes the run may write in total across every artifact.
    pub max_total_bytes: u64,
    /// Opt-in fragment reassembly pass. Off by default: joins are
    /// hypotheses, not evidence — enabling emits additional
    /// `reassembled-*` candidate artifacts alongside (never instead of)
    /// the original fragments.
    pub reassemble: bool,
    /// First byte offset the signature scan reads (default 0). Bounds the
    /// scan window — unlike `max_bytes`, which only caps each artifact's
    /// extent.
    pub scan_offset: Option<u64>,
    /// Maximum bytes the signature scan reads past `scan_offset`
    /// (default: to EOF). A bounded window is the honest way to probe a
    /// large image: the result records the window and `scan_complete`
    /// only claims completeness for the scanned range.
    pub scan_length: Option<u64>,
}

impl Default for CarveOptions {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_MAX_BYTES,
            max_candidates: DEFAULT_MAX_CANDIDATES,
            max_image_candidates: DEFAULT_MAX_IMAGE_CANDIDATES,
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
            reassemble: false,
            scan_offset: None,
            scan_length: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CarveHit {
    pub offset: u64,
    pub signature: String,
    pub extension: String,
    /// Offset of the RIFF AVI whose declared span contains this container
    /// signature (E3): still a candidate, but possibly that AVI's payload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nested_in: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CarvedArtifact {
    pub id: String,
    pub source_path: PathBuf,
    pub output_path: PathBuf,
    pub offset: u64,
    pub size_bytes: u64,
    pub signature: String,
    pub extension: String,
    pub sha256: String,
    pub validation_status: String,
    pub validation_note: String,
    pub duplicate_of: Option<String>,
    /// Carve run that produced the artifact (E4: `<unix>-<hex4>`, also the
    /// middle of its id). `None` for entries written before E4.
    #[serde(default)]
    pub run_id: Option<String>,
    /// When the artifact was written. `None` for entries written before
    /// E4, whose time is only known from the run's `db/carve_results.json`.
    #[serde(default)]
    pub carved_unix: Option<u64>,
}

impl CarvedArtifact {
    fn to_json(&self) -> String {
        // E4 fields go last and only when known, so pre-E4 replays keep
        // their exact line shape.
        let mut run_fields = String::new();
        if let Some(run_id) = &self.run_id {
            run_fields.push_str(&format!(",\"run_id\":\"{}\"", json_escape(run_id)));
        }
        if let Some(carved_unix) = self.carved_unix {
            run_fields.push_str(&format!(",\"carved_unix\":{carved_unix}"));
        }
        format!(
            "{{\"schema_version\":3,\"event\":\"carve-file\",\"id\":\"{}\",\"artifact_type\":\"carved-candidate\",\"validation_status\":\"{}\",\"validation_note\":\"{}\",\"duplicate_of\":{},\"source_path\":\"{}\",\"output_path\":\"{}\",\"offset\":{},\"size_bytes\":{},\"signature\":\"{}\",\"extension\":\"{}\",\"sha256\":\"{}\"{run_fields}}}",
            json_escape(&self.id),
            json_escape(&self.validation_status),
            json_escape(&self.validation_note),
            audit::optional_string(self.duplicate_of.as_deref()),
            json_escape(&self.source_path.to_string_lossy()),
            json_escape(&self.output_path.to_string_lossy()),
            self.offset,
            self.size_bytes,
            json_escape(&self.signature),
            json_escape(&self.extension),
            json_escape(&self.sha256)
        )
    }
}

#[derive(Debug, Clone)]
pub struct CarveResult {
    pub source_path: PathBuf,
    pub carved_unix: u64,
    pub source_size_bytes: u64,
    pub artifacts: Vec<CarvedArtifact>,
    /// Artifacts replayed from an interrupted run's checkpoint (their
    /// output files already exist) instead of being re-carved.
    pub resumed_artifacts: usize,
    /// Byte offset the signature scan resumed from (0 = full scan ran).
    pub resumed_scan_offset: u64,
    pub warnings: Vec<String>,
    /// The scan stopped at `max_candidates` video hits.
    pub candidate_limit_reached: bool,
    /// JPEG hits past `max_image_candidates` were dropped by the scan.
    pub image_limit_reached: bool,
    /// Carving stopped at `max_total_bytes`; `uncarved_candidates` were
    /// found but not written.
    pub total_bytes_limit_reached: bool,
    pub uncarved_candidates: usize,
    /// Bytes written by this run's artifacts (replayed ones included).
    pub carved_bytes: u64,
    /// The signature scan reached the end of its window (EOF, or the
    /// `--scan-length` bound) without stopping at the candidate cap.
    /// With a bounded window it says nothing about bytes outside it.
    pub scan_complete: bool,
    /// Absolute scan window actually covered, [start, end).
    pub scan_start_offset: u64,
    pub scan_end_offset: u64,
    pub options: CarveOptions,
    /// Run tag shared by every artifact id of this run (E4).
    pub run_id: String,
    /// RIFF-declared spans inside which fragment-prone signatures
    /// (Annex-B, JPEG, MPEG-PS/TS) were not emitted as candidates (E3).
    pub suppressed_spans: Vec<(u64, u64)>,
    /// Parts of `suppressed_spans` that no carved artifact covers: bytes
    /// that were neither carved nor offered as fragment candidates. Any
    /// entry forces `scan_complete = false`.
    pub unexamined_spans: Vec<(u64, u64)>,
}

fn spans_json(spans: &[(u64, u64)]) -> String {
    spans
        .iter()
        .map(|(start, end)| format!("[{start}, {end}]"))
        .collect::<Vec<_>>()
        .join(", ")
}

impl CarveResult {
    pub fn to_json(&self) -> String {
        let mut out = String::new();
        out.push_str("{\n");
        out.push_str("  \"schema_version\": 1,\n");
        out.push_str(&format!(
            "  \"source_path\": \"{}\",\n",
            json_escape(&self.source_path.to_string_lossy())
        ));
        out.push_str(&format!("  \"carved_unix\": {},\n", self.carved_unix));
        out.push_str(&format!(
            "  \"source_size_bytes\": {},\n",
            self.source_size_bytes
        ));
        out.push_str(&format!(
            "  \"artifact_count\": {},\n",
            self.artifacts.len()
        ));
        out.push_str(&format!(
            "  \"resumed_artifacts\": {},\n",
            self.resumed_artifacts
        ));
        out.push_str(&format!(
            "  \"candidate_limit_reached\": {},\n  \"scan_complete\": {},\n",
            self.candidate_limit_reached, self.scan_complete
        ));
        out.push_str(&format!(
            "  \"image_limit_reached\": {},\n  \"total_bytes_limit_reached\": {},\n  \"uncarved_candidates\": {},\n  \"carved_bytes\": {},\n",
            self.image_limit_reached,
            self.total_bytes_limit_reached,
            self.uncarved_candidates,
            self.carved_bytes
        ));
        out.push_str(&format!(
            "  \"scan_start_offset\": {},\n  \"scan_end_offset\": {},\n",
            self.scan_start_offset, self.scan_end_offset
        ));
        out.push_str(&format!(
            "  \"run_id\": \"{}\",\n  \"suppressed_spans\": [{}],\n  \"unexamined_spans\": [{}],\n",
            json_escape(&self.run_id),
            spans_json(&self.suppressed_spans),
            spans_json(&self.unexamined_spans)
        ));
        out.push_str("  \"options\": {\n");
        out.push_str(&format!("    \"max_bytes\": {},\n", self.options.max_bytes));
        out.push_str(&format!(
            "    \"max_candidates\": {},\n",
            self.options.max_candidates
        ));
        out.push_str(&format!(
            "    \"max_image_candidates\": {},\n    \"max_total_bytes\": {},\n",
            self.options.max_image_candidates, self.options.max_total_bytes
        ));
        out.push_str(&format!(
            "    \"reassemble\": {},\n",
            self.options.reassemble
        ));
        out.push_str(&format!(
            "    \"scan_offset\": {},\n    \"scan_length\": {}\n",
            self.options
                .scan_offset
                .map(|value| value.to_string())
                .unwrap_or_else(|| "null".to_string()),
            self.options
                .scan_length
                .map(|value| value.to_string())
                .unwrap_or_else(|| "null".to_string())
        ));
        out.push_str("  },\n");
        out.push_str("  \"warnings\": [\n");
        for (index, warning) in self.warnings.iter().enumerate() {
            out.push_str(&format!("    \"{}\"", json_escape(warning)));
            if index + 1 != self.warnings.len() {
                out.push(',');
            }
            out.push('\n');
        }
        out.push_str("  ],\n");
        out.push_str("  \"artifacts\": [\n");
        for (index, artifact) in self.artifacts.iter().enumerate() {
            out.push_str("    ");
            out.push_str(&artifact.to_json());
            if index + 1 != self.artifacts.len() {
                out.push(',');
            }
            out.push('\n');
        }
        out.push_str("  ]\n");
        out.push_str("}\n");
        out
    }
}

pub fn carve_file(
    case_dir: &Path,
    source_path: &Path,
    options: &CarveOptions,
    resume: ResumeMode,
    progress: Option<&CarveProgress<'_>>,
) -> Result<CarveResult, String> {
    let source_path = source_path
        .canonicalize()
        .map_err(|err| format!("failed to canonicalize carve source: {err}"))?;
    if !source_path.is_file() {
        return Err(format!(
            "carve source is not a file: {}",
            source_path.display()
        ));
    }
    // A relative case dir logs invocation-cwd-relative output_paths that
    // no later consumer can resolve — anchor it before anything is
    // derived from it (same treatment source_path already gets).
    std::fs::create_dir_all(case_dir).map_err(|err| format!("failed to create case dir: {err}"))?;
    let case_dir = &crate::util::canonicalize_display(case_dir)
        .map_err(|err| format!("failed to canonicalize case dir: {err}"))?;
    if options.max_bytes < MIN_CARVE_BYTES {
        return Err(format!("--max-bytes must be at least {MIN_CARVE_BYTES}"));
    }
    if options.max_candidates == 0 {
        return Err("--max-candidates must be greater than 0".to_string());
    }
    if options.max_total_bytes < options.max_bytes {
        return Err(format!(
            "--max-total-bytes ({}) must be at least --max-bytes ({})",
            options.max_total_bytes, options.max_bytes
        ));
    }

    let metadata = std::fs::metadata(&source_path)
        .map_err(|err| format!("failed to read source metadata: {err}"))?;
    let source_size = metadata.len();
    // Scan window: --scan-offset/--scan-length bound which bytes the
    // signature walk reads; anything outside was never inspected and the
    // result must not imply it was.
    let scan_start = options.scan_offset.unwrap_or(0).min(source_size);
    let scan_end = options
        .scan_length
        .map(|length| scan_start.saturating_add(length))
        .unwrap_or(u64::MAX)
        .min(source_size);
    if scan_end <= scan_start && source_size > 0 {
        return Err(format!(
            "scan window is empty: --scan-offset {} with --scan-length {:?} covers no bytes of a {}-byte source",
            scan_start, options.scan_length, source_size
        ));
    }
    // The fingerprint covers source identity AND the option set, so a
    // checkpoint from a different image or different --max-*/window
    // values never silently skips work.
    let fingerprint = carve_fingerprint(&source_path, &metadata, options);
    let legacy = resume::fingerprint_for_time(&source_path, &metadata, options, true);
    let mut checkpoint = RunCheckpoint::begin_compatible(
        &case_dir.join("db/carve-progress.jsonl"),
        "carve-file",
        &fingerprint,
        Some(&legacy),
        resume,
    )?;
    let mut prior = load_carve_checkpoint(&checkpoint)?;
    if !replay_matches(&source_path, &prior)? {
        if matches!(resume, ResumeMode::Force) {
            return Err("carve checkpoint source bytes changed; rerun without --resume".into());
        }
        eprintln!("warning: source bytes changed, restarting signature scan");
        drop(checkpoint);
        checkpoint = RunCheckpoint::begin(
            &case_dir.join("db/carve-progress.jsonl"),
            "carve-file",
            &fingerprint,
            ResumeMode::Disabled,
        )?;
        prior = CarveCheckpointState::default();
    }
    // A checkpointed offset inside the window resumes there; anything at
    // or before the window start begins at the window start.
    let resume_offset = prior.scan_offset.max(scan_start);
    let carved_map = prior.carved;

    // Early preflight: if the volume cannot hold even one --max-bytes
    // artifact, fail in seconds rather than after the signature scan.
    // Exact per-artifact sizes are checked again before each write below,
    // since the scan discovers hits incrementally.
    let carve_dir = case_dir.join("artifacts/carved");
    crate::diskspace::ensure_available(
        &carve_dir,
        options
            .max_bytes
            .min(scan_end.saturating_sub(resume_offset)),
        "carve-file",
    )?;

    // E4: one tag per run, derived from the checkpoint's run id so an
    // interrupted run resumes under the same tag (replayed and fresh
    // artifacts share it) while every new run gets a fresh one.
    let run_tag = carve_run_tag(checkpoint.run_id());
    let (hits, scanned_to, suppress) = scan_signatures(
        &source_path,
        ScanWindow {
            start: scan_start,
            resume: resume_offset,
            end: scan_end,
        },
        prior.hits,
        ScanSuppress {
            embedded_until: prior.embedded_until,
            annexb_next_emit: prior.annexb_next_emit,
            image_hits: prior.image_hits,
            image_limit_reached: prior.image_limit_reached,
            spans: prior.suppressed_spans,
            chain_until: prior.chain_until,
            ps_expect: prior.ps_expect,
            ps_seen_until: prior.ps_seen_until,
            segment_start: prior.segment_start,
            mp4_expect: prior.mp4_expect,
            mp4_seen_until: prior.mp4_seen_until,
            mp4_seen: prior.mp4_seen,
        },
        &ScanRules::from_options(options),
        &mut checkpoint,
        progress,
    )?;
    let mut warnings = Vec::new();
    if checkpoint.reset_stale() {
        warnings.push(
            "previous carve checkpoint was recorded for different inputs; started fresh"
                .to_string(),
        );
    }
    if scan_start > 0 || scan_end < source_size {
        warnings.push(format!(
            "scan window limited to [{scan_start}, {scan_end}) of {source_size} bytes by --scan-offset/--scan-length; bytes outside the window were not scanned"
        ));
    }
    if is_ewf_container(&source_path) {
        warnings.push(
            "source is an EWF (E01) container: hit offsets are container offsets, not disk offsets, and chunks that span EWF segment boundaries produce damaged candidates; for evidentiary carving run import-e01 first and carve the exported raw image"
                .to_string(),
        );
    }
    let candidate_limit_reached = video_hit_count(&hits) >= options.max_candidates;
    let image_limit_reached = suppress.image_limit_reached;
    // Complete only if the walk covered the whole source: no candidate cap,
    // no narrowed window, and every requested byte was actually read (a short
    // read — file shrank, I/O ended early — leaves `scanned_to < scan_end`).
    let short_read = scanned_to < scan_end && !candidate_limit_reached;
    let whole_source = scan_start == 0 && scan_end >= source_size;
    let scan_complete = !candidate_limit_reached && !short_read && whole_source;
    if short_read {
        warnings.push(format!(
            "short read: signature scan reached offset {scanned_to} but the requested window ended at {scan_end}; bytes beyond were not scanned"
        ));
    }
    if candidate_limit_reached {
        warnings.push(format!(
            "candidate limit reached at {}; scan completeness is not established (conservative even at EOF); additional candidates may exist; rerun with a higher --max-candidates",
            options.max_candidates
        ));
    }
    if image_limit_reached {
        warnings.push(format!(
            "image candidate limit reached at {}: further JPEG signatures were not recorded as candidates (video candidates were unaffected); rerun with a higher --max-image-candidates to collect them",
            options.max_image_candidates
        ));
    }

    let mut artifacts = Vec::new();
    let mut resumed_artifacts = 0usize;
    // Output paths of artifacts replayed from the checkpoint; a prior run
    // may already have logged them (see `write_carve_outputs`).
    let mut replayed_outputs: Vec<PathBuf> = Vec::new();
    let mut first_by_hash = frames::indexed_hashes(case_dir, &mut warnings);
    // Fragment-prone signatures (elementary streams, embeddable JPEGs)
    // inside a span already claimed by an earlier candidate are the same
    // file's payload — suppress them instead of shredding one file into
    // fragments. Container signatures are never suppressed.
    let mut covered_until = 0u64;
    // An mdat anchor is a container only when a moov follows it (within
    // the room to the next container hit, not capped by max_bytes: the
    // probe only reads box headers). Others are dropped here, before
    // they could bound a neighbour's extent.
    let bounds = next_bounds(&hits, source_size);
    let mut dropped_mdat: Vec<u64> = Vec::new();
    let hits: Vec<CarveHit> = hits
        .into_iter()
        .zip(bounds)
        .filter(|(hit, bound)| {
            if hit.signature != "mp4-mdat" {
                return true;
            }
            let keep = mdat_anchor_has_moov(&source_path, hit.offset, bound - hit.offset);
            if !keep {
                dropped_mdat.push(hit.offset);
            }
            keep
        })
        .map(|(hit, _)| hit)
        .collect();
    if !dropped_mdat.is_empty() {
        warnings.push(format!(
            "{} mdat anchor(s) without a following moov were not carved as MP4 containers (offset(s) {}); their frames, if any, are only recoverable headerless",
            dropped_mdat.len(),
            offset_list(&dropped_mdat)
        ));
    }
    let next_bound = next_bounds(&hits, source_size);
    let replayed_ids: std::collections::HashSet<String> = carved_map
        .values()
        .map(|artifact| artifact.id.clone())
        .collect();
    let mut next_number = 0usize;
    let mut carved_bytes = 0u64;
    let mut total_bytes_limit_reached = false;
    let mut uncarved_candidates = 0usize;
    // One warning for every tiny candidate skipped, not one per hit: a
    // large image has thousands of signatures without a parseable unit.
    let mut tiny_skipped: Vec<u64> = Vec::new();
    // Files with a signature first; then, in the bytes none of them claims,
    // footage that lost its header.
    let mut work: Vec<(CarveHit, u64, Option<String>)> = hits
        .into_iter()
        .zip(next_bound)
        .map(|(hit, bound)| {
            let available = bound.saturating_sub(hit.offset);
            (hit, available, None)
        })
        .collect();
    for headerless in [false, true] {
        if headerless {
            if total_bytes_limit_reached {
                break;
            }
            let unclaimed = uncovered_parts(&[(scan_start, scanned_to.min(scan_end))], &artifacts);
            work = frames::headerless_runs(&source_path, case_dir, &unclaimed, progress)?
                .into_iter()
                .map(|run| {
                    let hit = CarveHit {
                        offset: run.start,
                        signature: run.signature().to_string(),
                        extension: run.extension().to_string(),
                        nested_in: None,
                    };
                    let note = format!(
                        "{} video frames followed in {} units.",
                        run.video_frames, run.units
                    );
                    (hit, run.end - run.start, Some(note))
                })
                .collect();
        }
        for (index, (hit, available, run_note)) in work.iter().enumerate() {
            let available = *available;
            if skipped_when_covered(&hit.signature) && hit.offset < covered_until {
                continue;
            }
            let (size_bytes, boundary_note) = match run_note {
                Some(note) => (available.min(options.max_bytes), note.clone()),
                None => refine_extent(&source_path, hit, available, options.max_bytes),
            };
            // Single-run TS noise floor: a real fragment needs more than the
            // 4 detection packets; anything smaller is almost always garbage.
            let min_bytes = match hit.signature.as_str() {
                "mpegts-sync" => 188 * 8,
                "m2ts-sync" => 192 * 8,
                _ => MIN_CARVE_BYTES,
            };
            if size_bytes < min_bytes {
                tiny_skipped.push(hit.offset);
                continue;
            }
            // The total-output limit is checked before the copy so the run
            // never writes past it; what was left is counted and reported.
            if carved_bytes.saturating_add(size_bytes) > options.max_total_bytes
                && !carved_map.contains_key(&hit.offset)
            {
                total_bytes_limit_reached = true;
                uncarved_candidates = work.len() - index;
                break;
            }

            let mut validation_note = format!(
                "{} {}",
                validation_note_for_signature(&hit.signature),
                boundary_note
            );
            if let Some(owner) = hit.nested_in {
                validation_note.push_str(&format!(
                " Signature lies inside the RIFF AVI span declared at offset {owner}; it may be that container's own payload rather than an independent file."
            ));
            }
            if available > options.max_bytes && size_bytes == options.max_bytes {
                let note = format!(
                    "truncated by max_bytes={} from a heuristic span of {} bytes at offset {}",
                    options.max_bytes, available, hit.offset
                );
                warnings.push(note.clone());
                validation_note.push_str(&format!(" {note}."));
            }
            if let Some(artifact) = carved_map.get(&hit.offset)
                && artifact.output_path.is_file()
            {
                let current_hash = audit::digest_file(&artifact.output_path)?;
                if !current_hash.eq_ignore_ascii_case(&artifact.sha256) {
                    return Err(format!(
                        "stale completed carve artifact {}: current hash differs from recorded hash; output preserved; rerun with --no-resume to create fresh artifacts",
                        artifact.output_path.display()
                    ));
                }
                first_by_hash
                    .entry(artifact.sha256.clone())
                    .or_insert_with(|| artifact.id.clone());
                resumed_artifacts += 1;
                replayed_outputs.push(artifact.output_path.clone());
                let mut replayed = artifact.clone();
                replayed.validation_note = validation_note;
                covered_until = covered_until.max(hit.offset + size_bytes);
                carved_bytes = carved_bytes.saturating_add(artifact.size_bytes);
                artifacts.push(replayed);
                continue;
            }

            // E4: `carve_<run>_<n>` — unique across runs, so a validation,
            // deepfake screening or timeline entry can never be attributed to
            // a different run's artifact that reused the same number.
            // Numbered by position (as before), skipping any replayed id.
            next_number = next_number.max(artifacts.len());
            let id = loop {
                next_number += 1;
                let candidate = format!("carve_{run_tag}_{next_number:06}");
                if !replayed_ids.contains(&candidate) {
                    break candidate;
                }
            };
            let output_path = unique_path(
                &case_dir
                    .join("artifacts/carved")
                    .join(format!("{}_{:012x}.{}", id, hit.offset, hit.extension)),
            );
            // Per-artifact check: the exact size is only known once the scan
            // finishes, so verify before each copy_range.
            crate::diskspace::ensure_available(&output_path, size_bytes, "carve-file")?;
            copy_range(&source_path, hit.offset, size_bytes, &output_path)
                .map_err(|err| format!("failed to carve {}: {err}", output_path.display()))?;
            let sha256 = audit::digest_file(&output_path)?;
            let duplicate_of = first_by_hash.get(&sha256).cloned();
            if duplicate_of.is_none() {
                first_by_hash.insert(sha256.clone(), id.clone());
            }
            let validation_status = if duplicate_of.is_some() {
                "duplicate-candidate"
            } else {
                "candidate-unvalidated"
            }
            .to_string();
            let artifact = CarvedArtifact {
                id,
                source_path: source_path.clone(),
                output_path,
                offset: hit.offset,
                size_bytes,
                signature: hit.signature.clone(),
                extension: hit.extension.clone(),
                sha256,
                validation_status,
                validation_note,
                duplicate_of,
                run_id: Some(run_tag.clone()),
                carved_unix: Some(now_unix()?),
            };
            // Checkpoint the artifact right after it lands on disk: a crash
            // before this line re-carves the range, a crash after it replays.
            checkpoint.append_line(&format!("{{\"carved\":{}}}", artifact.to_json()))?;
            covered_until = covered_until.max(hit.offset + size_bytes);
            carved_bytes = carved_bytes.saturating_add(size_bytes);
            artifacts.push(artifact);
        }
    }
    if !tiny_skipped.is_empty() {
        warnings.push(format!(
            "skipped {} tiny candidate(s) without a complete unit at offset(s) {}",
            tiny_skipped.len(),
            offset_list(&tiny_skipped)
        ));
    }
    if total_bytes_limit_reached {
        warnings.push(format!(
            "total output limit of {} bytes reached after {} artifact(s) ({} bytes): {} candidate(s) were found but not carved; footage without a header was not looked for; rerun with a higher --max-total-bytes (or a narrower --scan-length window) to carve them",
            options.max_total_bytes,
            artifacts.len(),
            carved_bytes,
            uncarved_candidates
        ));
    }

    if options.reassemble {
        let (joined_bytes, skipped) = reassemble_fragments_tagged(
            &source_path,
            case_dir,
            source_size,
            &mut artifacts,
            &mut warnings,
            &run_tag,
            options.max_total_bytes.saturating_sub(carved_bytes),
        )?;
        carved_bytes += joined_bytes;
        if skipped > 0 {
            total_bytes_limit_reached = true;
            uncarved_candidates += skipped;
            warnings.push(format!(
                "total output limit of {} bytes reached during reassembly ({} bytes written): {} reassembly candidate(s) not written; rerun with a higher --max-total-bytes",
                options.max_total_bytes, carved_bytes, skipped
            ));
        }
    }

    // E3: suppressed spans are reported, and any part of one that no
    // artifact covers (the AVI was truncated by --max-bytes, skipped, or
    // its structural extent ended early) was never examined for fragment
    // candidates — the scan cannot claim completeness over it.
    let suppressed_spans: Vec<(u64, u64)> = suppress
        .spans
        .iter()
        .map(|(start, end)| ((*start).max(scan_start), (*end).min(scan_end)))
        .filter(|(start, end)| end > start)
        .collect();
    let unexamined_spans = uncovered_parts(&suppressed_spans, &artifacts);
    if !suppressed_spans.is_empty() {
        warnings.push(format!(
            "fragment-signature suppression: Annex-B/JPEG/MPEG-PS/TS signatures inside {} RIFF-declared span(s) were not emitted as candidates (treated as that AVI's payload): {}",
            suppressed_spans.len(),
            span_list(&suppressed_spans)
        ));
    }
    if !unexamined_spans.is_empty() {
        warnings.push(format!(
            "unexamined bytes: {} suppressed span part(s) are not covered by any carved artifact and were never offered as fragment candidates: {}; scan completeness is not established",
            unexamined_spans.len(),
            span_list(&unexamined_spans)
        ));
    }
    let scan_complete = scan_complete && unexamined_spans.is_empty();

    let result = CarveResult {
        source_path,
        carved_unix: now_unix()?,
        source_size_bytes: source_size,
        artifacts,
        resumed_artifacts,
        resumed_scan_offset: resume_offset,
        warnings,
        candidate_limit_reached,
        image_limit_reached,
        total_bytes_limit_reached,
        uncarved_candidates,
        carved_bytes,
        scan_complete,
        scan_start_offset: scan_start,
        scan_end_offset: scan_end,
        options: options.clone(),
        run_id: run_tag,
        suppressed_spans,
        unexamined_spans,
    };
    write_carve_outputs(case_dir, &result, &replayed_outputs)?;
    if resumed_artifacts > 0 || resume_offset > 0 {
        let line = format!(
            "{{\"schema_version\":1,\"event\":\"carve-resume\",\"run_id\":\"{}\",\"resumed_artifacts\":{},\"resumed_scan_offset\":{}}}",
            json_escape(checkpoint.run_id()),
            resumed_artifacts,
            resume_offset
        );
        audit::append_chained_jsonl(&case_dir.join("artifacts/carved/carve-log.jsonl"), &line)?;
    }
    checkpoint.finish()?;
    Ok(result)
}

/// `<unix>-<hex4>` run tag from a checkpoint run id
/// (`carve-file-<unix>-<nanos>`): the run's start second plus four hex
/// digits of the id's SHA-256, so two runs started in the same second
/// still differ. Deterministic for a given run id (a resume keeps it).
pub(super) fn carve_run_tag(run_id: &str) -> String {
    let unix = run_id
        .split('-')
        .find(|part| part.len() >= 9 && part.bytes().all(|b| b.is_ascii_digit()))
        .unwrap_or("0");
    let digest = crate::sha256::digest_bytes(run_id.as_bytes());
    format!("{unix}-{}", &digest[..4])
}

/// Fragment-prone signatures: elementary-stream anchors and stills,
/// which never bound another candidate's extent and are skipped inside
/// a span an earlier candidate already covers.
fn is_fragment_sig(signature: &str) -> bool {
    signature.ends_with("-annexb") || signature == "jpeg"
}

/// MP4 boxes anchored without an ftyp: an MP4's own moov and mdat are
/// hits too, so they never bound another MP4 hit (the box walk finds the
/// file's end) and are skipped when the MP4 before them covers them.
fn is_mp4_anchor(signature: &str) -> bool {
    signature == "mp4-moov" || signature == "mp4-mdat"
}

fn is_mp4_sig(signature: &str) -> bool {
    signature == "mp4-ftyp" || is_mp4_anchor(signature)
}

/// Hits that are the payload of an earlier candidate whose extent
/// reaches past them.
fn skipped_when_covered(signature: &str) -> bool {
    is_fragment_sig(signature) || is_mp4_anchor(signature)
}

/// For every hit, the offset its extent may run to: the next container
/// signature (fragment anchors never truncate a span; moov/mdat anchors
/// never truncate an MP4), skipping container signatures nested inside
/// THIS hit's RIFF span (E3) — those are candidates of their own, not
/// the AVI's end — or `source_size`. Two backward passes plus one hop
/// per nested hit: linear in the hits.
fn next_bounds(hits: &[CarveHit], source_size: u64) -> Vec<u64> {
    // next_container[i] = first container hit after i;
    // next_hard[i] = the same without moov/mdat anchors (for MP4 hits).
    let mut next_container = vec![None::<usize>; hits.len()];
    let mut next_hard = vec![None::<usize>; hits.len()];
    let (mut following, mut following_hard) = (None, None);
    for index in (0..hits.len()).rev() {
        next_container[index] = following;
        next_hard[index] = following_hard;
        let signature = hits[index].signature.as_str();
        if !is_fragment_sig(signature) {
            following = Some(index);
            if !is_mp4_anchor(signature) {
                following_hard = Some(index);
            }
        }
    }
    hits.iter()
        .enumerate()
        .map(|(index, hit)| {
            let chain = if is_mp4_sig(&hit.signature) {
                &next_hard
            } else {
                &next_container
            };
            let mut candidate = chain[index];
            while let Some(at) = candidate
                && hits[at].nested_in == Some(hit.offset)
            {
                candidate = chain[at];
            }
            candidate.map_or(source_size, |at| hits[at].offset)
        })
        .collect()
}

/// Parts of `spans` not covered by any artifact's carved extent.
pub(super) fn uncovered_parts(
    spans: &[(u64, u64)],
    artifacts: &[CarvedArtifact],
) -> Vec<(u64, u64)> {
    // Reassembly hypotheses concatenate non-contiguous ranges, so their
    // (offset, size) is not a contiguous extent — only direct carves count.
    let mut covered: Vec<(u64, u64)> = artifacts
        .iter()
        .filter(|artifact| !artifact.signature.starts_with("reassembled-"))
        .map(|artifact| {
            (
                artifact.offset,
                artifact.offset.saturating_add(artifact.size_bytes),
            )
        })
        .collect();
    covered.sort_unstable();
    let mut sorted_spans = spans.to_vec();
    sorted_spans.sort_unstable();
    // Both lists ascend, so one cursor over `covered` serves every span:
    // an extent that ended before this span cannot touch a later one.
    let mut out = Vec::new();
    let mut first = 0usize;
    for (start, end) in sorted_spans {
        while first < covered.len() && covered[first].1 <= start {
            first += 1;
        }
        let mut cursor = start;
        for &(cov_start, cov_end) in &covered[first..] {
            if cov_start >= end {
                break;
            }
            if cov_end <= cursor {
                continue;
            }
            if cov_start > cursor {
                out.push((cursor, cov_start.min(end)));
            }
            cursor = cursor.max(cov_end);
            if cursor >= end {
                break;
            }
        }
        if cursor < end {
            out.push((cursor, end));
        }
    }
    out
}

/// At most 16 offsets spelled out, then a count.
fn offset_list(offsets: &[u64]) -> String {
    let mut parts: Vec<String> = offsets.iter().take(16).map(u64::to_string).collect();
    if offsets.len() > 16 {
        parts.push(format!("and {} more", offsets.len() - 16));
    }
    parts.join(", ")
}

/// At most 16 spans spelled out, then a count — warnings stay readable.
fn span_list(spans: &[(u64, u64)]) -> String {
    let mut parts: Vec<String> = spans
        .iter()
        .take(16)
        .map(|(start, end)| format!("[{start}, {end})"))
        .collect();
    if spans.len() > 16 {
        parts.push(format!("and {} more", spans.len() - 16));
    }
    parts.join(", ")
}
