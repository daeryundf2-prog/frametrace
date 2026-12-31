use crate::case_db::{self, IndexedVideoRow};
use crate::checkpoint::{self, ResumeMode, RunCheckpoint};
use crate::detector;
use crate::ffprobe;
use crate::model::{ProbeSummary, ScanOptions, ScanResult, VideoRecord};
use crate::sha256;
use crate::util::{
    canonicalize_display, json_escape, now_unix, path_to_file_url, read_to_string, unique_path,
    write_text_atomic,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

mod candidates;
mod index_merge;
mod index_rows;
mod json_line;
#[cfg(test)]
mod tests;

pub(crate) use candidates::observed_file;
use candidates::*;
use index_merge::*;
pub(crate) use index_merge::{letter_case_warning, respelled_warning, source_key, stored_spelling};
pub(crate) use index_rows::index_values;
pub use index_rows::{IndexRow, IndexRows, read_index_rows};
pub(crate) use json_line::tsv_escape;
use json_line::*;
pub use json_line::{json_record_lines, set_json_field, try_set_json_field};

const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "mov", "m4v", "avi", "mkv", "wmv", "asf", "mpg", "mpeg", "mts", "m2ts", "ts", "3gp",
    "webm", "flv", "dav", "dav_", "nov", "ave", "g64", "g64x", "glv", "blk", "264", "265", "h264",
    "h265", "hevc",
];

/// Called with `(processed, total)` file counts; `None` disables mid-run
/// progress reporting (tests and headless callers). `total` is only known
/// after candidate collection, so it rides along on every tick.
pub type ScanProgress<'a> = dyn Fn(u64, u64) + Send + Sync + 'a;

pub fn scan_folder(
    case_dir: &Path,
    source_dir: &Path,
    options: &ScanOptions,
    resume: ResumeMode,
    progress: Option<&ScanProgress<'_>>,
) -> Result<ScanResult, String> {
    let source_dir = canonicalize_display(source_dir)
        .map_err(|err| format!("failed to canonicalize source: {err}"))?;
    let excluded_dirs = excluded_case_dirs(case_dir, &source_dir)?;
    let collection = collect_video_candidates(&source_dir, options.max_depth, &excluded_dirs)?;
    // An interrupted run checkpoints one record line per processed file
    // under db/scan-progress.jsonl; when the input fingerprint (source +
    // options + candidate list) still matches, those records are replayed
    // verbatim instead of re-hashing and re-probing gigabytes of evidence.
    let mut checkpoint = RunCheckpoint::begin(
        &case_dir.join("db/scan-progress.jsonl"),
        "scan-folder",
        &scan_fingerprint(&source_dir, options, &collection.files),
        resume,
    )?;
    let mut resumed_records = load_checkpoint_records(&checkpoint)?;
    let mut id_registry = load_existing_video_ids(case_dir)?;
    // Incremental mode: the existing index is the skip oracle. A record is
    // reused verbatim (never re-hashed or re-probed) when its stored
    // size+mtime still match the file on disk; merge_existing_with_scan then
    // carries the untouched record forward and marks missing paths stale.
    //
    // The existing index is also loaded outside incremental mode: per-file
    // facts a pass does not compute itself (a SHA-256 when run without
    // --hash, ffprobe metadata when run with --no-ffprobe) are carried from
    // the indexed record whose size+mtime still match, so a lighter rescan
    // never downgrades a hashed record to `hash_status=skipped` (see
    // `carried_facts`).
    let existing_records = load_existing_record_lines(case_dir)?;
    let respelled = respelled_records(&existing_records);
    let respelled_note = respelled_warning(
        existing_records
            .iter()
            .map(|line| (line.key(), line.id.clone())),
    );
    let mut existing_index: HashMap<String, IndexedRecordLine> = existing_records
        .into_iter()
        .map(|line| (line.key(), line))
        .collect();
    // A prior checkpoint discarded for different inputs (e.g. a cancelled
    // `--incremental --hash` enrichment followed by a lighter phase-1 scan)
    // still holds hashes/probes computed moments ago; salvage them per file
    // instead of re-hashing gigabytes of evidence.
    let salvaged_records = salvage_checkpoint_records(&checkpoint);
    let total_files = collection.files.len() as u64;
    let mut records = Vec::with_capacity(collection.files.len());
    let mut unchanged_files = 0usize;
    let mut resumed_from_checkpoint = 0usize;
    let mut processed_files = 0u64;
    let mut total_bytes = 0u64;
    let mut warnings = collection.warnings;
    warnings.extend(respelled_note);
    let mut read_again = 0usize;
    let mut lossy_display_owner: HashMap<String, String> = HashMap::new();
    if checkpoint.reset_stale() {
        warnings.push(
            "previous scan checkpoint was recorded for different inputs; started fresh".to_string(),
        );
    }

    for path in collection.files {
        processed_files += 1;
        // Report every 64 files (and once at the start) — frequent enough
        // for a live progress bar, rare enough to keep SQLite writes off
        // the hot path on 10k-file scans.
        if let Some(report) = progress
            && (processed_files % 64 == 1 || processed_files == total_files)
        {
            report(processed_files, total_files);
        }
        // One unreadable file (bad sector, permission, vanished) must not
        // abort the whole scan and leave no index: record it and move on.
        let metadata = match fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(err) => {
                // An already-indexed file whose metadata cannot be read is
                // still present: merge_existing_with_scan carries its record
                // forward unchanged rather than marking it stale.
                let key = source_key(&path);
                if id_registry.ids_by_source.contains_key(&key) {
                    warnings.push(format!(
                        "metadata-error: {} ({err}); existing index record carried forward unchanged",
                        path.display()
                    ));
                } else {
                    warnings.push(format!(
                        "skipped unreadable file {} (metadata error: {err}); not indexed",
                        path.display()
                    ));
                }
                continue;
            }
        };
        total_bytes = total_bytes.saturating_add(metadata.len());
        let modified_unix = modified_unix(&metadata);
        let modified_nanos = metadata
            .modified()
            .ok()
            .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.subsec_nanos());
        let source_key = source_key(&path);
        // E1: distinct non-Unicode names that render identically keep
        // distinct ids and records, but the examiner is told their
        // displayed paths are ambiguous.
        if path.to_str().is_none() {
            let display = path.to_string_lossy().to_string();
            match lossy_display_owner.get(&display) {
                Some(first) if first != &source_key => warnings.push(format!(
                    "non-unicode-name-collision: {display} names more than one file (raw names differ); each keeps its own id, and source_path_raw_hex in db/videos.jsonl records the exact name"
                )),
                Some(_) => {}
                None => {
                    lossy_display_owner.insert(display, source_key.clone());
                }
            }
        }
        // An older version stored this path under several ids. Take the one
        // whose recording is there now, or leave them all as they are.
        let same_path = respelled.get(&source_key).map(Vec::as_slice);
        if same_path.is_some() || id_registry.undecided.contains(&source_key) {
            let same_path = same_path.unwrap_or_default();
            let Some(line) = matching_record(same_path, &path, &metadata) else {
                warnings.push(undecided_warning(&path, same_path));
                continue;
            };
            id_registry
                .ids_by_source
                .insert(source_key.clone(), line.id.clone());
            existing_index.insert(source_key.clone(), line.clone());
        }
        // The stores keep the spelling of each, by which they tell them apart.
        let recorded_path = match same_path {
            Some(_) => existing_index[&source_key].record.source_path.clone(),
            None => path.clone(),
        };
        // Before any byte is read, so a file replaced while it is read does
        // not match what the checkpoint says of it.
        let observed = observed_file(&path);
        let still_describes = |saved: &CheckpointRecord| {
            saved.describes(observed.as_deref())
                && same_file_state(&saved.record, metadata.len(), modified_unix, modified_nanos)
        };
        // A merge may have claimed the checkpoint's provisional id. Allocate
        // in scan order from the live registry. If the path itself was
        // indexed in the meantime, use the normal replacement checks below.
        if let Some(saved) = resumed_records.remove(&source_key) {
            if !still_describes(&saved) {
                read_again += 1;
            } else if existing_index.get(&source_key).is_none_or(|line| {
                line.id == saved.record.id && same_observation(&line.record, &saved.record)
            }) {
                let mut existing = saved.record;
                existing.id = id_registry.id_for(&path);
                existing.source_path = recorded_path;
                resumed_from_checkpoint += 1;
                records.push(existing);
                continue;
            }
        }
        let salvaged = salvaged_records
            .get(&source_key)
            .filter(|saved| still_describes(saved))
            .map(|saved| &saved.record);
        // E2: a record marked stale (e.g. its drive was unplugged during an
        // earlier rescan) still donates its facts once the file is back
        // with the same size+mtime — the stale marker says "was absent",
        // not "these bytes are different". Dropping the filter that
        // excluded flagged lines keeps a lighter rescan from turning the
        // recorded SHA-256 into `hash_status=skipped`. (record_is_unchanged
        // still refuses to skip a flagged record, so the marker clears.)
        let indexed = existing_index
            .get(&source_key)
            .map(|line| &line.record)
            .filter(|record| {
                same_file_state(record, metadata.len(), modified_unix, modified_nanos)
            });
        if options.incremental
            && let Some(existing) = existing_index.get(&source_key)
            && record_is_unchanged(
                existing,
                metadata.len(),
                modified_unix,
                modified_nanos,
                options,
            )
            && !salvaged.is_some_and(|donor| adds_facts(donor, &existing.record))
            // Indexed by a version that read the header alone.
            && !lacks_cut_off(&existing.record.probe, &path)
        {
            unchanged_files += 1;
            continue;
        }
        let carried = carried_facts(salvaged, indexed, options);
        let extension = path
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let relative_path = path
            .strip_prefix(&source_dir)
            .unwrap_or(&path)
            .to_string_lossy()
            .to_string();

        let prior = existing_index.get(&source_key).map(|line| &line.record);
        let prior_hash = prior.and_then(|r| r.sha256.as_deref());
        let (sha256, hash_status) = if let Some(donor) = carried.hash {
            (donor.sha256.clone(), donor.hash_status.clone())
        } else if options.hash_files
            || (prior_hash.is_some() && prior.is_some_and(|r| r.size_bytes == metadata.len()))
        {
            let (sha256, status, warning) = hash_with_restat(&path, &metadata);
            if let Some(warning) = warning {
                warnings.push(warning);
            }
            (sha256, status.to_string())
        } else {
            (None, "skipped".to_string())
        };

        // A failed read supplies no new identity. Retain the last successful
        // observation (including its old timestamp) so a retry compares to it.
        if let Some(old) = prior.filter(|r| r.sha256.is_some() && r.size_bytes == metadata.len())
            && sha256.is_none()
        {
            warnings.push(format!(
                "{}: unable to verify bytes, retaining previous observation {}",
                path.display(),
                old.id
            ));
            records.push(old.clone());
            continue;
        }
        // A new digest cannot establish equality with an unhashed old
        // observation. Compare only precision present in the old index.
        let uncertain = prior.is_some_and(|old| {
            old.sha256.is_none()
                && old.modified_unix.is_some()
                && (old.modified_unix != modified_unix
                    || (old.modified_nanos.is_some() && old.modified_nanos != modified_nanos))
        });
        let changed = uncertain
            || prior.is_some_and(|r| r.size_bytes != metadata.len())
            || prior_hash
                .zip(sha256.as_deref())
                .is_some_and(|(old, new)| !old.eq_ignore_ascii_case(new));
        // Old indexes only stored seconds. Use the precision available to
        // retain probe metadata, without treating it as a precise hash stamp.
        let prior_probe = prior.filter(|r| {
            !options.use_ffprobe
                && modified_unix.is_some()
                && r.modified_unix == modified_unix
                && (r.modified_nanos.is_none() || r.modified_nanos == modified_nanos)
        });
        if changed && let Some(same_path) = same_path {
            warnings.push(undecided_warning(&path, same_path));
            continue;
        }
        if changed {
            let old_id = id_registry
                .ids_by_source
                .remove(&source_key)
                .unwrap_or_default();
            warnings.push(format!(
                "{}: {}; keeping annotations on {old_id}, assigning a new id",
                path.display(),
                if uncertain {
                    "unverified file identity after timestamp change"
                } else {
                    "file content changed"
                }
            ));
        }
        let probe = if let Some(donor) = carried.probe.or(prior_probe).filter(|_| !changed) {
            let mut probe = donor.probe.clone();
            if probe.ok && probe.cut_off.is_none() {
                probe.cut_off = crate::cut_off::find(&path);
            }
            probe
        } else if options.use_ffprobe {
            ffprobe::probe(&path)
        } else {
            ProbeSummary::skipped()
        };

        let confidence = classify_confidence(&extension, &probe);
        let source_profile = detector::detect_source_profile(
            &relative_path,
            &extension,
            probe.format_name.as_deref(),
        );
        let id = id_registry.id_for(&path);
        let record = VideoRecord {
            id,
            source_path: recorded_path,
            relative_path,
            extension,
            size_bytes: metadata.len(),
            modified_unix,
            modified_nanos,
            sha256,
            hash_status,
            probe,
            confidence,
            source_profile,
        };
        // Checkpoint BEFORE the record goes into the in-memory list: a
        // crash after this line replays the record, a crash before it
        // simply reprocesses the file.
        checkpoint.append_line(&CheckpointRecord::line(&record, observed.as_deref())?)?;
        records.push(record);
    }
    let mut ids_by_path: HashMap<String, String> = existing_index
        .into_iter()
        .map(|(key, line)| (key, line.id))
        .collect();
    ids_by_path.extend(
        records
            .iter()
            .map(|record| (source_key(&record.source_path), record.id.clone())),
    );
    warnings.extend(letter_case_warning(ids_by_path.into_iter().collect()));
    if read_again > 0 {
        warnings.push(format!(
            "{read_again} file(s) of the interrupted scan were read again: changed since, or recorded by a version that did not keep enough to tell"
        ));
    }

    let result = ScanResult {
        source_path: source_dir,
        scanned_unix: now_unix()?,
        video_count: records.len(),
        total_bytes,
        unchanged_files,
        resumed_from_checkpoint,
        warnings,
        options: options.clone(),
        records,
    };

    write_scan_outputs(case_dir, &result)?;
    if resumed_from_checkpoint > 0 {
        let line = format!(
            "{{\"schema_version\":1,\"event\":\"scan-resume\",\"run_id\":\"{}\",\"source_path\":\"{}\",\"resumed_records\":{}}}",
            json_escape(checkpoint.run_id()),
            json_escape(&result.source_path.to_string_lossy()),
            resumed_from_checkpoint
        );
        crate::audit::append_chained_jsonl(&case_dir.join("evidence/logs/scan-log.jsonl"), &line)?;
    }
    checkpoint.finish()?;
    Ok(result)
}

/// One file known from a filesystem listing; it need not exist on disk yet.
pub struct ListedVideo {
    pub origin: serde_json::Value,
    pub path: PathBuf,
    pub relative_path: String,
    pub size_bytes: u64,
}

/// Indexes files known from a filesystem listing — the live videos of an
/// image, read out of it only when needed ([`crate::lazy_extract`]). Same
/// outputs and id rules as [`scan_folder`], but no file is opened, hashed
/// or probed. A file already read out keeps its indexed record (hash,
/// probe) while its size still matches the listing.
pub fn index_listed_videos(
    case_dir: &Path,
    source_dir: &Path,
    listed: &[ListedVideo],
) -> Result<ScanResult, String> {
    let mut id_registry = load_existing_video_ids(case_dir)?;
    let existing_records = load_existing_record_lines(case_dir)?;
    let respelled = respelled_records(&existing_records);
    let mut warnings = Vec::from_iter(respelled_warning(
        existing_records
            .iter()
            .map(|line| (line.key(), line.id.clone())),
    ));
    let existing: HashMap<String, VideoRecord> = existing_records
        .into_iter()
        .map(|line| (line.key(), line.record))
        .collect();
    let mut records = Vec::with_capacity(listed.len());
    let mut total_bytes = 0u64;
    for file in listed {
        total_bytes = total_bytes.saturating_add(file.size_bytes);
        // A listing has neither hash nor time to tell the records apart by.
        let key = source_key(&file.path);
        if respelled.contains_key(&key) || id_registry.undecided.contains(&key) {
            let same_path = respelled.get(&key).map(Vec::as_slice).unwrap_or_default();
            warnings.push(undecided_warning(&file.path, same_path));
            continue;
        }
        let card_path = file.origin["card_path"]
            .as_str()
            .filter(|p| !p.is_empty())
            .unwrap_or(&file.relative_path);
        if let Some(record) = existing.get(&source_key(&file.path))
            && record.size_bytes == file.size_bytes
            && file.path.is_file()
        {
            let mut record = record.clone();
            record.source_profile = detector::detect_source_profile(
                card_path,
                &record.extension,
                record.probe.format_name.as_deref(),
            );
            records.push(record);
            continue;
        }
        if existing.get(&source_key(&file.path)).is_some_and(|old| {
            old.size_bytes != 0 && file.size_bytes != 0 && old.size_bytes != file.size_bytes
        }) {
            id_registry.ids_by_source.remove(&source_key(&file.path));
        }
        let extension = file
            .path
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let probe = ProbeSummary::skipped();
        let confidence = classify_confidence(&extension, &probe);
        let source_profile = detector::detect_source_profile(card_path, &extension, None);
        records.push(VideoRecord {
            id: id_registry.id_for(&file.path),
            source_path: file.path.clone(),
            relative_path: file.relative_path.clone(),
            extension,
            size_bytes: file.size_bytes,
            modified_unix: None,
            modified_nanos: None,
            sha256: None,
            hash_status: "skipped".to_string(),
            probe,
            confidence,
            source_profile,
        });
    }
    let result = ScanResult {
        source_path: source_dir.to_path_buf(),
        scanned_unix: now_unix()?,
        video_count: records.len(),
        total_bytes,
        unchanged_files: 0,
        resumed_from_checkpoint: 0,
        warnings,
        options: ScanOptions {
            hash_files: false,
            use_ffprobe: false,
            ..ScanOptions::default()
        },
        records,
    };
    publish_scan(case_dir, &result, listed)?;
    Ok(result)
}

fn write_scan_outputs(case_dir: &Path, result: &ScanResult) -> Result<(), String> {
    publish_scan(case_dir, result, &[])
}

fn publish_scan(
    case_dir: &Path,
    result: &ScanResult,
    listed: &[ListedVideo],
) -> Result<(), String> {
    let run_path = case_dir
        .join("db/scan_runs")
        .join(format!("scan_{}.json", result.scanned_unix));
    let run_path = unique_path(&run_path);
    write_text_atomic(&run_path, &result.to_json())
        .map_err(|err| format!("failed to write scan run snapshot: {err}"))?;

    let mut merged_records = merge_existing_with_scan(case_dir, result)?;
    if !listed.is_empty() {
        let origins: HashMap<_, _> = listed
            .iter()
            .map(|file| (source_key(&file.path), &file.origin))
            .collect();
        let scanned: HashSet<_> = result.records.iter().map(|r| r.id.as_str()).collect();
        for line in &mut merged_records {
            if scanned.contains(line.id.as_str())
                && let Some(origin) = origins.get(&line.key())
            {
                line.json_line =
                    try_set_json_field(&line.json_line, "listed_source", &origin.to_string())?;
            }
        }
    }
    let index_json = scan_index_json(result, &merged_records);
    write_text_atomic(&case_dir.join("db/video_index.json"), &index_json)
        .map_err(|err| format!("failed to write video index: {err}"))?;

    let mut jsonl = String::new();
    let mut paths_tsv = String::from(
        "id\tsource_path\trelative_path\textension\tsize_bytes\tsha256\tvendor\tparser\tparser_confidence\n",
    );
    for record in &merged_records {
        jsonl.push_str(&record.json_line);
        jsonl.push('\n');
        paths_tsv.push_str(&record.to_tsv_row());
    }
    write_text_atomic(&case_dir.join("db/videos.jsonl"), &jsonl)
        .map_err(|err| format!("failed to write video jsonl: {err}"))?;
    write_text_atomic(&case_dir.join("db/video_paths.tsv"), &paths_tsv)
        .map_err(|err| format!("failed to write video path index: {err}"))?;

    let db_records = merged_records
        .iter()
        .map(IndexedRecordLine::to_db_row)
        .collect::<Vec<_>>();
    case_db::write_scan_index(case_dir, result, &db_records)?;
    Ok(())
}
