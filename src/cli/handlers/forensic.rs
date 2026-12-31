use super::*;
use crate::audit;
use crate::card_volume::CardVolume;
use crate::carve::{self, CarveOptions};
use crate::case_db;
use crate::checkpoint::ResumeMode;
use crate::e01::{self, E01Options};
use crate::lazy_extract::{
    allocated_video_selectors, deleted_video_selectors, legacy_extracted_file,
    legacy_extracted_relative_path, path_key,
};
use crate::tsk::{self, TskInspectOptions, TskRecoverOptions};
use crate::util::json_escape;
use std::path::Path;

pub fn inspect_e01(
    case_dir: &Path,
    e01_file: &Path,
    options: E01Options,
    filesystem: bool,
) -> Result<(), String> {
    ensure_case(case_dir)?;
    let is_corrupted = e01::inspect_e01(case_dir, e01_file, &options)?;
    let row = case_db::register_evidence_source(
        case_dir,
        &case_db::EvidenceSourceInput {
            kind: "e01".to_string(),
            path: e01_file.to_path_buf(),
            source_id: None,
            write_protect: None,
            acquisition_tool: Some(e01::inspecting_tool(&options).to_string()),
            evidence_hash: None,
            notes: Some("Auto-registered by inspect-e01".to_string()),
            metadata_json: None,
        },
    )?;
    println!("E01 inspected");
    if is_corrupted {
        println!(
            "warning: ewfinfo flags this segment set as corrupted/incomplete; see the info log"
        );
    }
    println!("source registered: {} ({})", row.source_id, row.kind);
    println!("source: {}", e01_file.display());
    println!(
        "audit log: {}",
        case_dir.join("evidence/logs/e01-audit.jsonl").display()
    );
    if filesystem {
        // TSK reads the E01 through libewf, so filesystem triage needs no
        // raw export; decompression makes any probe-class timeout
        // meaningless, so run unbounded.
        println!("filesystem triage: the E01 is read in place (no export)");
        let tsk_options = crate::tsk::TskInspectOptions {
            timeout_secs: None,
            ..Default::default()
        };
        // C7 / B16: a partial listing (direct triage) exits 5 — completed,
        // but the server must report it as partial, never as a clean pass.
        if let Some(reason) = inspect_image_run(case_dir, e01_file, tsk_options, false)? {
            exit_partial(&reason);
        }
    }
    Ok(())
}

/// C7 / B16 contract: the step completed and recorded everything, but its
/// result is PARTIAL. The last stderr line starts with
/// [`crate::tsk::PARTIAL_LINE_PREFIX`].
fn exit_partial(reason: &str) -> ! {
    use std::io::Write;
    let _ = std::io::stdout().flush();
    eprintln!("{}{reason}", crate::tsk::PARTIAL_LINE_PREFIX);
    let _ = std::io::stderr().flush();
    std::process::exit(crate::tsk::EXIT_PARTIAL);
}

pub fn verify_e01(case_dir: &Path, e01_file: &Path, options: E01Options) -> Result<(), String> {
    ensure_case(case_dir)?;
    let log = e01::verify_e01(case_dir, e01_file, &options)
        .map_err(|err| format!("E01 hash verification failed: {err}"))?;
    println!("E01 hash verification: verified (stored hash matches the recomputed media)");
    println!("verify log: {}", log.display());
    Ok(())
}

pub fn import_e01(case_dir: &Path, e01_file: &Path, options: E01Options) -> Result<(), String> {
    ensure_case(case_dir)?;
    let source = case_db::register_evidence_source(
        case_dir,
        &case_db::EvidenceSourceInput {
            kind: "e01".to_string(),
            path: e01_file.to_path_buf(),
            source_id: None,
            write_protect: None,
            acquisition_tool: Some("libewf".to_string()),
            evidence_hash: None,
            notes: Some("Auto-registered by import-e01".to_string()),
            metadata_json: Some(e01_options_json(&options)),
        },
    )?;
    let job = case_db::start_job(
        case_dir,
        "import-e01",
        e01_file,
        None,
        &e01_options_json(&options),
    )?;
    let result = match e01::import_e01(case_dir, e01_file, &options) {
        Ok(result) => result,
        Err(err) => {
            let _ = case_db::fail_job(case_dir, &job.job_id, &err);
            return Err(err);
        }
    };
    // FrameTrace digested the exported raw image itself, so its hash is
    // recorded as computed, not operator-supplied.
    let raw_source = case_db::register_evidence_source_with_origin(
        case_dir,
        &case_db::EvidenceSourceInput {
            kind: "raw-image".to_string(),
            path: result.raw_output_path.clone(),
            source_id: None,
            write_protect: Some("derived read-only image; preserve original E01".to_string()),
            acquisition_tool: Some("libewf ewfexport".to_string()),
            evidence_hash: Some(result.raw_sha256.clone()),
            notes: Some(format!("Exported from source {}", source.source_id)),
            metadata_json: None,
        },
        case_db::HashOrigin::Computed,
    )
    .inspect_err(|err| {
        let _ = case_db::fail_job(case_dir, &job.job_id, err);
    })?;
    super::case::print_source_changes(case_dir, &raw_source);
    case_db::complete_job(case_dir, &job.job_id, 1, "import-e01 completed")?;
    println!("E01 imported");
    println!("source registered: {} ({})", source.source_id, source.kind);
    println!("job: {} ({})", job.job_id, job.job_type);
    println!("source: {}", result.e01_path.display());
    println!("raw output: {}", result.raw_output_path.display());
    println!("raw sha256: {}", result.raw_sha256);
    if let Some(e01_sha256) = result.e01_sha256 {
        println!("E01 sha256: {e01_sha256}");
    }
    println!("info log: {}", result.ewfinfo_log_path.display());
    if let Some(path) = result.ewfverify_log_path {
        println!("verify log: {}", path.display());
    }
    println!("export log: {}", result.ewfexport_log_path.display());
    // R19-S2 (P29/P32): the paths are quoted, or named by a placeholder.
    println!(
        "{}",
        next_carve_file_hint(case_dir, &result.raw_output_path)
    );
    Ok(())
}

pub fn carve_file(
    case_dir: &Path,
    source_file: &Path,
    options: CarveOptions,
    resume: ResumeMode,
) -> Result<(), String> {
    ensure_case(case_dir)?;
    // C1: an imported raw image is carved only when its completion marker
    // proves the export finished (a killed import's torn image is refused).
    e01::require_complete_case_raw(case_dir, source_file)?;
    let source = case_db::register_evidence_source(
        case_dir,
        &case_db::EvidenceSourceInput {
            kind: "raw-image".to_string(),
            path: source_file.to_path_buf(),
            source_id: None,
            write_protect: None,
            acquisition_tool: None,
            evidence_hash: None,
            notes: Some("Auto-registered by carve-file".to_string()),
            metadata_json: Some(carve_options_json(&options)),
        },
    )?;
    let job = case_db::start_job(
        case_dir,
        "carve-file",
        source_file,
        Some(options.max_candidates as u64),
        &carve_options_json(&options),
    )?;
    let progress_job_id = job.job_id.clone();
    let progress = move |done: u64, total: u64| {
        let _ = case_db::report_job_progress(case_dir, &progress_job_id, Some(total), done);
    };
    let result = match carve::carve_file(case_dir, source_file, &options, resume, Some(&progress)) {
        Ok(result) => result,
        Err(err) => {
            let _ = case_db::fail_job(case_dir, &job.job_id, &err);
            return Err(err);
        }
    };
    let rebuilt = rebuild_headerless(case_dir, &result.artifacts);
    case_db::complete_job(
        case_dir,
        &job.job_id,
        result.artifacts.len() as u64,
        "carve-file completed",
    )?;
    println!("carve complete");
    println!("source registered: {} ({})", source.source_id, source.kind);
    println!("job: {} ({})", job.job_id, job.job_type);
    println!("source: {}", result.source_path.display());
    println!("artifacts carved: {}", result.artifacts.len());
    if rebuilt > 0 {
        println!("headerless videos rebuilt for playback: {rebuilt}");
    }
    if result.resumed_artifacts > 0 || result.resumed_scan_offset > 0 {
        println!(
            "resumed from checkpoint: {} artifact(s) reused, scan offset {}",
            result.resumed_artifacts, result.resumed_scan_offset
        );
    }
    println!(
        "results: {}",
        case_dir.join("db/carve_results.json").display()
    );
    Ok(())
}

/// A playable copy of every carved frame run (footage without a header);
/// returns how many were made. The carved bytes stay as they are.
fn rebuild_headerless(case_dir: &Path, artifacts: &[carve::CarvedArtifact]) -> usize {
    use crate::frame_carve::RunKind;
    let mut rebuilt = 0;
    for artifact in artifacts {
        let (kind, extension) = match artifact.signature.as_str() {
            "avi-frames" => (RunKind::AviChunks, "avi"),
            "h264-frames" | "h265-frames" => (RunKind::AvccNals, "mp4"),
            _ => continue,
        };
        let target = case_dir
            .join("artifacts/Recovery/Repaired")
            .join(format!("{}.{extension}", artifact.id));
        if artifact.duplicate_of.is_some() || target.is_file() {
            continue;
        }
        match crate::video_repair::rebuild_frames(
            case_dir,
            None,
            &artifact.output_path,
            kind,
            &target,
        ) {
            Ok(_) => rebuilt += 1,
            Err(err) => crate::util::print_step_warning(&format!(
                "{}: 헤더 없는 영상을 재생용 파일로 만들지 못했습니다 — 꺼낸 데이터는 {}에 있습니다: {err}",
                artifact.id,
                artifact.output_path.display()
            )),
        }
    }
    rebuilt
}

pub fn inspect_image(
    case_dir: &Path,
    image_file: &Path,
    options: TskInspectOptions,
) -> Result<(), String> {
    // C7 / B16: exit code 5 when the listing is partial.
    if let Some(reason) = inspect_image_run(case_dir, image_file, options, false)? {
        exit_partial(&reason);
    }
    Ok(())
}

/// Runs the inspection; `Ok(Some(reason))` when the result is partial
/// (fls timed out, or the listing was truncated to `--max-entries`).
/// With `native`, the built-in reader is used, as when it was listed before.
fn inspect_image_run(
    case_dir: &Path,
    image_file: &Path,
    options: TskInspectOptions,
    native: bool,
) -> Result<Option<String>, String> {
    ensure_case(case_dir)?;
    // Without Sleuth Kit the built-in FAT32 / exFAT reader lists the image.
    // One the caller named explicitly is never replaced.
    let native = native
        || options.fls_bin == "fls"
            && crate::tool_policy::resolve_tool_binary(&options.fls_bin, &["fls"]).is_err();
    let source = case_db::register_evidence_source(
        case_dir,
        &case_db::EvidenceSourceInput {
            kind: "forensic-image".to_string(),
            path: image_file.to_path_buf(),
            source_id: None,
            write_protect: Some(
                "treat image as read-only; recover into derived artifacts".to_string(),
            ),
            acquisition_tool: Some(
                if native {
                    "FrameTrace FAT32/exFAT reader"
                } else {
                    "Sleuth Kit mmls/fls"
                }
                .to_string(),
            ),
            evidence_hash: None,
            notes: Some("Auto-registered by inspect-image".to_string()),
            metadata_json: Some(tsk_inspect_options_json(&options)),
        },
    )?;
    // fls has no total up front: the cap (`max_entries`) is not one — the
    // workstation showed it as "0/5000000" progress.
    let job = case_db::start_job(
        case_dir,
        "inspect-image",
        image_file,
        None,
        &tsk_inspect_options_json(&options),
    )?;
    let progress_job_id = job.job_id.clone();
    let fls_progress = move |entries_seen: u64| {
        // fls reports no total up front — only the running entry count is
        // honest progress.
        let _ = case_db::report_job_progress(case_dir, &progress_job_id, None, entries_seen);
    };
    let inspected = if native {
        crate::native_image::inspect(
            case_dir,
            image_file,
            options.partition_offset,
            options.max_entries,
        )
    } else {
        tsk::inspect_image(case_dir, image_file, &options, Some(&fls_progress))
    };
    let result = match inspected {
        Ok(result) => result,
        Err(err) => {
            let _ = case_db::fail_job(case_dir, &job.job_id, &err);
            return Err(err);
        }
    };
    case_db::complete_job(
        case_dir,
        &job.job_id,
        result.entries.len() as u64,
        if result.fls_completed {
            "inspect-image completed"
        } else {
            "inspect-image completed with a PARTIAL fls listing (timeout)"
        },
    )?;
    println!("filesystem image inspected");
    println!("source registered: {} ({})", source.source_id, source.kind);
    println!("job: {} ({})", job.job_id, job.job_type);
    println!("image: {}", result.image_path.display());
    println!("partition offset: {}", result.partition_offset);
    println!("partitions: {}", result.partitions.len());
    println!("entries: {}", result.entries.len());
    println!(
        "deleted entries: {}",
        result.entries.iter().filter(|entry| entry.deleted).count() + result.deleted_unlisted
    );
    if native {
        println!(
            "note: only live files are in the listing; run scan-deleted to grade the deleted videos and search the free space"
        );
    }
    println!(
        "video candidates: {}",
        result
            .entries
            .iter()
            .filter(|entry| entry.video_candidate)
            .count()
    );
    println!("summary: {}", result.summary_path.display());
    println!("entries jsonl: {}", result.entries_jsonl_path.display());
    println!("mmls log: {}", result.mmls_log_path.display());
    println!("fls log: {}", result.fls_log_path.display());
    if !result.warnings.is_empty() {
        println!("warnings: {}", result.warnings.len());
        for warning in &result.warnings {
            println!("warning: {warning}");
        }
    }
    for line in crate::card_volume::not_compared(case_dir) {
        println!("warning: {line}");
    }
    Ok(crate::tsk::partial_reason(&result))
}

pub fn recover_inode(
    case_dir: &Path,
    image_file: &Path,
    options: TskRecoverOptions,
) -> Result<(), String> {
    let mut options = options;
    crate::card_volume::require_inspected(case_dir, image_file, options.partition_offset)?;
    options.inode = CardVolume::open(case_dir, image_file, options.partition_offset)?
        .inode(&options.inode)?
        .to_owned();
    run_recover_inode(case_dir, image_file, options).map(|_| ())
}

/// [`recover_inode`] returning the recovery result (recover-batch keeps
/// the new output's audit identity for the rest of the batch, M1).
fn run_recover_inode(
    case_dir: &Path,
    image_file: &Path,
    options: TskRecoverOptions,
) -> Result<tsk::TskRecoverResult, String> {
    ensure_case(case_dir)?;
    // Merge review M2: a live-file copy is an extraction, not a recovery.
    let event = options.audit_event();
    let source = case_db::register_evidence_source(
        case_dir,
        &case_db::EvidenceSourceInput {
            kind: "forensic-image".to_string(),
            path: image_file.to_path_buf(),
            source_id: None,
            write_protect: Some("source image read-only; inode output is derived".to_string()),
            acquisition_tool: Some("Sleuth Kit icat".to_string()),
            evidence_hash: None,
            notes: Some(format!("Auto-registered by {event}")),
            metadata_json: Some(tsk_recover_options_json(&options)),
        },
    )?;
    let job = case_db::start_job(
        case_dir,
        event,
        image_file,
        Some(1),
        &tsk_recover_options_json(&options),
    )?;
    let result = match tsk::recover_inode(case_dir, image_file, &options) {
        Ok(result) => result,
        Err(err) => {
            let _ = case_db::fail_job(case_dir, &job.job_id, &err);
            return Err(err);
        }
    };
    case_db::complete_job(case_dir, &job.job_id, 1, &format!("{event} completed"))?;
    println!(
        "{}",
        if options.extract {
            "inode extracted"
        } else {
            "inode recovered"
        }
    );
    println!("source registered: {} ({})", source.source_id, source.kind);
    println!("job: {} ({})", job.job_id, job.job_type);
    println!("image: {}", result.image_path.display());
    println!("partition offset: {}", result.partition_offset);
    println!("inode: {}", result.inode);
    println!("output: {}", result.output_path.display());
    println!("size bytes: {}", result.size_bytes);
    println!("sha256: {}", result.sha256);
    println!("validation: {}", result.validation_status);
    for warning in &result.warnings {
        println!("warning: {warning}");
    }
    println!(
        "{}",
        next_scan_folder_hint(
            case_dir,
            result
                .output_path
                .parent()
                .unwrap_or_else(|| Path::new("."))
        )
    );
    Ok(result)
}

/// R19-S2: `next: carve-file "<case>" "<raw>"` — each path quoted when
/// paste-safe, else `<케이스 폴더>` / `<파일>` and the reason
/// ([`crate::paste_path::hint_command`]).
pub(crate) fn next_carve_file_hint(case_dir: &Path, raw: &Path) -> String {
    use crate::paste_path::{Arg, hint_command};
    hint_command(&[
        Arg::Word("next: carve-file"),
        Arg::Path(case_dir, "<케이스 폴더>"),
        Arg::Path(raw, "<파일>"),
    ])
}

/// R19-S2: `next: scan-folder "<case>" "<folder>" --no-ffprobe`.
pub(crate) fn next_scan_folder_hint(case_dir: &Path, folder: &Path) -> String {
    use crate::paste_path::{Arg, hint_command};
    hint_command(&[
        Arg::Word("next: scan-folder"),
        Arg::Path(case_dir, "<케이스 폴더>"),
        Arg::Path(folder, "<폴더>"),
        Arg::Word("--no-ffprobe"),
    ])
}

/// Indexes the live videos of the latest filesystem inspection where their
/// extraction would put them, without reading any of them: the review opens
/// as soon as the card is listed, and each clip is read out of the image
/// when it is first played or exported ([`crate::lazy_extract`]).
pub fn index_image_files(case_dir: &Path) -> Result<(), String> {
    ensure_case(case_dir)?;
    let listing = crate::lazy_extract::allocated_listing(case_dir)?.ok_or_else(|| {
        "no filesystem inspection found; run inspect-image or inspect-e01 --filesystem first"
            .to_string()
    })?;
    let case_root = crate::util::canonicalize_display(case_dir)
        .map_err(|err| format!("failed to canonicalize case directory: {err}"))?;
    let root = crate::lazy_extract::extracted_root(&case_root);
    let without_size = listing
        .files
        .iter()
        .filter(|file| file.size_bytes.is_none())
        .count();
    let listed: Vec<crate::scan::ListedVideo> = listing
        .files
        .iter()
        .map(|file| crate::scan::ListedVideo {
            origin: file.origin(&listing),
            path: root.join(&file.relative),
            relative_path: file.relative.to_string_lossy().to_string(),
            size_bytes: file.size_bytes.unwrap_or(0),
        })
        .collect();
    let result = crate::scan::index_listed_videos(case_dir, &root, &listed)?;
    for warning in &result.warnings {
        eprintln!("warning: {warning}");
    }
    println!(
        "indexed {} live video(s) from the image listing; each is read out of the image when first played or exported",
        result.video_count
    );
    println!("image: {}", listing.image_path.display());
    if without_size > 0 {
        println!(
            "warning: {without_size} listed file(s) have no size (inspection made without fls -l); re-run the analysis to list sizes"
        );
    }
    Ok(())
}

/// Finds the deleted videos of the latest inspected image without reading
/// them out ([`crate::recovery_scan`]); the review lists them graded, and
/// each is read when first played or exported.
pub fn scan_deleted(case_dir: &Path) -> Result<(), String> {
    ensure_case(case_dir)?;
    let job = case_db::start_job(case_dir, "scan-deleted", case_dir, None, "{}")?;
    let job_id = job.job_id.clone();
    let last = std::sync::Mutex::new(std::time::Instant::now());
    let progress = move |done: u64, total: u64| {
        let mut last = last.lock().unwrap_or_else(|e| e.into_inner());
        if done >= total || last.elapsed() >= std::time::Duration::from_secs(1) {
            *last = std::time::Instant::now();
            let _ = case_db::report_job_progress(case_dir, &job_id, Some(total), done);
        }
    };
    let summary = match crate::recovery_scan::scan_deleted(case_dir, Some(&progress)) {
        Ok(summary) => summary,
        Err(err) => {
            let _ = case_db::fail_job(case_dir, &job.job_id, &err);
            return Err(err);
        }
    };
    let found = summary.deleted_entries + summary.carved + summary.frame_runs;
    case_db::complete_job(
        case_dir,
        &job.job_id,
        found as u64,
        "scan-deleted completed",
    )?;
    println!("deleted video scan complete (nothing read out yet)");
    println!("reader: {}", summary.backend);
    println!(
        "deleted entries: {} (intact {}, partly overwritten {}, overwritten {}, unknown {}{})",
        summary.deleted_entries,
        summary.intact,
        summary.partial - summary.cut,
        summary.overwritten,
        summary.unknown,
        summary.cut_count()
    );
    println!(
        "unallocated space scanned: {} bytes, carved candidates: {}",
        summary.unallocated_bytes, summary.carved
    );
    println!("headerless frame runs: {}", summary.frame_runs);
    println!(
        "allocated tails scanned: {} file(s), {} bytes, candidates found there: {}",
        summary.tail_files, summary.tail_bytes, summary.tail_candidates
    );
    println!("candidates: {}", summary.candidates_path.display());
    for warning in &summary.warnings {
        println!("warning: {warning}");
    }
    Ok(())
}

/// See [`crate::client_summary`].
pub fn client_summary(
    case_dir: &Path,
    at: &str,
    clock_offset: i64,
    minutes: i64,
) -> Result<(), String> {
    ensure_case(case_dir)?;
    let moment = crate::client_summary::Moment::parse(at, clock_offset, minutes)?;
    let path = crate::client_summary::write(case_dir, &moment)?;
    println!("client summary: {}", path.display());
    Ok(())
}

/// See [`crate::card_recovery`].
pub fn recover_card(case_dir: &Path, admin: bool) -> Result<(), String> {
    ensure_case(case_dir)?;
    let job = case_db::start_job(case_dir, "recover-card", case_dir, None, "{}")?;
    let job_id = job.job_id.clone();
    let progress = move |done: u64, total: u64| {
        let _ = case_db::report_job_progress(case_dir, &job_id, Some(total), done);
    };
    let recovery = crate::card_recovery::recover_case_card(case_dir, admin, Some(&progress))
        .inspect_err(|err| {
            let _ = case_db::fail_job(case_dir, &job.job_id, err);
        })?;
    case_db::complete_job(
        case_dir,
        &job.job_id,
        recovery.read_out as u64,
        "recover-card completed",
    )?;
    println!(
        "카드에서 삭제된 영상 {}개를 찾아 {}개를 케이스로 꺼냈습니다 (덮어쓰기 없음 {}, 일부 덮어씀 {}, 전부 덮어씀 {}{}, 빈 영역에서 찾음 {}, 실패 {})",
        recovery.scan.deleted_entries + recovery.scan.carved + recovery.scan.frame_runs,
        recovery.read_out,
        recovery.scan.intact,
        recovery.scan.partial - recovery.scan.cut,
        recovery.scan.overwritten,
        recovery.scan.cut_count(),
        recovery.scan.carved + recovery.scan.frame_runs,
        recovery.failed
    );
    for warning in &recovery.scan.warnings {
        crate::util::print_step_warning(warning);
    }
    Ok(())
}

/// Ends this process with the answer of [`crate::volume::hand_over`].
#[cfg(windows)]
pub fn open_volume_for(letter: char, pid: u32, started: u64) -> Result<(), String> {
    std::process::exit(crate::volume::hand_over(letter, pid, started) as i32)
}

#[cfg(not(windows))]
pub fn open_volume_for(_letter: char, _pid: u32, _started: u64) -> Result<(), String> {
    Err("Windows only".into())
}

/// Repairs a broken/recovered video into `artifacts/Recovery/Repaired/`
/// ([`crate::video_repair`]); the source is never modified.
pub fn repair_video(case_dir: &Path, video: &Path) -> Result<(), String> {
    ensure_case(case_dir)?;
    crate::lazy_extract::ensure_materialized(case_dir, video)?;
    let source = crate::util::canonicalize_display(video)
        .map_err(|err| format!("failed to open {}: {err}", video.display()))?;
    let entry = crate::video_repair::repair_video(case_dir, &source)?;
    let field = |key: &str| entry.get(key).and_then(|v| v.as_str()).unwrap_or("-");
    let reused = entry.get("reused").and_then(|v| v.as_bool()) == Some(true);
    println!(
        "{} ({}): {}",
        if reused {
            "already repaired"
        } else {
            "repaired"
        },
        field("method"),
        field("output_path")
    );
    println!("sha256: {}", field("sha256"));
    println!("validation: {}", field("validation_status"));
    for note in entry
        .get("notes")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str())
    {
        println!("note: {note}");
    }
    Ok(())
}

/// One icat recovery of a batch; `slot` is its position in the outcomes.
struct RecoverTask {
    slot: usize,
    selector: String,
    action: &'static str,
    detail_folder: &'static str,
    options: TskRecoverOptions,
    /// Set when the output is taken for this item's earlier one: what to
    /// report once its content has been checked.
    kept: Option<String>,
    /// The inspection's `fls -l` size of a live file, when listed.
    size_hint: Option<u64>,
}

/// How many icat recoveries run at once. Each one decompresses the E01 on
/// its own core, so a solid-state source scales with cores; a spinning or
/// unidentified disk (USB bridges often do not say) gets two streams, which
/// overlaps decompression with I/O without thrashing the heads.
/// `FRAMETRACE_EXTRACT_JOBS` overrides.
fn recover_workers(image: &Path, tasks: usize) -> usize {
    let configured = std::env::var("FRAMETRACE_EXTRACT_JOBS")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok());
    let cores = std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(4);
    workers_for(configured, crate::util::path_on_ssd(image), cores, tasks)
}

/// Pure part of [`recover_workers`].
fn workers_for(configured: Option<usize>, ssd: Option<bool>, cores: usize, tasks: usize) -> usize {
    let workers = match configured.filter(|jobs| *jobs > 0) {
        Some(jobs) => jobs,
        None if ssd == Some(true) => cores.clamp(2, 8),
        None => 2,
    };
    workers.clamp(1, 32).min(tasks.max(1))
}

/// Runs `tasks` on a worker pool and fills their `slots`. The image, icat
/// and the source registration are resolved once for the batch (they cost
/// a process launch and several fsynced log/DB writes per item before), and
/// the batch job reports done/total so the workstation shows real progress.
fn run_recover_tasks(
    case_dir: &Path,
    image_file: &Path,
    image_identity: &str,
    volume: &CardVolume,
    job_id: &str,
    tasks: &[RecoverTask],
    slots: &mut [Option<BatchOutcome>],
) {
    if tasks.is_empty() {
        return;
    }
    let failed = |task: &RecoverTask, detail: String| BatchOutcome {
        selector: task.selector.clone(),
        action: task.action,
        status: "failed",
        detail,
    };
    let setup = tsk::RecoverContext::new(image_file, "icat").and_then(|context| {
        case_db::register_evidence_source(
            case_dir,
            &case_db::EvidenceSourceInput {
                kind: "forensic-image".to_string(),
                path: image_file.to_path_buf(),
                source_id: None,
                write_protect: Some("source image read-only; inode output is derived".to_string()),
                acquisition_tool: Some("Sleuth Kit icat".to_string()),
                evidence_hash: None,
                notes: Some("Auto-registered by recover-batch".to_string()),
                metadata_json: None,
            },
        )?;
        Ok(context)
    });
    let context = match setup {
        Ok(context) => context,
        Err(err) => {
            for task in tasks {
                slots[task.slot] = Some(failed(task, err.clone()));
            }
            return;
        }
    };
    let mut folders = std::collections::BTreeSet::new();
    for task in tasks {
        if let Some(parent) = task.options.output_path.as_deref().and_then(Path::parent) {
            folders.insert(parent.to_path_buf());
        }
    }
    for folder in &folders {
        tsk::sweep_dead_parts(folder);
    }

    let total = tasks.len() as u64;
    let workers = recover_workers(context.image_path(), tasks.len());
    println!("recovering {total} item(s) with {workers} worker(s)");
    let next = std::sync::atomic::AtomicUsize::new(0);
    let done = std::sync::atomic::AtomicU64::new(0);
    let last_report = std::sync::Mutex::new(std::time::Instant::now());
    let results = std::sync::Mutex::new(Vec::with_capacity(tasks.len()));
    let largest_so_far = std::sync::atomic::AtomicU64::new(0);
    let out_of_space: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
    // Hunch: never fill the case volume. Every worker may be writing a file
    // as large as the largest one so far (or as this one's listed size), so
    // the reserve covers all of them.
    let space_refusal = |task: &RecoverTask| -> Option<String> {
        let mut stop = out_of_space.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(reason) = stop.as_ref() {
            return Some(reason.clone());
        }
        if !task.options.extract {
            return None;
        }
        let target = task.options.output_path.as_deref()?;
        let free = crate::diskspace::available_bytes(target).unwrap_or(u64::MAX);
        let in_flight = largest_so_far
            .load(std::sync::atomic::Ordering::SeqCst)
            .max(task.size_hint.unwrap_or(0))
            .saturating_mul(workers as u64);
        let reason = extraction_space_check(free, in_flight).err()?;
        eprintln!("{reason}");
        *stop = Some(reason.clone());
        Some(reason)
    };
    let records = outputs_of_volume(case_dir, volume, image_identity);
    let last_records: std::collections::HashMap<&Path, &InodeOutputRecord> = records
        .iter()
        .map(|record| (record.output_path.as_path(), record))
        .collect();
    let keep = |task: &RecoverTask, output: &Path, record: Option<&InodeOutputRecord>, detail| {
        let image = || context.digest(case_dir, &task.options);
        let present = context.present(case_dir, task.options.partition_offset);
        let checked = match record {
            Some(record) => record.require_content(output, present.stamp.as_deref(), true, image),
            // Only the index names the file as this item's.
            None => crate::media_receipt::review_digest(output)
                .and_then(|digest| require_image_content(output, &digest, image)),
        };
        match checked {
            Ok(()) => BatchOutcome {
                selector: task.selector.clone(),
                action: task.action,
                status: "skipped",
                detail,
            },
            Err(err) => failed(task, err),
        }
    };
    let run_one = |task: &RecoverTask| -> BatchOutcome {
        if let (Some(detail), Some(output)) = (&task.kept, task.options.output_path.as_deref()) {
            let record = crate::util::canonicalize_display(output)
                .ok()
                .and_then(|path| last_records.get(path.as_path()).copied());
            return keep(task, output, record, detail.clone());
        }
        if let Some(reason) = space_refusal(task) {
            return failed(task, reason);
        }
        // A live file can be read out by playback/export at the same time
        // (lazy_extract::ensure_materialized): both take the inode's lock,
        // and a copy that landed meanwhile is this item's own output.
        let _lock = if task.options.extract {
            match crate::lazy_extract::lock_target(
                case_dir,
                &crate::lazy_extract::inode_lock_key(
                    task.options.partition_offset,
                    &task.options.inode,
                ),
            ) {
                Ok(lock) => Some(lock),
                Err(err) => return failed(task, err),
            }
        } else {
            None
        };
        if let Some(output) = task.options.output_path.as_deref()
            && output.exists()
        {
            let records = outputs_of_volume(case_dir, volume, image_identity);
            if proven_own_output(
                output,
                image_identity,
                task.options.partition_offset,
                &task.options.inode,
                &records,
            ) {
                let path = crate::util::canonicalize_display(output).unwrap_or_default();
                let record = records.iter().rev().find(|r| r.output_path == path);
                let detail = format!(
                    "already read out of this image (playback/export) at {} (kept, not overwritten)",
                    output.display()
                );
                return keep(task, output, record, detail);
            }
        }
        match tsk::recover_inode_in(case_dir, &context, &task.options, false) {
            Ok(result) => {
                largest_so_far.fetch_max(result.size_bytes, std::sync::atomic::Ordering::SeqCst);
                for warning in &result.warnings {
                    eprintln!("warning: {}: {warning}", task.selector);
                }
                BatchOutcome {
                    selector: task.selector.clone(),
                    action: task.action,
                    status: "ok",
                    detail: format!(
                        "saved into {} as {}",
                        task.detail_folder,
                        result.output_path.display()
                    ),
                }
            }
            Err(error) => failed(task, error),
        }
    };
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let Some(task) = tasks.get(index) else {
                        break;
                    };
                    let outcome = run_one(task);
                    results
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push((task.slot, outcome));
                    let finished = done.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    // Throttled: one progress write a second, plus the last.
                    let mut last = last_report.lock().unwrap_or_else(|e| e.into_inner());
                    if finished == total || last.elapsed() >= std::time::Duration::from_secs(1) {
                        *last = std::time::Instant::now();
                        let _ =
                            case_db::report_job_progress(case_dir, job_id, Some(total), finished);
                    }
                }
            });
        }
    });
    for (slot, outcome) in results.into_inner().unwrap_or_else(|e| e.into_inner()) {
        slots[slot] = Some(outcome);
    }
}

/// The image-internal path `raw` (an `fls` path, `/` or `\` separated) as
/// a relative path under `artifacts/extracted` that keeps the folder tree
/// and the names (Korean folder names, extensions) but can never leave it:
/// empty, `.` and `..` components are dropped, roots / drive letters /
/// ADS colons cannot survive ([`clean_path_component`]).
pub(crate) fn clean_relative_path(raw: &str) -> std::path::PathBuf {
    let raw = raw.trim().trim_end_matches("(deleted)").trim();
    let mut path = std::path::PathBuf::new();
    for part in raw.split(['/', '\\']) {
        if let Some(clean) = clean_path_component(part) {
            path.push(clean);
        }
    }
    if path.as_os_str().is_empty() {
        std::path::PathBuf::from("unnamed.bin")
    } else {
        path
    }
}

/// One path component safe on Windows and Unix, or `None` for one that
/// names no folder (`""`, `.`, `..`). Characters Windows forbids in names
/// (`<>:"/\|?*`, control characters) become `_`, trailing dots / spaces
/// are trimmed (Windows drops them silently), and a reserved device name
/// (`CON`, `nul.txt`, `COM1`, …) gets a `_` prefix. Everything else —
/// Unicode letters, spaces, the extension — is kept.
pub(crate) fn clean_path_component(part: &str) -> Option<String> {
    let mapped: String = part
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
            {
                '_'
            } else {
                ch
            }
        })
        .collect();
    let trimmed = mapped.trim().trim_end_matches(['.', ' ']);
    if trimmed.is_empty() {
        return None;
    }
    let stem = trimmed.split('.').next().unwrap_or_default().trim_end();
    // A name shaped like our own in-progress files (`.x.ft4242.part…`)
    // would be swept as a stale `.part` by the next extraction run — give
    // it the same `_` prefix as a device name.
    Some(
        if is_reserved_device_name(stem) || crate::join::is_pid_part_name(trimmed, None) {
            format!("_{trimmed}")
        } else {
            trimmed.to_string()
        },
    )
}

/// A Windows reserved device name (the part before the first `.`):
/// `CON`, `PRN`, `AUX`, `NUL`, `CONIN$`, `CONOUT$`, `COM1`-`COM9`,
/// `LPT1`-`LPT9` and the superscript forms `COM¹`-`COM³` / `LPT¹`-`LPT³`
/// that Windows also maps to devices — ASCII case-insensitive.
pub(crate) fn is_reserved_device_name(stem: &str) -> bool {
    let upper = stem.to_ascii_uppercase();
    if matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return true;
    }
    let chars: Vec<char> = upper.chars().collect();
    chars.len() == 4
        && matches!(chars[..3], ['C', 'O', 'M'] | ['L', 'P', 'T'])
        && matches!(chars[3], '1'..='9' | '\u{b9}' | '\u{b2}' | '\u{b3}')
}

/// Merge review M1: who wrote an existing icat output — the image, partition
/// offset and inode of a `recover-inode` / `extract-inode` record in the
/// case's tsk audit lane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InodeOutputRecord {
    pub(crate) output_path: std::path::PathBuf,
    pub(crate) image_path: String,
    pub(crate) partition_offset: u64,
    pub(crate) inode: String,
    pub(crate) size_bytes: u64,
    /// The whole audit record.
    pub(crate) audit: serde_json::Value,
}

impl InodeOutputRecord {
    /// The volume it was read out of, when the record says.
    pub(crate) fn volume_key(&self) -> Option<&str> {
        self.audit["volume_key"].as_str()
    }

    /// `path` must hold the bytes that were read out and, when the image is
    /// not the very file they were read from, the bytes `image` gives now.
    pub(crate) fn require_content(
        &self,
        path: &Path,
        image_stamp: Option<&str>,
        image_present: bool,
        image: impl FnOnce() -> Result<String, String>,
    ) -> Result<(), String> {
        let digest = crate::media_receipt::review_digest(path)?;
        if self.audit["sha256"]
            .as_str()
            .is_some_and(|read| read != digest)
        {
            return Err(format!(
                "{}: changed since it was read out of the image (SHA-256 differs from the extraction record); move it away to read it again",
                path.display()
            ));
        }
        let same_image = image_stamp.is_some() && self.audit["image_stamp"].as_str() == image_stamp;
        if same_image || !image_present {
            return Ok(());
        }
        require_image_content(path, &digest, image)
    }
}

/// `path` (of this digest) must hold the bytes the image gives.
fn require_image_content(
    path: &Path,
    digest: &str,
    image: impl FnOnce() -> Result<String, String>,
) -> Result<(), String> {
    match image() {
        Ok(now) if now == digest => Ok(()),
        Ok(_) => Err(format!(
            "{}: differs from what the image holds for it; run confirm-read-outs to read it again",
            path.display()
        )),
        Err(err) => {
            eprintln!(
                "warning: {}: not compared with the image: {err}",
                path.display()
            );
            Ok(())
        }
    }
}

/// The recorded outputs as seen from `volume`: what was read out of it, under
/// any image path, counts as read out of `image`, and what was read out of
/// another card once saved at that path does not.
fn outputs_of_volume(case_dir: &Path, volume: &CardVolume, image: &str) -> Vec<InodeOutputRecord> {
    let mut records = inode_output_records(case_dir);
    for record in &mut records {
        if record.partition_offset != volume.offset {
            continue;
        }
        if volume.holds(&record.image_path, record.volume_key()) {
            record.image_path = image.to_owned();
        } else if record.image_path == image {
            record.image_path.clear();
        }
    }
    records
}

/// Every `recover-inode` / `extract-inode` output the case's
/// `evidence/logs/tsk-audit.jsonl` records (usable entries only — an
/// unreadable or forged lane proves nothing, so the batch then writes a
/// new name instead of skipping).
pub(crate) fn inode_output_records(case_dir: &Path) -> Vec<InodeOutputRecord> {
    let rows = audit::read_lane_rows(&case_dir.join("evidence/logs/tsk-audit.jsonl"))
        .map(|lane| lane.usable_values())
        .unwrap_or_default();
    rows.iter()
        .filter(|row| {
            matches!(
                row.get("event").and_then(|v| v.as_str()),
                Some(tsk::RECOVER_EVENT | tsk::EXTRACT_EVENT)
            )
        })
        .filter_map(|row| {
            Some(InodeOutputRecord {
                output_path: std::path::PathBuf::from(row.get("output_path")?.as_str()?),
                image_path: row.get("image_path")?.as_str()?.to_string(),
                partition_offset: row.get("partition_offset")?.as_u64()?,
                inode: row.get("inode")?.as_str()?.to_string(),
                size_bytes: row.get("size_bytes")?.as_u64()?,
                audit: row.clone(),
            })
        })
        .collect()
}

/// What recover-batch does with one item's output name (M1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OutputChoice {
    /// This exact source (image, partition, inode) already wrote this file
    /// (the audit record names it, same size): kept, reported `skipped`.
    Same(std::path::PathBuf),
    /// A free name to write to.
    Fresh(std::path::PathBuf),
}

/// `base` with `suffix` before its extension (`clip.mp4` + `__ino7` →
/// `clip__ino7.mp4`).
pub(crate) fn with_name_suffix(base: &Path, suffix: &str) -> std::path::PathBuf {
    let stem = base
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let name = match base.extension() {
        Some(ext) => format!("{stem}{suffix}.{}", ext.to_string_lossy()),
        None => format!("{stem}{suffix}"),
    };
    base.with_file_name(name)
}

/// Merge review M1: picks the output of one recover-batch item. An existing
/// file is skipped ONLY when the tsk audit proves it is this item's own
/// earlier output (same canonical output path, image, partition offset,
/// inode and size). Otherwise it belongs to a DIFFERENT source that maps
/// to the same name (case-insensitive host: `Clip.MP4` vs `clip.mp4`;
/// names equal after cleaning: `a:b.mp4` vs `a_b.mp4`, `clip.mp4.` vs
/// `clip.mp4`; another image / partition in a reused case), and this item
/// is written next to it as `<stem><alt_suffix>.<ext>` (then
/// `<stem><alt_suffix>_001.<ext>` …). Probing the same sequence on every
/// run keeps reruns idempotent — never a new copy per run, a 0-byte
/// source included (its record matches like any other).
pub(crate) fn choose_output_path(
    base: &Path,
    alt_suffix: &str,
    image_path: &str,
    partition_offset: u64,
    inode: &str,
    records: &[InodeOutputRecord],
) -> OutputChoice {
    choose_available_output(
        base,
        alt_suffix,
        |_| true,
        |candidate| proven_own_output(candidate, image_path, partition_offset, inode, records),
    )
    .unwrap_or_else(|_| {
        OutputChoice::Fresh(crate::util::unique_available_path(&with_name_suffix(
            base, alt_suffix,
        )))
    })
}

/// [`choose_output_path`] with the audit proof supplied by the caller
/// (`is_own(candidate)`: the tsk audit proves an existing regular file at
/// `candidate` is this source's output).
pub(crate) fn choose_available_output(
    base: &Path,
    alt_suffix: &str,
    available: impl Fn(&Path) -> bool,
    mut is_own: impl FnMut(&Path) -> bool,
) -> Result<OutputChoice, String> {
    let alt = with_name_suffix(base, alt_suffix);
    let candidates = [base.to_path_buf(), alt.clone()]
        .into_iter()
        .chain((1..1000).map(|n| with_name_suffix(&alt, &format!("_{n:03}"))));
    for candidate in candidates.into_iter().filter(|p| available(p)) {
        let meta = match std::fs::symlink_metadata(&candidate) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(OutputChoice::Fresh(candidate));
            }
            Err(_) => continue,
            Ok(meta) => meta,
        };
        if !meta.is_file() {
            continue;
        }
        if is_own(&candidate) {
            return Ok(OutputChoice::Same(candidate));
        }
    }
    Err(format!("no available output for {}", base.display()))
}

/// M1: the tsk audit proves the file at `path` is the output of this image,
/// partition offset and inode (same canonical output path, same size).
fn proven_own_output(
    path: &Path,
    image_path: &str,
    partition_offset: u64,
    inode: &str,
    records: &[InodeOutputRecord],
) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    let Ok(canonical) = crate::util::canonicalize_display(path) else {
        return false;
    };
    records
        .iter()
        .rev()
        .find(|record| record.output_path == canonical)
        .is_some_and(|record| {
            record.image_path == image_path
                && record.partition_offset == partition_offset
                && record.inode == inode
                && record.size_bytes == meta.len()
        })
}

/// [`inode_output_records`] keyed by canonical output path, for callers
/// that prove many files at once (the lazy listing).
pub(crate) fn inode_output_records_by_path(
    case_dir: &Path,
) -> std::collections::HashMap<std::path::PathBuf, Vec<InodeOutputRecord>> {
    let mut by_path: std::collections::HashMap<_, Vec<_>> = std::collections::HashMap::new();
    for record in inode_output_records(case_dir) {
        by_path
            .entry(record.output_path.clone())
            .or_default()
            .push(record);
    }
    by_path
}

/// The last read-out recorded for the file at `path`.
pub(crate) fn last_output_record<'a>(
    path: &Path,
    by_path: &'a std::collections::HashMap<std::path::PathBuf, Vec<InodeOutputRecord>>,
) -> Option<&'a InodeOutputRecord> {
    let canonical = crate::util::canonicalize_display(path).ok()?;
    by_path.get(&canonical)?.last()
}

/// Free space kept on the case volume while extracting (hunch: refuse
/// before filling the disk). The inspection's `fls -r -p` listing carries
/// no file sizes, so the batch cannot total them up front; before each
/// item it needs this floor plus the largest file written so far.
pub(crate) const EXTRACT_FREE_FLOOR_BYTES: u64 = 1024 * 1024 * 1024;

/// `Err` (a clear message) when `free` bytes cannot take the next item:
/// below [`EXTRACT_FREE_FLOOR_BYTES`] plus the largest output so far.
pub(crate) fn extraction_space_check(free: u64, largest_so_far: u64) -> Result<(), String> {
    let needed = EXTRACT_FREE_FLOOR_BYTES.saturating_add(largest_so_far);
    if free < needed {
        return Err(format!(
            "insufficient disk space for further extraction: {} free on the case volume, need at least {} (1 GB reserve + the largest file so far) — free space and rerun; finished files are kept and skipped",
            crate::diskspace::human_bytes(free),
            crate::diskspace::human_bytes(needed)
        ));
    }
    Ok(())
}

fn index_again(case_dir: &Path, stale: &crate::read_out::StaleImage) -> Result<(), String> {
    let options = TskInspectOptions {
        partition_offset: Some(stale.offset),
        timeout_secs: Some(tsk::scaled_inspect_timeout_secs(&stale.image)),
        ..TskInspectOptions::default()
    };
    if let Some(partial) = inspect_image_run(case_dir, &stale.image, options, stale.native)? {
        crate::util::print_result_warning(&partial);
    }
    index_image_files(case_dir)?;
    if stale.finds {
        scan_deleted(case_dir)?;
    }
    Ok(())
}

/// Compares every file read out of an image that is not confirmed to be its
/// record's with the image ([`crate::read_out::confirm`]).
/// With `reindex`, the images that changed since they were indexed are
/// inspected and indexed first.
pub fn confirm_read_outs(case_dir: &Path, ids: &[String], reindex: bool) -> Result<(), String> {
    ensure_case(case_dir)?;
    if reindex {
        for stale in crate::read_out::stale_images(case_dir) {
            // One that cannot be read leaves the others.
            if let Err(err) = index_again(case_dir, &stale) {
                crate::util::print_result_warning(&format!(
                    "{}: 다시 색인하지 못함 — {err}",
                    stale.image.display()
                ));
            }
        }
    }
    let job = case_db::start_job(case_dir, "confirm-read-outs", case_dir, None, "{}")?;
    let mut last = None::<std::time::Instant>;
    let mut progress = |done: usize, total: usize| {
        if done < total && last.is_some_and(|at| at.elapsed().as_secs() < 1) {
            return;
        }
        last = Some(std::time::Instant::now());
        let _ =
            case_db::report_job_progress(case_dir, &job.job_id, Some(total as u64), done as u64);
    };
    let done = crate::read_out::confirm(case_dir, ids, &mut progress).inspect_err(|err| {
        let _ = case_db::fail_job(case_dir, &job.job_id, err);
    })?;
    let count = done.confirmed.len() + done.read_again.len();
    case_db::complete_job(
        case_dir,
        &job.job_id,
        count as u64,
        "confirm-read-outs completed",
    )?;
    println!(
        "이미지와 견주어 확인: {}건, 이미지에서 다시 꺼냄: {}건, 확인 못 함: {}건",
        done.confirmed.len(),
        done.read_again.len(),
        done.left.len()
    );
    // One line for each reason.
    let mut reasons: Vec<(&str, Vec<&str>)> = Vec::new();
    for (id, why) in &done.left {
        match reasons.iter_mut().find(|(known, _)| known == why) {
            Some((_, ids)) => ids.push(id),
            None => reasons.push((why, vec![id])),
        }
    }
    for (why, ids) in reasons {
        let more = ids.len().saturating_sub(3);
        let more = if more > 0 {
            format!(" 외 {more}건")
        } else {
            String::new()
        };
        let ids = ids[..ids.len().min(3)].join(", ");
        crate::util::print_result_warning(&format!("{ids}{more}: 확인 못 함 — {why}"));
    }
    Ok(())
}

pub fn recover_batch(
    case_dir: &Path,
    image_file: &Path,
    selection_path: Option<&Path>,
    partition_offset: u64,
    deleted_videos: bool,
    allocated_videos: bool,
    timeout_secs: Option<u64>,
) -> Result<(), String> {
    // Some items are missing from the result: the workstation must show
    // that as a warning, never as a clean pass (exit code 5).
    if let Some(reason) = recover_batch_run(
        case_dir,
        image_file,
        selection_path,
        partition_offset,
        deleted_videos,
        allocated_videos,
        timeout_secs,
    )? {
        exit_partial(&reason);
    }
    Ok(())
}

/// Answers which items are missing.
pub(crate) fn recover_batch_run(
    case_dir: &Path,
    image_file: &Path,
    selection_path: Option<&Path>,
    partition_offset: u64,
    deleted_videos: bool,
    allocated_videos: bool,
    timeout_secs: Option<u64>,
) -> Result<Option<String>, String> {
    ensure_case(case_dir)?;
    crate::card_volume::require_inspected(case_dir, image_file, partition_offset)?;
    let volume = CardVolume::open(case_dir, image_file, partition_offset)?;
    let entries = volume.newest_listing(case_dir);
    let (selection, selection_label) = if allocated_videos {
        let entries_jsonl = entries.as_ref().map_err(String::clone)?;
        let items = allocated_video_selectors(entries_jsonl)?;
        if items.is_empty() {
            println!(
                "latest inspection {} lists no allocated video candidates",
                entries_jsonl.display()
            );
            return Ok(None);
        }
        println!("auto-selection (allocated): {}", entries_jsonl.display());
        (
            crate::selection::SelectionFile {
                case_id: None,
                items,
            },
            entries_jsonl.display().to_string(),
        )
    } else if deleted_videos {
        let entries_jsonl = entries.as_ref().map_err(String::clone)?;
        let items = deleted_video_selectors(entries_jsonl)?;
        if items.is_empty() {
            return Err(format!(
                "latest inspection {} lists no deleted video candidates",
                entries_jsonl.display()
            ));
        }
        println!("auto-selection: {}", entries_jsonl.display());
        (
            crate::selection::SelectionFile {
                case_id: None,
                items,
            },
            entries_jsonl.display().to_string(),
        )
    } else {
        let selection_path = selection_path.ok_or_else(|| {
            "recover-batch needs a selection file or --deleted-videos / --allocated-videos"
                .to_string()
        })?;
        let parsed = crate::selection::parse_selection_file(selection_path)?;
        crate::selection::enforce_case_binding(
            case_dir,
            parsed.case_id.as_deref(),
            selection_path,
            crate::selection::ImportKind::Selection,
        )?;
        (parsed, selection_path.display().to_string())
    };
    let mut normalized = selection.items.clone();
    for item in &mut normalized {
        item.selector = volume.inode(&item.selector)?.to_owned();
    }
    let extract_targets =
        crate::lazy_extract::extraction_plan(case_dir, &volume, &normalized, allocated_videos)?;
    let job = case_db::start_job(
        case_dir,
        "recover-batch",
        image_file,
        Some(selection.items.len() as u64),
        &format!(
            "{{\"items\":{},\"deleted_videos\":{deleted_videos},\"allocated_videos\":{allocated_videos}}}",
            selection.items.len()
        ),
    )?;

    let extracted_root = crate::lazy_extract::extracted_root(case_dir);
    let mut legacy_counts = std::collections::HashMap::new();
    for (item, target) in selection.items.iter().zip(&extract_targets) {
        if let (Some(_), Some(note)) = (target, item.notes.as_deref()) {
            *legacy_counts
                .entry(path_key(&legacy_extracted_relative_path(note)))
                .or_insert(0usize) += 1;
        }
    }
    // M1: the identity of every earlier output decides whether an existing
    // file is this item's.
    let image_identity = crate::util::canonicalize_display(image_file)
        .map(|path| path.to_string_lossy().to_string())
        .unwrap_or_default();
    let records = outputs_of_volume(case_dir, &volume, &image_identity);
    // Live-file sizes from the newest inspection (`fls -l`) size the
    // free-space reserve before the first copy has finished.
    let listed_sizes = entries
        .ok()
        .and_then(|entries| crate::lazy_extract::listed_sizes(&entries).ok())
        .unwrap_or_default();
    // L1: `.part` files a killed extraction left anywhere in the tree
    // (same pid / age rules as every other stale-part sweep).
    if extract_targets.iter().any(Option::is_some) {
        for (path, result) in crate::join::sweep_stale_parts_recursive(&extracted_root) {
            if let Err(err) = result {
                eprintln!("warning: {err} ({})", path.display());
            }
        }
    }
    // Plan every item first (skips are decided here), then run the icat
    // recoveries on a worker pool.
    let mut slots: Vec<Option<BatchOutcome>> = Vec::with_capacity(selection.items.len());
    let mut tasks: Vec<RecoverTask> = Vec::new();
    let mut claimed = std::collections::HashSet::new();
    for ((item, normalized), extract_target) in
        selection.items.iter().zip(normalized).zip(extract_targets)
    {
        let inode = normalized.selector;
        let item_is_extract = extract_target.is_some();
        let action = if item_is_extract {
            "extract"
        } else {
            "recover"
        };
        let skipped = |detail: String| {
            Some(BatchOutcome {
                selector: item.selector.clone(),
                action,
                status: "skipped",
                detail,
            })
        };
        let mut kept = None;
        let (base_path, recover_deleted, detail_folder, alt_suffix) = if let Some(rel) =
            &extract_target
        {
            let mut target = extracted_root.join(&rel.relative);
            // An older build's extraction under the legacy name is reused
            // only when it is unambiguous AND the audit proves it is this
            // item's own output (M1).
            if !rel.reserved
                && !rel.existing
                && let Some(legacy) =
                    legacy_extracted_file(&extracted_root, item.notes.as_deref(), &legacy_counts)
                && proven_own_output(&legacy, &image_identity, partition_offset, &inode, &records)
            {
                kept = Some(format!(
                    "already extracted from this image, partition and inode at {} (legacy name, kept)",
                    legacy.display()
                ));
                target = legacy;
            }
            (
                target,
                false,
                "artifacts/extracted",
                format!("__ino{}", crate::util::sanitize_filename(&inode)),
            )
        } else {
            let filename = item
                .notes
                .as_deref()
                .and_then(|p| Path::new(p).file_name())
                .and_then(|n| n.to_str())
                .unwrap_or("");
            let clean_name = filename.trim_end_matches("(deleted)").trim();
            // The original name (extension kept) after the inode, so two
            // deleted files with one name never collide.
            let leaf = match clean_path_component(clean_name) {
                None => format!("inode_{}.bin", crate::util::sanitize_filename(&inode)),
                Some(name) => format!("{}_{name}", crate::util::sanitize_filename(&inode)),
            };
            // PR #6 merge: the documented recovery folder
            // (docs/FILESYSTEM_RECOVERY.md) — packaged with the case
            // (package.rs) and swept for stale `.part` files (media.rs).
            let target = case_dir.join("artifacts/recovered/filesystem").join(leaf);
            (
                target,
                true,
                "artifacts/recovered/filesystem",
                // M1: the same inode number on another partition.
                format!("__off{partition_offset}"),
            )
        };

        // Never overwrite (recover_inode refuses an existing output): an
        // existing file is kept and this item reported `skipped` only when
        // the audit proves it is this item's own earlier output; a file of
        // another source under the same (cleaned / case-folded) name makes
        // this item take a distinct name (M1).
        let choice = if let Some(plan) = extract_target {
            if plan.existing || kept.is_some() {
                OutputChoice::Same(base_path)
            } else {
                OutputChoice::Fresh(base_path)
            }
        } else {
            choose_output_path(
                &base_path,
                &alt_suffix,
                &image_identity,
                partition_offset,
                &inode,
                &records,
            )
        };
        let output_path = match choice {
            OutputChoice::Same(existing) => {
                kept.get_or_insert_with(|| {
                    format!(
                        "already {} from this image, partition and inode at {} (kept, not overwritten)",
                        if item_is_extract {
                            "extracted"
                        } else {
                            "recovered"
                        },
                        existing.display()
                    )
                });
                existing
            }
            OutputChoice::Fresh(path) => path,
        };
        // The outputs are written in parallel, so nothing exists yet to tell
        // two items of this batch apart: an output already claimed here is
        // the same inode listed twice.
        if !claimed.insert(path_key(&output_path)) {
            slots.push(skipped(format!(
                "another item of this selection already writes {} (the same inode listed twice)",
                output_path.display()
            )));
            continue;
        }

        tasks.push(RecoverTask {
            slot: slots.len(),
            selector: item.selector.clone(),
            action,
            detail_folder,
            kept,
            size_hint: listed_sizes.get(&inode).copied(),
            options: TskRecoverOptions {
                partition_offset,
                inode,
                output_path: Some(output_path),
                recover_deleted,
                include_slack: false,
                skip_sparse_holes: true,
                icat_bin: "icat".to_string(),
                timeout_secs,
                extract: item_is_extract,
            },
        });
        slots.push(None);
    }
    run_recover_tasks(
        case_dir,
        image_file,
        &image_identity,
        &volume,
        &job.job_id,
        &tasks,
        &mut slots,
    );
    let outcomes: Vec<BatchOutcome> = slots.into_iter().flatten().collect();

    let ok = outcomes.iter().filter(|o| o.status == "ok").count();
    let failed = outcomes.iter().filter(|o| o.status == "failed").count();
    let skipped = outcomes.iter().filter(|o| o.status == "skipped").count();
    let line = format!(
        "{{\"schema_version\":1,\"event\":\"recover-batch\",\"logged_unix\":{},\"selection_path\":\"{}\",\"requested\":{},\"ok\":{},\"failed\":{},\"skipped\":{},\"results\":{}}}",
        crate::util::now_unix()?,
        json_escape(&selection_label),
        outcomes.len(),
        ok,
        failed,
        skipped,
        outcomes_json(&outcomes),
    );
    audit::append_chained_jsonl(&case_dir.join("artifacts/logs/batch-log.jsonl"), &line)?;
    // All-items-failed batches must fail the job row, not record success.
    if ok == 0 && failed > 0 && failed == outcomes.len() {
        let _ = case_db::fail_job(
            case_dir,
            &job.job_id,
            &format!("all {failed} item(s) failed"),
        );
        return Err(format!(
            "recover batch failed: {failed} of {} item(s) failed",
            outcomes.len()
        ));
    }
    case_db::complete_job(
        case_dir,
        &job.job_id,
        outcomes.len() as u64,
        "recover-batch completed",
    )?;

    println!("recover batch complete");
    println!("requested: {}", outcomes.len());
    println!("ok: {ok}");
    println!("failed: {failed}");
    println!("skipped: {skipped}");
    for outcome in &outcomes {
        println!(
            "  [{}] {}: {}",
            outcome.status, outcome.selector, outcome.detail
        );
    }
    crate::read_out::settle(case_dir, false);
    // L2: one machine-readable summary line after the per-item lines (a long
    // run's head may be cut from the output the server retains).
    println!(
        "recover batch result: requested={} ok={ok} failed={failed} skipped={skipped}",
        outcomes.len()
    );
    Ok((failed > 0).then(|| {
        format!(
            "{failed} of {} item(s) failed — see artifacts/logs/batch-log.jsonl",
            outcomes.len()
        )
    }))
}

#[cfg(test)]
mod extract_tests {
    use super::*;
    use crate::lazy_extract::plan_extract_targets;
    use crate::selection::SelectionItem;
    use std::path::PathBuf;

    fn item(inode: &str, path: &str) -> SelectionItem {
        SelectionItem {
            selector: inode.to_string(),
            kind: Some("filesystem".to_string()),
            action: Some("extract".to_string()),
            format: None,
            time_seconds: None,
            notes: Some(path.to_string()),
        }
    }

    fn rel(path: &Option<PathBuf>) -> String {
        path.as_ref().unwrap().to_string_lossy().replace('\\', "/")
    }

    #[test]
    fn extracted_paths_keep_card_names_and_extensions() {
        let targets = plan_extract_targets(
            &[
                item("12550151", "INF/20261017_170617_INF_1.avi"),
                item("4103", "/주차/20260913_153310_PARK.MP4"),
                item("77", "EVENT/clip:1.mp4 (deleted)"),
            ],
            true,
        );
        assert_eq!(rel(&targets[0]), "INF/20261017_170617_INF_1.avi");
        assert_eq!(rel(&targets[1]), "주차/20260913_153310_PARK.MP4");
        assert_eq!(rel(&targets[2]), "EVENT/clip_1.mp4");
    }

    #[test]
    fn colliding_names_never_share_an_output() {
        // Old mapping: both became `___/a_avi` and the second was skipped as
        // "already exists" — a live video silently missing from the review.
        let targets = plan_extract_targets(
            &[
                item("10", "상시/a.avi"),
                item("11", "상시/A.AVI"),
                item("12", "x/b?.avi"),
                item("13", "x/b*.avi"),
                item("14", "x/c.avi"),
            ],
            true,
        );
        let names: Vec<String> = targets.iter().map(rel).collect();
        assert_eq!(names[0], "상시/a~10.avi");
        assert_eq!(names[1], "상시/A~11.AVI");
        assert_eq!(names[2], "x/b_~12.avi");
        assert_eq!(names[3], "x/b_~13.avi");
        assert_eq!(names[4], "x/c.avi");
        let unique: std::collections::HashSet<String> =
            names.iter().map(|name| name.to_lowercase()).collect();
        assert_eq!(unique.len(), names.len());
    }

    #[test]
    fn recover_items_get_no_extract_target() {
        let mut recover = item("5", "EVENT/x.avi");
        recover.action = Some("recover".to_string());
        let targets = plan_extract_targets(&[recover, item("6", "EVENT/y.avi")], false);
        assert!(targets[0].is_none());
        assert_eq!(rel(&targets[1]), "EVENT/y.avi");
    }

    #[test]
    fn worker_count_follows_storage_and_override() {
        // SSD: scale with cores, capped at 8.
        assert_eq!(workers_for(None, Some(true), 32, 1000), 8);
        assert_eq!(workers_for(None, Some(true), 4, 1000), 4);
        // Spinning or unknown disk: two streams.
        assert_eq!(workers_for(None, Some(false), 32, 1000), 2);
        assert_eq!(workers_for(None, None, 32, 1000), 2);
        // Override wins; 0 is ignored; never more workers than items.
        assert_eq!(workers_for(Some(5), None, 32, 1000), 5);
        assert_eq!(workers_for(Some(0), None, 32, 1000), 2);
        assert_eq!(workers_for(Some(99), None, 32, 1000), 32);
        assert_eq!(workers_for(None, Some(true), 32, 3), 3);
        assert_eq!(workers_for(None, None, 32, 0), 1);
    }

    #[test]
    fn legacy_extraction_is_reused_only_when_unambiguous() {
        let root = std::env::temp_dir().join(format!("ft-legacy-extract-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("EVENT")).unwrap();
        std::fs::write(root.join("EVENT/clip_avi"), b"RIFF....AVI ").unwrap();
        let key = path_key(&legacy_extracted_relative_path("EVENT/clip.avi"));
        let mut counts = std::collections::HashMap::new();
        counts.insert(key.clone(), 1usize);
        assert_eq!(
            legacy_extracted_file(&root, Some("EVENT/clip.avi"), &counts),
            Some(root.join("EVENT/clip_avi"))
        );
        counts.insert(key, 2);
        assert_eq!(
            legacy_extracted_file(&root, Some("EVENT/clip.avi"), &counts),
            None
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
