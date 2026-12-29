use crate::audit;
use crate::tool_policy::{command_version, require_case_output_path, resolve_tool_binary};
use crate::util::{
    canonicalize_display, json_escape, now_unix, sanitize_filename, unique_path, write_text,
};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use wait_timeout::ChildExt;

/// Listing cap (entries kept from one fls walk). It must never bite on a
/// real card: a dashcam SD card holds thousands of 1-minute clips per
/// channel plus deleted directory entries, and the cut drops whole folders
/// (fls walks depth-first), so live videos vanish from the review. The
/// cap only bounds the entries file — fls output is parsed in full anyway.
pub const DEFAULT_MAX_ENTRIES: usize = 5_000_000;
const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "mov", "m4v", "avi", "mkv", "wmv", "asf", "mpg", "mpeg", "mts", "m2ts", "ts", "3gp",
    "webm", "flv", "dav", "dav_", "nov", "ave", "g64", "g64x", "glv", "blk", "264", "265", "h264",
    "h265", "hevc",
];

#[derive(Debug, Clone)]
pub struct TskInspectOptions {
    pub partition_offset: Option<u64>,
    pub max_entries: usize,
    pub mmls_bin: String,
    pub fls_bin: String,
    /// Bound for mmls/fls runs in seconds; `None` runs unbounded
    /// (`--timeout 0`). The default applies TSK_PROBE_TIMEOUT_SECS — fls
    /// walking a ~230GiB NTFS image through libewf decompression takes
    /// ~25 minutes on real hardware, so the default must not assume
    /// folder-scale images.
    pub timeout_secs: Option<u64>,
}

/// Probe-class default for listing tools (seconds), shared with the e01 lane.
/// mmls finishes in seconds; the bound exists for fls's full-filesystem
/// walk — a real 232GiB seized-disk E01 measured ~25 min, so the default
/// covers images an order of magnitude larger.
pub const TSK_PROBE_TIMEOUT_SECS: u64 = 3600;

impl Default for TskInspectOptions {
    fn default() -> Self {
        Self {
            partition_offset: None,
            max_entries: DEFAULT_MAX_ENTRIES,
            mmls_bin: "mmls".to_string(),
            fls_bin: "fls".to_string(),
            timeout_secs: Some(TSK_PROBE_TIMEOUT_SECS),
        }
    }
}

#[derive(Debug, Clone)]
pub struct TskRecoverOptions {
    pub partition_offset: u64,
    pub inode: String,
    pub output_path: Option<PathBuf>,
    pub recover_deleted: bool,
    pub include_slack: bool,
    pub skip_sparse_holes: bool,
    pub icat_bin: String,
    pub timeout_secs: Option<u64>,
    /// Merge review M2: a copy of an allocated (live) file
    /// (`recover-batch --allocated-videos`) — logged as `extract-inode`, not
    /// `recover-inode`, so a live file is never listed or counted as a
    /// recovery (viewer Recovery tree, metrics, report techniques).
    pub extract: bool,
}

/// The tsk-audit event a recovery / extraction writes.
pub const RECOVER_EVENT: &str = "recover-inode";
/// See [`TskRecoverOptions::extract`].
pub const EXTRACT_EVENT: &str = "extract-inode";

impl TskRecoverOptions {
    /// [`EXTRACT_EVENT`] for an extraction, else [`RECOVER_EVENT`].
    pub fn audit_event(&self) -> &'static str {
        if self.extract {
            EXTRACT_EVENT
        } else {
            RECOVER_EVENT
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MmlsPartition {
    pub slot: String,
    pub start: u64,
    pub end: u64,
    pub length: u64,
    pub description: String,
    pub allocated: bool,
}

impl MmlsPartition {
    fn to_json(&self) -> String {
        format!(
            "{{\"slot\":\"{}\",\"start\":{},\"end\":{},\"length\":{},\"description\":\"{}\",\"allocated\":{}}}",
            json_escape(&self.slot),
            self.start,
            self.end,
            self.length,
            json_escape(&self.description),
            self.allocated
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlsEntry {
    pub raw_line: String,
    pub file_type: Option<String>,
    pub inode: Option<String>,
    pub path: Option<String>,
    pub deleted: bool,
    pub video_candidate: bool,
    /// Size from the `fls -l` columns (`None` for a plain listing line).
    pub size_bytes: Option<u64>,
}

impl FlsEntry {
    pub(crate) fn to_json(&self) -> String {
        format!(
            "{{\"raw_line\":\"{}\",\"file_type\":{},\"inode\":{},\"path\":{},\"deleted\":{},\"video_candidate\":{},\"size_bytes\":{}}}",
            json_escape(&self.raw_line),
            audit::optional_string(self.file_type.as_deref()),
            audit::optional_string(self.inode.as_deref()),
            audit::optional_string(self.path.as_deref()),
            self.deleted,
            self.video_candidate,
            self.size_bytes
                .map_or_else(|| "null".to_string(), |size| size.to_string())
        )
    }
}

#[derive(Debug, Clone)]
pub struct TskInspectResult {
    pub image_path: PathBuf,
    pub inspected_unix: u64,
    pub partition_offset: u64,
    pub partitions: Vec<MmlsPartition>,
    pub entries: Vec<FlsEntry>,
    /// False when fls was killed by the timeout mid-walk — `entries`
    /// then holds a *partial* listing (clearly flagged in warnings,
    /// the summary, and the audit event), not a complete one.
    pub fls_completed: bool,
    /// Deleted entries the reader saw but leaves to `scan-deleted`
    /// (`entries` then holds live files only).
    pub deleted_unlisted: usize,
    /// The listing was cut to `--max-entries` (also partial).
    pub entries_truncated: bool,
    pub warnings: Vec<String>,
    pub mmls_log_path: PathBuf,
    pub fls_log_path: PathBuf,
    pub entries_jsonl_path: PathBuf,
    pub summary_path: PathBuf,
}

/// C7 / B16 contract: process exit code of a step that completed and
/// recorded everything but whose result is PARTIAL (inspect-image, or
/// inspect-e01 --filesystem direct triage, with a timed-out or truncated
/// fls listing). The server reports it as a warning / `partial` step,
/// never as a clean pass.
pub const EXIT_PARTIAL: i32 = 5;
/// Prefix of the last stderr line of an [`EXIT_PARTIAL`] exit.
pub const PARTIAL_LINE_PREFIX: &str = "PARTIAL: ";

/// Why an inspection result is partial (`None` = complete).
pub fn partial_reason(result: &TskInspectResult) -> Option<String> {
    let mut reasons = Vec::new();
    if !result.fls_completed {
        reasons.push(
            "fls 시간 초과로 파일 목록이 일부만 수집되었습니다 (fls timed out; listing is partial)",
        );
    }
    if result.entries_truncated {
        reasons
            .push("파일 목록이 --max-entries에서 잘렸습니다 (listing truncated to --max-entries)");
    }
    (!reasons.is_empty()).then(|| reasons.join("; "))
}

/// C7: default bound for an inspect-image run — one hour per started
/// terabyte of image, at least one hour (`--timeout 0` = unlimited).
/// For an EWF set the sizes of all its segment files count.
pub fn scaled_inspect_timeout_secs(image: &Path) -> u64 {
    scaled_timeout_for_bytes(image_size_for_timeout(image))
}

/// Pure part of [`scaled_inspect_timeout_secs`].
pub fn scaled_timeout_for_bytes(bytes: u64) -> u64 {
    const TB: u64 = 1_000_000_000_000;
    let terabytes = bytes.div_ceil(TB).max(1);
    terabytes.saturating_mul(TSK_PROBE_TIMEOUT_SECS)
}

fn image_size_for_timeout(image: &Path) -> u64 {
    image_segments(image)
        .iter()
        .map(|path| fs::metadata(path).map(|m| m.len()).unwrap_or(0))
        .sum::<u64>()
        .max(fs::metadata(image).map(|m| m.len()).unwrap_or(0))
}

/// The files of an E01 set by name, in order; another image is itself.
pub(crate) fn image_segments(image: &Path) -> Vec<PathBuf> {
    let alone = || vec![image.to_owned()];
    let (Some(stem), Some(ext)) = (
        image.file_stem().and_then(|s| s.to_str()),
        image.extension().and_then(|e| e.to_str()),
    ) else {
        return alone();
    };
    let lower = ext.to_ascii_lowercase();
    if !matches!(lower.as_str(), "e01" | "ex01" | "s01" | "l01") {
        return alone();
    }
    let letter = lower.chars().next().unwrap_or('e');
    let Some(entries) = image.parent().and_then(|dir| fs::read_dir(dir).ok()) else {
        return alone();
    };
    let mut segments: Vec<_> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_stem().and_then(|s| s.to_str()) == Some(stem)
                && path
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(str::to_ascii_lowercase)
                    .is_some_and(|e| {
                        (3..=4).contains(&e.len())
                            && e.starts_with(letter)
                            && e.chars().all(|c| c.is_ascii_alphanumeric())
                    })
        })
        .collect();
    segments.sort();
    if segments.is_empty() {
        alone()
    } else {
        segments
    }
}

#[derive(Debug, Clone)]
pub struct TskRecoverResult {
    pub image_path: PathBuf,
    pub output_path: PathBuf,
    pub recovered_unix: u64,
    pub partition_offset: u64,
    pub inode: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub validation_status: String,
    pub warnings: Vec<String>,
}

/// `fls_progress` receives the cumulative entry count as fls output is
/// streamed (about every 5000 lines plus once at the end), so a multi-
/// minute filesystem walk reports live progress instead of silence.
pub fn inspect_image(
    case_dir: &Path,
    image_path: &Path,
    options: &TskInspectOptions,
    fls_progress: Option<&(dyn Fn(u64) + Send + Sync)>,
) -> Result<TskInspectResult, String> {
    if options.max_entries == 0 {
        return Err("--max-entries must be greater than 0".to_string());
    }
    let image_path = canonical_image_path(image_path)?;
    let inspected_unix = now_unix()?;
    let stamp = crate::card_volume::image_stamp_now(&image_path);
    let mut warnings = Vec::new();

    let mmls_log_path = unique_path(
        &case_dir
            .join("evidence/logs")
            .join(format!("tsk-mmls-{inspected_unix}.txt")),
    );
    let mmls_args = vec![tsk_path_string(&image_path)];
    let mmls = run_capture(
        &options.mmls_bin,
        &["mmls"],
        &mmls_args,
        options.timeout_secs,
    );
    let partitions = match &mmls {
        Ok(output) if output.status_success => {
            write_text(&mmls_log_path, &output.combined_text())
                .map_err(|err| format!("failed to write mmls log: {err}"))?;
            parse_mmls_partitions(&output.stdout)
        }
        Ok(output) => {
            write_text(&mmls_log_path, &output.combined_text())
                .map_err(|err| format!("failed to write mmls log: {err}"))?;
            warnings.push(format!(
                "mmls did not complete successfully; using explicit/default offset: {}",
                output.stderr.trim()
            ));
            Vec::new()
        }
        Err(err) => {
            write_text(&mmls_log_path, &format!("mmls unavailable: {err}\n"))
                .map_err(|write_err| format!("failed to write mmls log: {write_err}"))?;
            warnings.push(format!(
                "mmls unavailable; using explicit/default offset: {err}"
            ));
            Vec::new()
        }
    };

    let partition_offset = choose_partition_offset(&partitions, options.partition_offset);
    // On a truncated GPT export TSK discards the partition table when the
    // first populated GPT entries start beyond the image bounds, leaving
    // only the protective-MBR (0xee) slot. Running fls against that slot
    // always fails with a misleading "cannot determine file system type",
    // so surface the real cause and the remedy instead.
    if options.partition_offset.is_none() && is_protective_mbr_only(&partitions) {
        return Err(
            "mmls reports only the GPT protective (0xee) partition: the disk's GPT entries start beyond this image's bounds, which is characteristic of a truncated/partial export. Re-export with a larger --max-bytes, or pass --partition-offset explicitly if the filesystem data is present".to_string(),
        );
    }
    let fls_log_path = unique_path(
        &case_dir
            .join("evidence/logs")
            .join(format!("tsk-fls-{inspected_unix}.txt")),
    );
    let fls_args = fls_args(&image_path, partition_offset);
    let fls = run_capture_streaming(
        &options.fls_bin,
        &["fls"],
        &fls_args,
        options.timeout_secs,
        fls_progress,
        (&fls_log_path, options.max_entries),
    )?;
    let fls_completed = !fls.timed_out;
    if fls.timed_out {
        // A killed fls still produced complete per-line entries — the
        // partial listing is real evidence and must be preserved, but
        // every downstream artifact must know it is not a full walk.
        warnings.push(format!(
            "fls timed out after {}s with {} entries captured — the filesystem listing is PARTIAL, not complete; rerun with a larger --timeout (or --timeout 0) for full coverage",
            options.timeout_secs.unwrap_or_default(),
            fls.lines_seen
        ));
    } else if !fls.output.status_success {
        let mut message = format!(
            "fls failed at offset {}: {}",
            partition_offset,
            fls.output.stderr.trim()
        );
        // A truncated export can still hold the boot sector while $MFT or
        // the FAT lie past EOF; say so instead of leaving a bare
        // "cannot determine file system type".
        if let Some(partition) = partitions
            .iter()
            .find(|partition| partition.allocated && partition.start == partition_offset)
            && let Ok(metadata) = fs::metadata(&image_path)
            && partition.end >= metadata.len() / 512
        {
            message.push_str(
                " (the selected partition extends beyond the image bounds — filesystem metadata may be outside a partial export; retry with a larger --max-bytes)",
            );
        }
        return Err(message);
    }

    let entries = parse_fls_entries(&fls.output.stdout);
    let entries_truncated = fls.entry_count > options.max_entries;
    if entries_truncated {
        warnings.push(format!(
            "filesystem listing truncated from {} to {} entries",
            fls.entry_count, options.max_entries
        ));
    }

    let entries_jsonl_path = unique_path(
        &case_dir
            .join("db/filesystem")
            .join(format!("tsk-files-{inspected_unix}.jsonl")),
    );
    let jsonl = entries
        .iter()
        .map(FlsEntry::to_json)
        .collect::<Vec<_>>()
        .join("\n");
    write_text(&entries_jsonl_path, &(jsonl + "\n"))
        .map_err(|err| format!("failed to write filesystem entries: {err}"))?;

    let summary_path = unique_path(
        &case_dir
            .join("db/filesystem")
            .join(format!("tsk-inspection-{inspected_unix}.json")),
    );
    let summary = inspect_summary_json(&InspectSummaryInput {
        image_path: &image_path,
        inspected_unix,
        partition_offset,
        partitions: &partitions,
        entries: &entries,
        fls_completed,
        warnings: &warnings,
        mmls_log_path: &mmls_log_path,
        fls_log_path: &fls_log_path,
        entries_jsonl_path: &entries_jsonl_path,
        volume: crate::card_volume::summary_fields(case_dir, &image_path, partition_offset, stamp)?,
    });
    write_text(&summary_path, &summary)
        .map_err(|err| format!("failed to write filesystem inspection summary: {err}"))?;

    append_tsk_audit(
        case_dir,
        &format!(
            "{{\"schema_version\":1,\"event\":\"inspect-image-filesystem\",\"inspected_unix\":{},\"image_path\":\"{}\",\"partition_offset\":{},\"partition_count\":{},\"entry_count\":{},\"deleted_count\":{},\"video_candidate_count\":{},\"fls_completed\":{},\"mmls_version\":\"{}\",\"fls_version\":\"{}\",\"mmls_log_path\":\"{}\",\"fls_log_path\":\"{}\",\"entries_jsonl_path\":\"{}\",\"summary_path\":\"{}\",\"warnings\":{}}}",
            inspected_unix,
            json_escape(&image_path.to_string_lossy()),
            partition_offset,
            partitions.len(),
            entries.len(),
            entries.iter().filter(|entry| entry.deleted).count(),
            entries.iter().filter(|entry| entry.video_candidate).count(),
            fls_completed,
            json_escape(&tsk_command_version(&options.mmls_bin, &["mmls"])),
            json_escape(&tsk_command_version(&options.fls_bin, &["fls"])),
            json_escape(&mmls_log_path.to_string_lossy()),
            json_escape(&fls_log_path.to_string_lossy()),
            json_escape(&entries_jsonl_path.to_string_lossy()),
            json_escape(&summary_path.to_string_lossy()),
            audit::json_string_array(&warnings)
        ),
    )?;

    Ok(TskInspectResult {
        image_path,
        inspected_unix,
        partition_offset,
        partitions,
        entries,
        fls_completed,
        deleted_unlisted: 0,
        entries_truncated,
        warnings,
        mmls_log_path,
        fls_log_path,
        entries_jsonl_path,
        summary_path,
    })
}

/// What a batch of recoveries from one image resolves once instead of per
/// inode: the canonical image path, the icat binary and its version (the
/// version probe is a process launch of its own).
pub struct RecoverContext {
    image_path: PathBuf,
    /// The resolved icat and its version. A file the built-in reader listed
    /// needs none, so a missing icat is an error only where it is used.
    icat: Result<(String, String), String>,
    native: std::sync::OnceLock<Result<NativeFiles, String>>,
    names: std::sync::OnceLock<Option<crate::lazy_extract::ListedNames>>,
    present: std::sync::OnceLock<(u64, crate::card_volume::Present)>,
}

type NativeFiles = std::collections::HashMap<String, crate::native_image::NativeFile>;

impl RecoverContext {
    pub fn new(image_path: &Path, icat_bin: &str) -> Result<Self, String> {
        let image_path = canonical_image_path(image_path)?;
        Ok(Self {
            image_path,
            icat: resolve_tool_binary(icat_bin, &["icat"])
                .map(|resolved| (resolved, tsk_command_version(icat_bin, &["icat"])))
                .map_err(|err| format!("{err} (install Sleuth Kit and ensure icat is in PATH)")),
            native: std::sync::OnceLock::new(),
            names: std::sync::OnceLock::new(),
            present: std::sync::OnceLock::new(),
        })
    }

    /// The volume the image holds now.
    pub(crate) fn present(&self, case_dir: &Path, offset: u64) -> crate::card_volume::Present {
        let read = || crate::card_volume::present(case_dir, &self.image_path, offset);
        let (at, present) = self.present.get_or_init(|| (offset, read()));
        if *at == offset {
            present.clone()
        } else {
            read()
        }
    }

    fn native_file(
        &self,
        case_dir: &Path,
        offset: u64,
        inode: &str,
    ) -> Result<&crate::native_image::NativeFile, String> {
        self.native
            .get_or_init(|| {
                // The places in the listing are those of the listed volume.
                let key = self.present(case_dir, offset).key;
                crate::card_volume::CardVolume::load(case_dir, &self.image_path, offset, key)?
                    .newest_listing(case_dir)?;
                crate::native_image::listed_files(case_dir)
            })
            .as_ref()
            .map_err(Clone::clone)?
            .get(inode)
            .ok_or_else(|| format!("{inode} is not in the newest listing of the image"))
    }

    pub fn image_path(&self) -> &Path {
        &self.image_path
    }

    /// SHA-256 of what a recovery with `options` would write now.
    pub(crate) fn digest(
        &self,
        case_dir: &Path,
        options: &TskRecoverOptions,
    ) -> Result<String, String> {
        if crate::native_image::is_native_inode(&options.inode) {
            let file = self.native_file(case_dir, options.partition_offset, &options.inode)?;
            return runs_digest(&self.image_path, &file.runs, u64::MAX);
        }
        inode_digest(&self.image_path, options)
    }
}

pub(crate) fn runs_digest(image: &Path, runs: &[(u64, u64)], bytes: u64) -> Result<String, String> {
    let image = crate::ewf::open_image(image)?;
    let reader = crate::ewf::RunReader::new(image, runs.iter().copied(), &|_| {});
    crate::sha256::digest_reader(std::io::Read::take(reader, bytes))
        .map_err(|err| format!("failed to read the image: {err}"))
}

/// SHA-256 of an inode's content in `image`, read with icat.
pub(crate) fn inode_digest(image: &Path, options: &TskRecoverOptions) -> Result<String, String> {
    let icat = resolve_tool_binary(&options.icat_bin, &["icat"])?;
    let mut command = Command::new(icat);
    command
        .args(icat_args(image, options))
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = crate::util::hide_console(&mut command)
        .spawn()
        .map_err(|err| format!("failed to run icat: {err}"))?;
    let digest = crate::sha256::digest_reader(child.stdout.take().expect("piped icat stdout"));
    let status = child.wait().map_err(|err| format!("icat: {err}"))?;
    if !status.success() {
        return Err(format!("icat failed for inode {}", options.inode));
    }
    digest.map_err(|err| format!("failed to read inode {}: {err}", options.inode))
}

/// SHA-256 of what `image` holds where the read-out of this audit record
/// was read.
pub(crate) fn recorded_digest(image: &Path, record: &serde_json::Value) -> Result<String, String> {
    // The built-in reader's deleted entries and free-space finds; a find is
    // cut where its container ends.
    let runs = match record["event"].as_str() {
        Some("recover-fat-entry") => Some(&record["byte_runs"]),
        Some("recover-unallocated") => Some(&record["unit_runs"]),
        _ => None,
    };
    if let Some(runs) = runs {
        let mut runs: Vec<(u64, u64)> =
            serde_json::from_value(runs.clone()).map_err(|err| err.to_string())?;
        // Sleuth Kit counts units from the start of the partition, and the
        // find starts inside the first one.
        if let Some(unit) = record["unit_bytes"].as_u64().filter(|unit| *unit > 1) {
            let base = record["partition_offset"].as_u64().unwrap_or(0) * 512;
            let skip = record["stream_offset"].as_u64().unwrap_or(0) % unit;
            for (first, count) in &mut runs {
                (*first, *count) = (base + *first * unit, *count * unit);
            }
            if let Some((start, bytes)) = runs.first_mut() {
                (*start, *bytes) = (*start + skip, bytes.saturating_sub(skip));
            }
        }
        let bytes = record["size_bytes"]
            .as_u64()
            .ok_or("the record has no size")?;
        return runs_digest(image, &runs, bytes);
    }
    let inode = record["inode"]
        .as_str()
        .ok_or("the record names no inode")?;
    if crate::native_image::is_native_inode(inode) {
        let runs = record["command_args"]
            .as_array()
            .and_then(|args| {
                args.iter()
                    .map(|run| {
                        let (at, bytes) = run.as_str()?.split_once('+')?;
                        Some((at.parse().ok()?, bytes.parse().ok()?))
                    })
                    .collect::<Option<Vec<_>>>()
            })
            .ok_or("the record names no places")?;
        return runs_digest(image, &runs, u64::MAX);
    }
    let flag = |name: &str| record[name] == true;
    inode_digest(
        image,
        &TskRecoverOptions {
            partition_offset: record["partition_offset"].as_u64().unwrap_or(0),
            inode: inode.to_owned(),
            output_path: None,
            recover_deleted: flag("recover_deleted"),
            include_slack: flag("include_slack"),
            skip_sparse_holes: flag("skip_sparse_holes"),
            icat_bin: "icat".to_owned(),
            timeout_secs: None,
            extract: true,
        },
    )
}

pub fn recover_inode(
    case_dir: &Path,
    image_path: &Path,
    options: &TskRecoverOptions,
) -> Result<TskRecoverResult, String> {
    let context = RecoverContext::new(image_path, &options.icat_bin)?;
    recover_inode_in(case_dir, &context, options, true)
}

/// [`recover_inode`] with the per-image work already done. `sweep_parts`
/// clears dead writers' `.part` files from the output folder first; a batch
/// sweeps each folder once up front instead (listing a folder of thousands
/// of clips per inode made the batch quadratic).
pub fn recover_inode_in(
    case_dir: &Path,
    context: &RecoverContext,
    options: &TskRecoverOptions,
    sweep_parts: bool,
) -> Result<TskRecoverResult, String> {
    recover_candidate(case_dir, context, options, sweep_parts, None)
}
pub(crate) fn recover_candidate(
    case_dir: &Path,
    context: &RecoverContext,
    options: &TskRecoverOptions,
    sweep_parts: bool,
    candidate: Option<&crate::recovery_scan::RecoveryCandidate>,
) -> Result<TskRecoverResult, String> {
    let image_path = context.image_path.clone();
    if options.inode.trim().is_empty() {
        return Err("inode must not be empty".to_string());
    }
    let recovered_unix = now_unix()?;
    let output_path = match &options.output_path {
        Some(path) => {
            if path.exists() {
                return Err(format!(
                    "output already exists: {} (choose a new --output path)",
                    path.display()
                ));
            }
            path.to_path_buf()
        }
        // Not reserved: no empty placeholder under the final name (C2).
        None => crate::util::unique_available_path(
            &case_dir
                .join("artifacts/recovered/filesystem")
                .join(format!("inode_{}.bin", sanitize_filename(&options.inode))),
        ),
    };
    require_case_output_path(case_dir, &output_path, "inode recovery")?;
    if let Some(parent) = output_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| format!("failed to create recovery output directory: {err}"))?;
        if sweep_parts {
            sweep_dead_parts(parent);
        }
    }

    // Before the read: a stamp taken later could be another image's.
    let present = context.present(case_dir, options.partition_offset);
    // The bytes come from icat, or for a file of the built-in listing from
    // the runs it recorded.
    let native = crate::native_image::is_native_inode(&options.inode)
        .then(|| context.native_file(case_dir, options.partition_offset, &options.inode))
        .transpose()?;
    let (icat_bin, tool_version) = match (&native, &context.icat) {
        (Some(_), _) => ("", "built-in FAT32/exFAT reader"),
        (None, Ok((bin, version))) => (bin.as_str(), version.as_str()),
        (None, Err(err)) => return Err(err.clone()),
    };
    let (command_name, args) = match native {
        Some(file) => (
            "frametrace",
            file.runs
                .iter()
                .map(|(offset, bytes)| format!("{offset}+{bytes}"))
                .collect(),
        ),
        None => (options.icat_bin.as_str(), icat_args(&image_path, options)),
    };
    // C2: icat streams into a pid-tagged `.part`; only a complete recovery
    // is published under the final name (a killed recovery leaves just the
    // `.part`, which the server sweeps).
    let part_path = crate::join::pid_part_path(&output_path, std::process::id());
    crate::join::remove_file_retry(&part_path)?;
    let output = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part_path)
        .map_err(|err| format!("failed to create {}: {err}", part_path.display()))?;
    let final_path = output_path;
    let output_path = part_path.clone();
    let copied = if let Some(file) = native {
        let read = crate::ewf::open_image(&image_path).and_then(|image| {
            let reader = crate::ewf::RunReader::new(image, file.runs.iter().copied(), &|_| {});
            copy_hashing(reader, output)
                .map_err(|err| format!("failed to read {}: {err}", options.inode))
        });
        match read {
            Ok(copied) => copied,
            Err(err) => {
                let _ = fs::remove_file(&output_path);
                return Err(err);
            }
        }
    } else {
        let mut command = Command::new(icat_bin);
        command
            .args(&args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = crate::util::hide_console(&mut command)
            .spawn()
            .map_err(|err| format!("failed to run {}: {err}", options.icat_bin))?;
        let mut stderr_pipe = child.stderr.take().expect("piped icat stderr");
        let stderr_reader = std::thread::spawn(move || {
            let mut buffer = Vec::new();
            let _ = std::io::Read::read_to_end(&mut stderr_pipe, &mut buffer);
            buffer
        });
        // One pass: the bytes are hashed and zero-checked while they are
        // written (the old flow re-read every recovered file twice afterwards).
        let stdout_pipe = child.stdout.take().expect("piped icat stdout");
        let copier = std::thread::spawn(move || copy_hashing(stdout_pipe, output));
        // A timeout must never leave the partial file looking like a
        // successful recovery.
        let status = match options.timeout_secs {
            Some(secs) => match child
                .wait_timeout(std::time::Duration::from_secs(secs))
                .map_err(|err| format!("failed to wait for icat: {err}"))?
            {
                Some(status) => status,
                None => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = copier.join();
                    let _ = fs::remove_file(&output_path);
                    return Err(format!(
                        "icat did not finish within {secs}s and was terminated (retry with a larger --timeout)"
                    ));
                }
            },
            None => child
                .wait()
                .map_err(|err| format!("failed to wait for icat: {err}"))?,
        };
        // icat has no children, so its stdout closes when it exits.
        let copied = copier
            .join()
            .unwrap_or_else(|_| Err(std::io::Error::other("copy thread panicked")));
        // C10: bounded — a grandchild holding the pipe must not hang us.
        let stderr_bytes =
            crate::join::join_reader_bounded(stderr_reader, crate::join::READER_JOIN_CAP)
                .unwrap_or_default();
        if !status.success() {
            let _ = fs::remove_file(&output_path);
            return Err(format!(
                "icat failed for inode {} at offset {}: {}",
                options.inode,
                options.partition_offset,
                String::from_utf8_lossy(&stderr_bytes).trim()
            ));
        }
        match copied {
            Ok(copied) => copied,
            Err(err) => {
                let _ = fs::remove_file(&output_path);
                return Err(format!(
                    "failed to write recovered output {}: {err}",
                    output_path.display()
                ));
            }
        }
    };
    let explicit_output = options.output_path.is_some();
    let mut target = final_path;
    let mut published = false;
    for _ in 0..16 {
        match crate::join::publish_part_as(&output_path, &target) {
            Ok(true) => {
                published = true;
                break;
            }
            Ok(false) if !explicit_output => {
                // Another recovery took the name meanwhile: next free one.
                target = crate::util::unique_available_path(&target);
            }
            Ok(false) => break,
            Err(err) => {
                let _ = fs::remove_file(&output_path);
                return Err(err);
            }
        }
    }
    if !published {
        let _ = fs::remove_file(&output_path);
        return Err(format!(
            "output already exists: {} (choose a new --output path)",
            target.display()
        ));
    }
    let output_path = target;

    let output_path = canonicalize_display(&output_path)
        .map_err(|err| format!("failed to canonicalize recovered output: {err}"))?;
    let size_bytes = fs::metadata(&output_path)
        .map_err(|err| format!("failed to read recovered output metadata: {err}"))?
        .len();
    // The digest describes the bytes streamed; the published file must
    // hold exactly those bytes.
    if size_bytes != copied.bytes {
        return Err(format!(
            "recovered output {} holds {size_bytes} bytes but {} were written",
            output_path.display(),
            copied.bytes
        ));
    }
    let sha256 = copied.sha256;
    let validation_status = "candidate-unvalidated".to_string();
    let mut warnings = Vec::new();
    if let Some(file) = native.filter(|file| file.stored() < file.size) {
        warnings.push(format!(
            "저장 위치 기록이 끊겨 {}바이트 중 {}바이트만 읽었습니다",
            file.size,
            file.stored()
        ));
    }
    // An all-zero recovery means the clusters are unallocated or were
    // TRIMmed — routine on SSD images — and must not be reported as
    // recovered content.
    if size_bytes > 0 && copied.all_zero {
        warnings.push(
            "recovered content is entirely zero bytes — the clusters are likely unallocated or TRIMmed (common on SSD images); do not report this as recovered content".to_string(),
        );
    }

    append_tsk_audit(
        case_dir,
        &format!(
            "{{\"schema_version\":1,\"event\":\"{}\",\"recovered_unix\":{},\"image_path\":\"{}\",\"volume_key\":{},\"image_stamp\":{},\"partition_offset\":{},\"inode\":\"{}\",\"candidate_id\":{},\"original_path\":{},\"output_path\":\"{}\",\"size_bytes\":{},\"sha256\":\"{}\",\"validation_status\":\"{}\",\"recover_deleted\":{},\"include_slack\":{},\"skip_sparse_holes\":{},\"icat_version\":\"{}\",\"command\":\"{}\",\"command_args\":{},\"warnings\":{}}}",
            options.audit_event(),
            recovered_unix,
            json_escape(&image_path.to_string_lossy()),
            crate::audit::optional_string(present.key.as_deref()),
            crate::audit::optional_string(present.stamp.as_deref()),
            options.partition_offset,
            json_escape(&options.inode),
            crate::audit::optional_string(candidate.map(|c| c.id.as_str())),
            crate::audit::optional_string(candidate.and_then(|c| c.card_path.as_deref()).or_else(
                || {
                    context
                        .names
                        .get_or_init(|| crate::lazy_extract::ListedNames::load(case_dir))
                        .as_ref()?
                        .get(
                            case_dir,
                            &image_path,
                            options.partition_offset,
                            &options.inode,
                        )
                }
            )),
            json_escape(&output_path.to_string_lossy()),
            size_bytes,
            json_escape(&sha256),
            json_escape(&validation_status),
            options.recover_deleted,
            options.include_slack,
            options.skip_sparse_holes,
            json_escape(tool_version),
            json_escape(command_name),
            audit::json_string_array(&args),
            audit::json_string_array(&warnings)
        ),
    )?;

    Ok(TskRecoverResult {
        image_path,
        output_path,
        recovered_unix,
        partition_offset: options.partition_offset,
        inode: options.inode.clone(),
        size_bytes,
        sha256,
        validation_status,
        warnings,
    })
}

/// Removes `.part` files of dead writers from `dir` (C2), warning on
/// failures.
pub fn sweep_dead_parts(dir: &Path) {
    for (path, result) in crate::join::sweep_stale_parts(dir) {
        if let Err(err) = result {
            eprintln!("warning: {err} ({})", path.display());
        }
    }
}

/// What [`copy_hashing`] saw on the way through.
struct CopiedBytes {
    bytes: u64,
    sha256: String,
    /// Every byte was zero — the recovery is unallocated slack / TRIMmed.
    all_zero: bool,
}

/// Copies `reader` into `file` while hashing it and checking for an
/// all-zero body, then flushes.
fn copy_hashing(mut reader: impl std::io::Read, file: File) -> std::io::Result<CopiedBytes> {
    use std::io::Write;
    let mut writer = std::io::BufWriter::with_capacity(1024 * 1024, file);
    let mut hasher = crate::sha256::Sha256Stream::default();
    let mut buffer = vec![0u8; 1024 * 1024];
    let mut bytes = 0u64;
    let mut all_zero = true;
    loop {
        let read = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        let chunk = &buffer[..read];
        hasher.update(chunk);
        all_zero = all_zero && chunk.iter().all(|byte| *byte == 0);
        writer.write_all(chunk)?;
        bytes += read as u64;
    }
    writer.flush()?;
    Ok(CopiedBytes {
        bytes,
        sha256: hasher.finish(),
        all_zero,
    })
}

pub(crate) struct InspectSummaryInput<'a> {
    pub image_path: &'a Path,
    pub inspected_unix: u64,
    pub partition_offset: u64,
    pub partitions: &'a [MmlsPartition],
    pub entries: &'a [FlsEntry],
    pub fls_completed: bool,
    pub warnings: &'a [String],
    pub mmls_log_path: &'a Path,
    pub fls_log_path: &'a Path,
    pub entries_jsonl_path: &'a Path,
    /// `card_volume::summary_fields`.
    pub volume: serde_json::Value,
}

pub(crate) fn inspect_summary_json(input: &InspectSummaryInput<'_>) -> String {
    let partitions_json = input
        .partitions
        .iter()
        .map(MmlsPartition::to_json)
        .collect::<Vec<_>>()
        .join(",");
    format!(
        "{{\n  \"schema_version\": 1,\n  \"image_path\": \"{}\",\n  \"inspected_unix\": {},\n  \"partition_offset\": {},\n  \"volume_key\": {},\n  \"image_stamp\": {},\n  \"unscoped_ids\": {},\n  \"partition_count\": {},\n  \"entry_count\": {},\n  \"deleted_count\": {},\n  \"video_candidate_count\": {},\n  \"fls_completed\": {},\n  \"warnings\": {},\n  \"mmls_log_path\": \"{}\",\n  \"fls_log_path\": \"{}\",\n  \"entries_jsonl_path\": \"{}\",\n  \"partitions\": [{}]\n}}\n",
        json_escape(&input.image_path.to_string_lossy()),
        input.inspected_unix,
        input.partition_offset,
        input.volume["volume_key"],
        input.volume["image_stamp"],
        input.volume["unscoped_ids"],
        input.partitions.len(),
        input.entries.len(),
        input.entries.iter().filter(|entry| entry.deleted).count(),
        input
            .entries
            .iter()
            .filter(|entry| entry.video_candidate)
            .count(),
        input.fls_completed,
        audit::json_string_array(input.warnings),
        json_escape(&input.mmls_log_path.to_string_lossy()),
        json_escape(&input.fls_log_path.to_string_lossy()),
        json_escape(&input.entries_jsonl_path.to_string_lossy()),
        partitions_json
    )
}

pub(crate) fn append_tsk_audit(case_dir: &Path, body_json: &str) -> Result<(), String> {
    audit::append_chained_jsonl(&case_dir.join("evidence/logs/tsk-audit.jsonl"), body_json)
}

pub(crate) fn canonical_image_path(path: &Path) -> Result<PathBuf, String> {
    // libewf-backed tools (mmls/fls/icat reading E01 directly) cannot open
    // relative or mixed-separator paths — canonicalize to an absolute,
    // separator-normalized, non-extended path before spawning them.
    let path = crate::util::canonicalize_display(path).map_err(|err| {
        format!(
            "failed to canonicalize image path {}: {err}",
            path.display()
        )
    })?;
    if !path.is_file() {
        return Err(format!("forensic image is not a file: {}", path.display()));
    }
    Ok(path)
}

/// A file of an image as its file system lists it now.
pub(crate) struct ListedNow {
    pub inode: String,
    pub path: String,
    pub size: Option<u64>,
    pub deleted: bool,
    /// Where its bytes are, from the built-in reader.
    pub runs: Vec<(u64, u64)>,
}

/// The files of the volume at `offset` as fls lists them now. Nothing is
/// written to a case.
pub(crate) fn list_now(image: &Path, offset: u64) -> Result<Vec<ListedNow>, String> {
    let output = run_capture("fls", &["fls"], &fls_args(image, offset), None)?;
    if !output.status_success {
        return Err(format!("fls: {}", output.stderr.trim()));
    }
    Ok(parse_fls_entries(&output.stdout)
        .into_iter()
        .filter_map(|entry| {
            Some(ListedNow {
                inode: entry.inode?,
                path: entry.path?,
                size: entry.size_bytes,
                deleted: entry.deleted,
                runs: Vec::new(),
            })
        })
        .collect())
}

fn run_capture(
    binary: &str,
    allowed: &[&str],
    args: &[String],
    timeout_secs: Option<u64>,
) -> Result<CommandOutput, String> {
    let resolved_binary = resolve_tool_binary(binary, allowed)
        .map_err(|err| format!("{err} (install Sleuth Kit and ensure {binary} is in PATH)"))?;
    let mut command = Command::new(&resolved_binary);
    command.args(args);
    let output = crate::util::run_with_timeout(&mut command, timeout_secs)
        .map_err(|err| format!("failed to run {binary}: {err}"))?;
    if let Some(secs) = timeout_secs
        && !output.status.success()
    {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("did not finish within") || stderr.contains("terminated") {
            return Err(format!(
                "{binary} did not finish within {secs}s and was terminated (retry with a larger --timeout)"
            ));
        }
    }
    Ok(CommandOutput {
        status_success: output.status.success(),
        stdout: crate::util::tool_output_text(&output.stdout),
        stderr: crate::util::tool_output_text(&output.stderr),
    })
}

/// Timeout-aware capture that counts stdout lines as they stream —
/// fls's full-filesystem walk can take ~25 minutes on a ~230GiB E01,
/// and callers need live entry counts plus the partial output a killed
/// run still produced. Unlike `run_capture`/`run_with_timeout`, a
/// timeout returns Ok with `timed_out: true` instead of discarding the
/// partial buffer.
struct StreamedOutput {
    output: CommandOutput,
    /// The timeout killed the child; `output.stdout` holds every line
    /// captured before termination (each complete line is still usable).
    timed_out: bool,
    /// Newlines seen on stdout before termination (≈ fls entry count).
    lines_seen: u64,
    entry_count: usize,
}

fn run_capture_streaming(
    binary: &str,
    allowed: &[&str],
    args: &[String],
    timeout_secs: Option<u64>,
    on_lines: Option<&(dyn Fn(u64) + Send + Sync)>,
    listing: (&Path, usize),
) -> Result<StreamedOutput, String> {
    let resolved_binary = resolve_tool_binary(binary, allowed)
        .map_err(|err| format!("{err} (install Sleuth Kit and ensure {binary} is in PATH)"))?;
    let mut command = Command::new(&resolved_binary);
    command.args(args);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = crate::util::hide_console(&mut command)
        .spawn()
        .map_err(|err| format!("failed to run {binary}: {err}"))?;
    drain_listing(child, timeout_secs, on_lines, Some(listing))
}

/// Reads a piped child's stdout/stderr on dedicated threads, counting
/// stdout newlines as they arrive so long-running tools report live
/// progress. A timeout kills the child but keeps every line already
/// captured (`timed_out: true`); the caller decides whether partial
/// output is usable.
fn drain_listing(
    mut child: std::process::Child,
    timeout_secs: Option<u64>,
    on_lines: Option<&(dyn Fn(u64) + Send + Sync)>,
    listing: Option<(&Path, usize)>,
) -> Result<StreamedOutput, String> {
    let stdout_pipe = child.stdout.take().expect("piped stdout");
    let mut stderr_pipe = child.stderr.take().expect("piped stderr");
    std::thread::scope(|scope| {
        let stderr_reader = scope.spawn(move || {
            use std::io::Read;
            let mut buffer = Vec::new();
            stderr_pipe
                .by_ref()
                .take(1024 * 1024)
                .read_to_end(&mut buffer)?;
            if std::io::copy(&mut stderr_pipe, &mut std::io::sink())? > 0 {
                buffer.extend_from_slice(b"\n[stderr truncated]");
            }
            Ok::<_, std::io::Error>(buffer)
        });
        let stdout_reader = scope.spawn(move || -> std::io::Result<_> {
            use std::io::{BufRead, Read, Write};
            let mut pipe = std::io::BufReader::new(stdout_pipe);
            let mut log = listing
                .map(|(path, _)| fs::File::create(path).map(std::io::BufWriter::new))
                .transpose()?;
            let mut line = Vec::new();
            let mut buffer = Vec::new();
            let (mut lines, mut entries) = (0u64, 0usize);
            loop {
                line.clear();
                const MAX_LINE: u64 = 1024 * 1024;
                if pipe
                    .by_ref()
                    .take(MAX_LINE + 1)
                    .read_until(b'\n', &mut line)?
                    == 0
                {
                    break;
                }
                if let Some(log) = &mut log {
                    log.write_all(&line)?;
                }
                if line.len() as u64 > MAX_LINE {
                    return Err(std::io::Error::other("oversized fls line"));
                }
                if line.last() == Some(&b'\n') {
                    lines += 1;
                    if let Some(report) = on_lines
                        && lines % 5000 == 0
                    {
                        report(lines);
                    }
                }
                if let Some((_, max)) = listing {
                    if parse_fls_entry(&crate::util::tool_output_text(&line)).is_none() {
                        continue;
                    }
                    entries += 1;
                    if entries > max {
                        continue;
                    }
                }
                buffer.extend_from_slice(&line);
            }
            if let Some(log) = &mut log {
                log.flush()?;
            }
            if let Some(report) = on_lines {
                report(lines);
            }
            Ok((buffer, lines, entries, log))
        });
        let status = match timeout_secs {
            Some(secs) => child
                .wait_timeout(std::time::Duration::from_secs(secs))
                .map_err(|err| format!("failed to wait for streamed tool: {err}"))?,
            None => Some(
                child
                    .wait()
                    .map_err(|err| format!("failed to wait for streamed tool: {err}"))?,
            ),
        };
        let timed_out = status.is_none();
        if timed_out {
            let _ = child.kill();
            let _ = child.wait();
        }
        let (stdout, lines_seen, entry_count, log) = stdout_reader
            .join()
            .map_err(|_| "fls stdout reader failed; listing PARTIAL")?
            .map_err(|e| format!("fls listing PARTIAL: {e}"))?;
        let stderr = stderr_reader
            .join()
            .map_err(|_| "fls stderr reader failed")?
            .map_err(|e| format!("fls listing PARTIAL: {e}"))?;
        let status_success = status.is_some_and(|s| s.success());
        let stderr = crate::util::tool_output_text(&stderr);
        if let Some(mut log) = log {
            use std::io::Write;
            writeln!(
                log,
                "\nstatus_success: {status_success}\n\nstderr:\n{stderr}"
            )
            .and_then(|()| log.flush())
            .map_err(|err| format!("failed to finish fls log: {err}"))?;
        }
        Ok(StreamedOutput {
            output: CommandOutput {
                status_success,
                // fls prints names in the ANSI code page on Windows.
                stdout: crate::util::tool_output_text(&stdout),
                stderr,
            },
            timed_out,
            lines_seen,
            entry_count,
        })
    })
}

#[derive(Debug, Clone)]
struct CommandOutput {
    status_success: bool,
    stdout: String,
    stderr: String,
}

impl CommandOutput {
    fn combined_text(&self) -> String {
        format!(
            "status_success: {}\n\nstdout:\n{}\n\nstderr:\n{}\n",
            self.status_success, self.stdout, self.stderr
        )
    }
}

pub(crate) fn tsk_command_version(binary: &str, allowed: &[&str]) -> String {
    command_version(binary, allowed, "-V")
}

fn parse_mmls_partitions(text: &str) -> Vec<MmlsPartition> {
    text.lines()
        .filter_map(|line| {
            let fields = line.split_whitespace().collect::<Vec<_>>();
            if fields.len() < 5 || !fields[0].ends_with(':') {
                return None;
            }
            let start = fields.get(2)?.parse::<u64>().ok()?;
            let end = fields.get(3)?.parse::<u64>().ok()?;
            let length = fields.get(4)?.parse::<u64>().ok()?;
            let slot_type = fields[1];
            let description = if fields.len() > 5 {
                fields[5..].join(" ")
            } else {
                String::new()
            };
            let description_lc = description.to_ascii_lowercase();
            let allocated = slot_type != "Meta"
                && slot_type != "-------"
                && !description_lc.contains("unallocated")
                && !description_lc.contains("primary table");
            Some(MmlsPartition {
                slot: fields[0].trim_end_matches(':').to_string(),
                start,
                end,
                length,
                description,
                allocated,
            })
        })
        .collect()
}

/// Picks the partition to inspect. Auto-selection prefers partitions whose
/// mmls description names a data filesystem (NTFS/exFAT/FAT/HFS+/APFS/ext)
/// — on a GPT disk the first allocated partition is typically the tiny
/// EFI System Partition and on DOS layouts the first is often an Extended
/// Table container; both would yield an (almost) empty listing presented
/// as a successful inspection, i.e. a wrong-negative forensic result.
fn choose_partition_offset(partitions: &[MmlsPartition], explicit: Option<u64>) -> u64 {
    explicit.unwrap_or_else(|| {
        let allocated: Vec<&MmlsPartition> = partitions
            .iter()
            .filter(|partition| partition.allocated)
            .collect();
        let looks_like_data_fs = |partition: &MmlsPartition| {
            let description = partition.description.to_ascii_lowercase();
            // EFI System Partitions are FAT but hold the boot loader, not
            // evidence; excluding them before the data-filesystem match is
            // what makes GPT auto-selection correct.
            if description.contains("efi system") {
                return false;
            }
            [
                "ntfs",
                "exfat",
                "fat",
                "hfs",
                "apfs",
                "ext2",
                "ext3",
                "ext4",
                "linux filesystem",
            ]
            .iter()
            .any(|fs| description.contains(fs))
        };
        // When no description matches a filesystem keyword — e.g. win32
        // mmls prints an empty/mojibake name for a non-ASCII GPT label —
        // fall back to the largest allocated partition that is not a
        // known container/reserved slot, not simply the first allocated
        // one (which on GPT is usually the tiny Microsoft reserved
        // partition and holds no filesystem).
        let is_system_slot = |partition: &MmlsPartition| {
            let description = partition.description.to_ascii_lowercase();
            description.contains("reserved partition")
                || description.contains("bios boot")
                || description.contains("efi system")
                || is_gpt_safety_partition(partition)
        };
        allocated
            .iter()
            .find(|partition| looks_like_data_fs(partition))
            .copied()
            .or_else(|| {
                allocated
                    .iter()
                    .copied()
                    .filter(|partition| !is_system_slot(partition))
                    .max_by_key(|partition| partition.length)
            })
            .or_else(|| allocated.first().copied())
            .map(|partition| partition.start)
            .unwrap_or(0)
    })
}

/// The protective-MBR 0xee slot mmls prints for a GPT disk — a metadata
/// placeholder, never a filesystem-bearing partition.
fn is_gpt_safety_partition(partition: &MmlsPartition) -> bool {
    let description = partition.description.to_ascii_lowercase();
    description.contains("safety partition") || description.contains("(0xee)")
}

/// True when every allocated slot is the GPT protective partition — what
/// mmls shows for a truncated GPT export whose real partition entries lie
/// beyond the image bounds (TSK then discards the whole table).
fn is_protective_mbr_only(partitions: &[MmlsPartition]) -> bool {
    let allocated: Vec<&MmlsPartition> = partitions
        .iter()
        .filter(|partition| partition.allocated)
        .collect();
    !allocated.is_empty()
        && allocated
            .iter()
            .all(|partition| is_gpt_safety_partition(partition))
}

fn parse_fls_entries(text: &str) -> Vec<FlsEntry> {
    text.lines().filter_map(parse_fls_entry).collect()
}

fn parse_fls_entry(line: &str) -> Option<FlsEntry> {
    let raw = line.trim();
    if raw.is_empty() {
        return None;
    }
    let (left, right) = raw.split_once(':')?;
    let tokens = left.split_whitespace().collect::<Vec<_>>();
    let file_type = tokens
        .iter()
        .find(|token| token.contains('/'))
        .map(|token| token.trim_matches('+').to_string());
    let inode = tokens
        .iter()
        .rev()
        .find(|token| token.chars().any(|ch| ch.is_ascii_digit()))
        .map(|token| token.trim_matches('+').to_string());
    // `fls -l` appends tab-separated columns after the name: mtime, atime,
    // ctime, crtime, size, uid, gid. Names cannot hold a tab on any
    // filesystem fls reads, so the first column is the whole path.
    let mut columns = right.trim().split('\t');
    let path = columns.next().unwrap_or_default().trim().to_string();
    let size_bytes = columns
        .nth(4)
        .and_then(|size| size.trim().parse::<u64>().ok());
    let deleted = tokens.contains(&"*") || path.ends_with(" (deleted)");
    // A directory or TSK virtual entry ($OrphanFiles, …) is never a video,
    // whatever its name ends with — extracting one with icat fails.
    let is_container = file_type.as_deref().is_some_and(|kind| {
        kind.split('/')
            .any(|part| part.eq_ignore_ascii_case("d") || part.eq_ignore_ascii_case("v"))
    });
    let video_candidate = !is_container && path_has_video_extension(&path);

    Some(FlsEntry {
        raw_line: raw.to_string(),
        file_type,
        inode,
        path: Some(path),
        deleted,
        video_candidate,
        size_bytes,
    })
}

/// Whether `path` ends in one of the video extensions the listing marks
/// as `video_candidate` (the deleted-video triage uses the same rule).
pub(crate) fn path_has_video_extension(path: &str) -> bool {
    let Some((_, extension)) = path.rsplit_once('.') else {
        return false;
    };
    let extension = extension
        .trim()
        .trim_end_matches("(deleted)")
        .trim()
        .to_ascii_lowercase();
    VIDEO_EXTENSIONS
        .iter()
        .any(|known| extension.eq_ignore_ascii_case(known))
}

fn fls_args(image_path: &Path, offset: u64) -> Vec<String> {
    vec![
        "-r".to_string(),
        "-p".to_string(),
        // Sizes (and times) per entry: the review lists live videos with
        // their size before any of them is read out of the image.
        "-l".to_string(),
        "-o".to_string(),
        offset.to_string(),
        tsk_path_string(image_path),
    ]
}

fn icat_args(image_path: &Path, options: &TskRecoverOptions) -> Vec<String> {
    let mut args = Vec::new();
    if options.skip_sparse_holes {
        args.push("-h".to_string());
    }
    if options.recover_deleted {
        args.push("-r".to_string());
    }
    if options.include_slack {
        args.push("-s".to_string());
    }
    args.extend([
        "-o".to_string(),
        options.partition_offset.to_string(),
        tsk_path_string(image_path),
        options.inode.clone(),
    ]);
    args
}

pub(crate) fn tsk_path_string(path: &Path) -> String {
    let raw = audit::path_string(path);
    raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_string()
}

/// The record id of a `recover-inode` entry: `inode:<partition>:<inode>`,
/// the output path standing in for a missing inode. A sign-off binds hashes
/// by this id and the viewer builds the same one (assets/viewer/30-records.js),
/// so its spelling must not change.
pub(crate) fn recovered_record_id(row: &serde_json::Value) -> String {
    let plain = |value: &serde_json::Value| {
        value
            .as_str()
            .map_or_else(|| value.to_string(), str::to_string)
    };
    let offset = row
        .get("partition_offset")
        .filter(|v| !v.is_null())
        .map_or_else(|| "0".to_string(), plain);
    let inode = row
        .get("inode")
        .filter(|v| !v.is_null() && v.as_str() != Some(""))
        .map(plain)
        .or_else(|| row.get("output_path")?.as_str().map(str::to_string))
        .unwrap_or_default();
    format!("inode:{offset}:{inode}")
}

#[cfg(test)]
mod tests {
    use super::{
        DEFAULT_MAX_ENTRIES, TskInspectOptions, TskRecoverOptions, choose_partition_offset,
        drain_listing, fls_args, icat_args, is_protective_mbr_only, parse_fls_entry,
        parse_mmls_partitions,
    };
    use std::path::Path;
    use std::process::{Command, Stdio};

    #[test]
    fn parses_mmls_allocated_partition_offsets() {
        let text = "\
DOS Partition Table
Offset Sector: 0
Units are in 512-byte sectors

      Slot      Start        End          Length       Description
000:  Meta      0000000000   0000000000   0000000001   Primary Table (#0)
001:  -------   0000000000   0000002047   0000002048   Unallocated
002:  000:000   0000002048   0004095999   0004093952   NTFS / exFAT (0x07)
";
        let partitions = parse_mmls_partitions(text);
        assert_eq!(partitions.len(), 3);
        assert_eq!(choose_partition_offset(&partitions, None), 2048);
        assert_eq!(choose_partition_offset(&partitions, Some(63)), 63);
    }

    /// GPT disks list the small EFI System Partition first; auto-selection
    /// must skip it in favor of the data volume, or the examiner sees an
    /// (almost) empty listing presented as a successful inspection.
    #[test]
    fn choose_partition_skips_efi_system_partition() {
        let text = "\
GUID Partition Table (EFI)
Offset Sector: 0
Units are in 512-byte sectors

      Slot      Start        End          Length       Description
000:  Meta      0000000000   0000000000   0000000001   Safety Table
001:  -------   0000000000   0000002047   0000002048   Unallocated
002:  000:000   0000002048   0000004111   0000002064   EFI System Partition (FAT)
003:  000:001   0000004112   0209715199   0209711088   NTFS / exFAT (0x07)
";
        let partitions = parse_mmls_partitions(text);
        assert_eq!(choose_partition_offset(&partitions, None), 4112);
    }

    /// win32 mmls prints an empty description for GPT names it cannot
    /// render (non-ASCII), so the data partition never matches a
    /// filesystem keyword. Auto-selection must then take the largest
    /// allocated non-reserved partition — not the tiny Microsoft reserved
    /// partition that sorts first (real case: #914_260812_PC_SSD_004).
    #[test]
    fn choose_partition_skips_microsoft_reserved_with_blank_description() {
        let text = "\
GUID Partition Table (EFI)
Offset Sector: 0
Units are in 512-byte sectors

      Slot      Start        End          Length       Description
000:  Meta      0000000000   0000000000   0000000001   Safety Table
001:  Meta      0000000001   0000000001   0000000001   GPT Header
002:  Meta      0000000002   0000000033   0000000032   Partition Table
003:  000       0000000034   0000032767   0000032734   Microsoft reserved partition
004:  001       0000032768   0976773119   0976740352
";
        let partitions = parse_mmls_partitions(text);
        assert_eq!(choose_partition_offset(&partitions, None), 32768);
    }

    /// A DOS extended layout lists the container ("Extended Table") before
    /// the logical data volume; the container must not be chosen.
    #[test]
    fn choose_partition_skips_extended_table_container() {
        let text = "\
DOS Partition Table
Offset Sector: 0
Units are in 512-byte sectors

      Slot      Start        End          Length       Description
000:  Meta      0000000000   0000000000   0000000001   Primary Table (#0)
001:  000:000   0000002048   0004116223   0004114176   DOS Extended (0x05)
002:  001:000   0004116480   1000215215   0996098736   NTFS / exFAT (0x07)
";
        let partitions = parse_mmls_partitions(text);
        assert_eq!(choose_partition_offset(&partitions, None), 4116480);
    }

    /// On a truncated GPT export TSK discards the partition table when the
    /// first populated entries start beyond the image bounds, so mmls
    /// prints only the protective-MBR 0xee slot. That layout must be
    /// detected as "protective only" so the examiner gets a clear cause
    /// instead of `fls failed at offset 1` (real case: 16 MiB prefix of
    /// #462_250530_BSH_PC1).
    #[test]
    fn detects_protective_mbr_only_truncated_gpt() {
        let text = "\
DOS Partition Table
Offset Sector: 0
Units are in 512-byte sectors

      Slot      Start        End          Length       Description
000:  Meta      0000000000   0000000000   0000000001   Primary Table (#0)
001:  -------   0000000000   0000000000   0000000001   Unallocated
002:  000:000   0000000001   4294967295   4294967295   GPT Safety Partition (0xee)
";
        let partitions = parse_mmls_partitions(text);
        assert!(is_protective_mbr_only(&partitions));
    }

    /// A normal DOS layout with a real data partition is not
    /// protective-only, and a GPT disk that did parse keeps its real
    /// partitions eligible.
    #[test]
    fn normal_layouts_are_not_protective_only() {
        let dos = "\
DOS Partition Table
Offset Sector: 0
Units are in 512-byte sectors

      Slot      Start        End          Length       Description
000:  Meta      0000000000   0000000000   0000000001   Primary Table (#0)
001:  -------   0000000000   0000002047   0000002048   Unallocated
002:  000:000   0000002048   0004095999   0004093952   NTFS / exFAT (0x07)
";
        assert!(!is_protective_mbr_only(&parse_mmls_partitions(dos)));
        assert!(!is_protective_mbr_only(&[]));
    }

    #[test]
    fn parses_deleted_fls_video_entries() {
        let entry =
            parse_fls_entry("r/r * 1304-128-1: /BLACKBOX/event001.mp4 (deleted)").expect("entry");
        assert_eq!(entry.file_type.as_deref(), Some("r/r"));
        assert_eq!(entry.inode.as_deref(), Some("1304-128-1"));
        assert_eq!(
            entry.path.as_deref(),
            Some("/BLACKBOX/event001.mp4 (deleted)")
        );
        assert!(entry.deleted);
        assert!(entry.video_candidate);
    }

    #[test]
    fn copy_hashing_writes_hashes_and_flags_zero_bodies_in_one_pass() {
        let dir = std::env::temp_dir().join(format!("ft-copy-hashing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Larger than one copy buffer, with the only non-zero byte at the end.
        let mut data = vec![0u8; 3 * 1024 * 1024 + 17];
        *data.last_mut().unwrap() = 7;
        let path = dir.join("out.bin");
        let copied = super::copy_hashing(
            std::io::Cursor::new(data.clone()),
            std::fs::File::create(&path).unwrap(),
        )
        .unwrap();
        assert_eq!(copied.bytes, data.len() as u64);
        assert_eq!(copied.sha256, crate::sha256::digest_bytes(&data));
        assert!(!copied.all_zero);
        assert_eq!(std::fs::read(&path).unwrap(), data);
        let zeros = super::copy_hashing(
            std::io::Cursor::new(vec![0u8; 4096]),
            std::fs::File::create(dir.join("zero.bin")).unwrap(),
        )
        .unwrap();
        assert!(zeros.all_zero);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ssd_probe_never_fails_hard() {
        // Machine-dependent answer; it must only never panic, and a path
        // that does not exist is unknown.
        let _ = crate::util::path_on_ssd(&std::env::temp_dir());
        assert_eq!(
            crate::util::path_on_ssd(Path::new("Q:\\definitely\\missing\\x.E01")),
            None
        );
    }

    #[test]
    fn long_listing_lines_keep_the_path_and_read_the_size() {
        let line = "r/r 519:\tEVENT/20260924_214412_EVT_1.avi\t2026-09-24 21:44:12 (KST)\t2026-09-24 00:00:00 (KST)\t0000-00-00 00:00:00 (UTC)\t2026-09-24 21:44:12 (KST)\t40140800\t0\t0";
        let entry = parse_fls_entry(line).expect("entry");
        assert_eq!(
            entry.path.as_deref(),
            Some("EVENT/20260924_214412_EVT_1.avi")
        );
        assert_eq!(entry.inode.as_deref(), Some("519"));
        assert_eq!(entry.size_bytes, Some(40_140_800));
        assert!(entry.video_candidate && !entry.deleted);
        let deleted = parse_fls_entry(
            "r/r * 525:\tEVENT/old.avi\t2026-09-24 21:44:12 (KST)\t2026-09-24 00:00:00 (KST)\t0000-00-00 00:00:00 (UTC)\t2026-09-24 21:44:12 (KST)\t3016\t0\t0",
        )
        .expect("entry");
        assert!(deleted.deleted);
        assert_eq!(deleted.path.as_deref(), Some("EVENT/old.avi"));
        // A plain (non -l) line still parses, without a size.
        let plain = parse_fls_entry("r/r 7:\tPARK/x.mp4").expect("entry");
        assert_eq!(plain.path.as_deref(), Some("PARK/x.mp4"));
        assert_eq!(plain.size_bytes, None);
    }

    #[test]
    fn allocated_fls_videos_are_candidates_but_directories_are_not() {
        let live = parse_fls_entry("r/r 12550151:\tINF/20261017_170617_INF_1.AVI").expect("entry");
        assert!(!live.deleted);
        assert!(live.video_candidate);
        let dir = parse_fls_entry("d/d 8:\tbackup.avi").expect("entry");
        assert!(!dir.video_candidate);
        let virt = parse_fls_entry("v/v 99:\t$OrphanFiles").expect("entry");
        assert!(!virt.video_candidate);
    }

    #[test]
    fn listing_cap_never_cuts_a_real_card() {
        // A 256 GB dashcam card: ~4 channels x 1-minute clips plus deleted
        // entries runs into the tens of thousands.
        const { assert!(DEFAULT_MAX_ENTRIES >= 1_000_000) };
        assert_eq!(
            TskInspectOptions::default().max_entries,
            DEFAULT_MAX_ENTRIES
        );
    }

    #[test]
    fn builds_tsk_command_args() {
        let image = Path::new("/cases/image.raw");
        assert_eq!(
            fls_args(image, 2048),
            vec!["-r", "-p", "-l", "-o", "2048", "/cases/image.raw"]
        );

        let options = TskRecoverOptions {
            partition_offset: 2048,
            inode: "1304-128-1".to_string(),
            output_path: None,
            recover_deleted: true,
            include_slack: false,
            skip_sparse_holes: true,
            icat_bin: "icat".to_string(),
            timeout_secs: None,
            extract: false,
        };
        assert_eq!(
            icat_args(image, &options),
            vec!["-h", "-r", "-o", "2048", "/cases/image.raw", "1304-128-1"]
        );
        // Merge review M2: the audit event follows `extract`, not the icat
        // `-r` flag (a manual recover-inode without -r is still a recovery).
        assert_eq!(options.audit_event(), "recover-inode");
        let live = TskRecoverOptions {
            recover_deleted: false,
            extract: true,
            ..options.clone()
        };
        assert_eq!(live.audit_event(), "extract-inode");
        assert!(!icat_args(image, &live).contains(&"-r".to_string()));
        let manual = TskRecoverOptions {
            recover_deleted: false,
            ..options
        };
        assert_eq!(manual.audit_event(), "recover-inode");
    }

    /// Spawns a shell child that prints `lines` to stdout and then sleeps
    /// `sleep_secs` before exiting — a stand-in for fls emitting entries
    /// during a long walk. Tests drive `drain_listing` directly so the
    /// tool-whitelist policy never enters the picture.
    #[cfg(windows)]
    fn spawn_line_printer(lines: &[&str], sleep_secs: u64) -> std::process::Child {
        let mut script = lines
            .iter()
            .map(|line| format!("echo {line}"))
            .collect::<Vec<_>>()
            .join("& ");
        if sleep_secs > 0 {
            // `timeout /t` refuses redirected stdin; ping pacing is the
            // stock Windows sleep that survives Stdio::null().
            script.push_str(&format!("& ping -n {sleep_secs} 127.0.0.1 >NUL"));
        }
        Command::new("cmd")
            .args(["/C", &script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn line printer")
    }

    #[cfg(unix)]
    fn spawn_line_printer(lines: &[&str], sleep_secs: u64) -> std::process::Child {
        let mut script = lines
            .iter()
            .map(|line| format!("echo {line}"))
            .collect::<Vec<_>>()
            .join("; ");
        if sleep_secs > 0 {
            script.push_str(&format!("; sleep {sleep_secs}"));
        }
        Command::new("sh")
            .args(["-c", &script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn line printer")
    }

    #[test]
    fn streaming_capture_counts_lines_and_reports_progress() {
        use std::sync::{Arc, Mutex};
        let reports = Arc::new(Mutex::new(Vec::new()));
        let reports_clone = reports.clone();
        let progress = move |lines: u64| reports_clone.lock().unwrap().push(lines);
        let child = spawn_line_printer(&["alpha", "beta", "gamma"], 0);
        let result = drain_listing(child, Some(30), Some(&progress), None).expect("drained");
        assert!(result.output.status_success);
        assert!(!result.timed_out);
        assert_eq!(result.lines_seen, 3);
        assert!(result.output.stdout.contains("alpha"));
        assert!(result.output.stdout.contains("gamma"));
        // The reader always reports the final line count once, even below
        // the 5000-line incremental threshold.
        assert_eq!(*reports.lock().unwrap(), vec![3]);
    }

    #[test]
    fn streaming_capture_preserves_partial_output_on_timeout() {
        // 5s sleep with a 3s timeout: cmd's own startup latency must not
        // race the kill (it did at 1s under parallel test load), and the
        // grandchild (ping on Windows) keeps the stdout pipe open until
        // it exits — enough to prove partial capture without a
        // minute-long test.
        let child = spawn_line_printer(&["partial-entry"], 5);
        let result = drain_listing(child, Some(3), None, None).expect("drained");
        assert!(result.timed_out);
        assert!(!result.output.status_success);
        // The line emitted before the kill must survive in the partial
        // buffer — a timed-out listing is evidence, not an error.
        assert!(result.lines_seen >= 1);
        assert!(result.output.stdout.contains("partial-entry"));
    }

    #[test]
    fn streaming_capture_distinguishes_nonzero_exit_from_timeout() {
        #[cfg(windows)]
        let child = Command::new("cmd")
            .args(["/C", "echo doomed& exit /b 3"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn failing child");
        #[cfg(unix)]
        let child = Command::new("sh")
            .args(["-c", "echo doomed; exit 3"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn failing child");
        let result = drain_listing(child, Some(30), None, None).expect("drained");
        assert!(!result.timed_out);
        assert!(!result.output.status_success);
        assert!(result.output.stdout.contains("doomed"));
    }

    fn inspect_result(fls_completed: bool, entries_truncated: bool) -> super::TskInspectResult {
        super::TskInspectResult {
            image_path: Path::new("img.raw").to_path_buf(),
            inspected_unix: 1,
            partition_offset: 0,
            partitions: Vec::new(),
            entries: Vec::new(),
            fls_completed,
            deleted_unlisted: 0,
            entries_truncated,
            warnings: Vec::new(),
            mmls_log_path: Path::new("m").to_path_buf(),
            fls_log_path: Path::new("f").to_path_buf(),
            entries_jsonl_path: Path::new("e").to_path_buf(),
            summary_path: Path::new("s").to_path_buf(),
        }
    }

    /// C7 / B16: a timed-out or truncated listing is PARTIAL (exit 5),
    /// never a clean completion.
    #[test]
    fn partial_reason_table() {
        use super::{EXIT_PARTIAL, partial_reason};
        assert_eq!(EXIT_PARTIAL, 5);
        assert_eq!(partial_reason(&inspect_result(true, false)), None);
        assert!(
            partial_reason(&inspect_result(false, false))
                .unwrap()
                .contains("timed out")
        );
        assert!(
            partial_reason(&inspect_result(true, true))
                .unwrap()
                .contains("truncated")
        );
        let both = partial_reason(&inspect_result(false, true)).unwrap();
        assert!(both.contains("timed out") && both.contains("truncated"));
    }

    /// C7: one hour per started terabyte, at least one hour; an EWF set
    /// counts all its segments.
    #[test]
    fn inspect_timeout_scales_with_image_size() {
        use super::{scaled_inspect_timeout_secs, scaled_timeout_for_bytes};
        const TB: u64 = 1_000_000_000_000;
        assert_eq!(scaled_timeout_for_bytes(0), 3600);
        assert_eq!(scaled_timeout_for_bytes(232 * 1_000_000_000), 3600);
        assert_eq!(scaled_timeout_for_bytes(TB), 3600);
        assert_eq!(scaled_timeout_for_bytes(TB + 1), 7200);
        assert_eq!(scaled_timeout_for_bytes(4 * TB), 4 * 3600);
        let dir = std::env::temp_dir().join(format!("ft-c7-ewf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let first = dir.join("disk.E01");
        std::fs::write(&first, vec![0u8; 10]).unwrap();
        std::fs::write(dir.join("disk.E02"), vec![0u8; 10]).unwrap();
        std::fs::write(dir.join("other.E01"), vec![0u8; 10]).unwrap();
        assert_eq!(super::image_size_for_timeout(&first), 20);
        assert_eq!(scaled_inspect_timeout_secs(&first), 3600);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// C2: icat writes into a pid-tagged `.part`; a failed recovery leaves
    /// nothing, a successful one is published under the final name only.
    #[cfg(unix)]
    #[test]
    fn icat_recovery_publishes_only_complete_output() {
        use std::os::unix::fs::PermissionsExt;
        let case = std::env::temp_dir().join(format!("ft-c2-icat-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&case);
        std::fs::create_dir_all(case.join("evidence/logs")).unwrap();
        let image = case.join("disk.raw");
        std::fs::write(&image, b"img").unwrap();
        let icat = |name: &str, body: &str| {
            let dir = case.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("icat");
            std::fs::write(
                &path,
                format!("#!/bin/sh\n[ \"$1\" = --warm ] && exit 0\n{body}\n"),
            )
            .unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            crate::test_support::warm_unix_script(&path);
            path.to_string_lossy().to_string()
        };
        let options = |bin: String| TskRecoverOptions {
            partition_offset: 0,
            inode: "42".to_string(),
            output_path: None,
            recover_deleted: false,
            include_slack: false,
            skip_sparse_holes: false,
            icat_bin: bin,
            timeout_secs: Some(30),
            extract: false,
        };
        let out_dir = case.join("artifacts/recovered/filesystem");
        let failing = icat("fail", "printf 'partial'; exit 1");
        assert!(super::recover_inode(&case, &image, &options(failing)).is_err());
        let names = |dir: &Path| -> Vec<String> {
            std::fs::read_dir(dir)
                .map(|entries| {
                    entries
                        .flatten()
                        .map(|e| e.file_name().to_string_lossy().to_string())
                        .collect()
                })
                .unwrap_or_default()
        };
        assert!(names(&out_dir).is_empty(), "{:?}", names(&out_dir));
        let working = icat("ok", "printf 'recovered-bytes'");
        let result = super::recover_inode(&case, &image, &options(working)).unwrap();
        assert!(result.output_path.ends_with("inode_42.bin"));
        assert_eq!(names(&out_dir), ["inode_42.bin"]);
        assert_eq!(
            std::fs::read(&result.output_path).unwrap(),
            b"recovered-bytes"
        );
        // Merge review M2: an extraction of a live file is logged as
        // `extract-inode` (never counted as a recovery), a recovery as
        // `recover-inode`.
        let extracted = case.join("artifacts/extracted/DCIM/a.mp4");
        let mut extract = options(icat("ok2", "printf 'live-bytes'"));
        extract.extract = true;
        extract.output_path = Some(extracted.clone());
        super::recover_inode(&case, &image, &extract).unwrap();
        let events: Vec<String> =
            std::fs::read_to_string(case.join("evidence/logs/tsk-audit.jsonl"))
                .unwrap()
                .lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .filter_map(|row| row["event"].as_str().map(str::to_string))
                .collect();
        assert_eq!(events, ["recover-inode", "extract-inode"], "{events:?}");
        let _ = std::fs::remove_dir_all(&case);
    }
}

#[cfg(unix)]
#[test]
fn redo_fls_limit() {
    let path = std::env::temp_dir().join(format!("ft-fls-{}", std::process::id()));
    let child = Command::new("printf")
        .arg("r/r 4: a.mp4\nr/r 5: b.mp4\n")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let got = drain_listing(child, Some(10), None, Some((&path, 1))).unwrap();
    assert_eq!(parse_fls_entries(&got.output.stdout).len(), 1);
    assert!(fs::read_to_string(&path).unwrap().contains("b.mp4"));
    fs::remove_file(path).unwrap();
}

#[cfg(test)]
mod inspection_tests {
    use super::*;
    #[test]
    fn inspect_image_streams_into_reserved_log() {
        if resolve_tool_binary("fls", &["fls"]).is_err() {
            eprintln!("skipping real FAT inspection: fls unavailable");
            return;
        }
        let case = crate::util::unique_dir(&std::env::temp_dir().join("ft-real-fls"));
        fs::create_dir_all(case.join("evidence/logs")).unwrap();
        fs::create_dir_all(case.join("db/filesystem")).unwrap();
        let image = case.join("fixture.raw");
        let mut disk = crate::fatfs::tests::Fat32Builder::new(1, 65536);
        disk.add_file(2, "camera.mp4", b"synthetic");
        fs::write(&image, disk.build()).unwrap();
        let result = inspect_image(&case, &image, &TskInspectOptions::default(), None).unwrap();
        assert!(partial_reason(&result).is_none());
        assert!(
            result
                .entries
                .iter()
                .any(|r| r.path.as_deref() == Some("camera.mp4") && r.video_candidate)
        );
        assert!(
            fs::read_to_string(result.fls_log_path)
                .unwrap()
                .contains("camera.mp4")
        );
        fs::remove_dir_all(case).unwrap();
    }
}
