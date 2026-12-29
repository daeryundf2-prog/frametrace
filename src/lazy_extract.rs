//! Live (allocated) files of a filesystem inspection, read out of the
//! image only when they are needed.
//!
//! The E01 pipeline lists the card with fls and indexes every live video
//! under the path its extraction gets (`artifacts/extracted/<card path>`)
//! without copying anything, so the viewer opens as soon as the listing is
//! done. The first time a clip is played, exported or validated,
//! [`ensure_materialized`] copies just that inode out with icat — the same
//! audited, hashed recovery a bulk extraction runs.

use crate::selection::SelectionItem;
use crate::tsk::{self, TskRecoverOptions};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

/// `<case>/artifacts/extracted`, spelled with native separators so record
/// paths built on it compare equal to scanned ones.
pub fn extracted_root(case_dir: &Path) -> PathBuf {
    case_dir.join("artifacts").join("extracted")
}

/// Relative path under `artifacts/extracted` for an allocated file's
/// filesystem path: the card's folder and file names as they are (Korean,
/// spaces, the extension), with only Windows-illegal characters replaced
/// and device names / names shaped like our `.part` files prefixed
/// ([`crate::cli::handlers::forensic::clean_relative_path`]).
pub(crate) fn extracted_relative_path(raw: &str) -> PathBuf {
    crate::cli::handlers::forensic::clean_relative_path(raw)
}

/// The pre-fix spelling ([`crate::util::sanitize_filename`] per component:
/// `clip.avi` → `clip_avi`, Korean → `_`). Only used to recognise files an
/// older build already extracted into an existing case.
pub(crate) fn legacy_extracted_relative_path(raw: &str) -> PathBuf {
    relative_path_with(raw, crate::util::sanitize_filename)
}

fn relative_path_with(raw: &str, clean_part: fn(&str) -> String) -> PathBuf {
    let raw = raw.trim().trim_end_matches("(deleted)").trim();
    let norm = raw.replace('\\', "/");
    let mut path = PathBuf::new();
    for part in norm.trim_start_matches('/').split('/') {
        let clean = clean_part(part);
        if !clean.is_empty() && clean != "." && clean != ".." {
            path.push(clean);
        }
    }
    if path.as_os_str().is_empty() {
        PathBuf::from("unnamed.bin")
    } else {
        path
    }
}

/// Case- and separator-insensitive key: Windows (and the FAT/exFAT card
/// itself) treat `A.AVI` and `a.avi` as one file, and a case-relative
/// `artifacts/…` path joined onto a native case folder mixes separators.
pub(crate) fn path_key(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/").to_lowercase()
}

/// `dir/name.ext` → `dir/name~<tag>.ext`.
fn with_name_tag(path: &Path, tag: &str) -> PathBuf {
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_string())
        .unwrap_or_default();
    let name = match path.extension() {
        Some(ext) => format!("{stem}~{tag}.{}", ext.to_string_lossy()),
        None => format!("{stem}~{tag}"),
    };
    path.with_file_name(name)
}

/// One extraction target per selection item (`None` for a recover item),
/// guaranteed distinct: two inodes whose names map to the same path (names
/// differing only in a replaced character or in case) get an `~<inode>`
/// tag instead of the second one being skipped as "already exists" — that
/// skip silently dropped a live video from the review.
pub(crate) fn plan_extract_targets(
    selection: &[SelectionItem],
    is_extract: bool,
) -> Vec<Option<PathBuf>> {
    let base: Vec<Option<PathBuf>> = selection
        .iter()
        .map(|item| {
            (is_extract || item.action.as_deref() == Some("extract")).then(|| {
                let inode = item.selector.trim();
                extracted_relative_path(item.notes.as_deref().unwrap_or(inode))
            })
        })
        .collect();
    let mut counts = HashMap::new();
    for path in base.iter().flatten() {
        *counts.entry(path_key(path)).or_insert(0usize) += 1;
    }
    let mut used = HashSet::new();
    base.into_iter()
        .zip(selection)
        .map(|(path, item)| {
            let path = path?;
            let mut target = if counts[&path_key(&path)] > 1 {
                with_name_tag(&path, &crate::util::sanitize_filename(item.selector.trim()))
            } else {
                path
            };
            let mut n = 2;
            while !used.insert(path_key(&target)) {
                target = with_name_tag(&target, &n.to_string());
                n += 1;
            }
            Some(target)
        })
        .collect()
}

/// A file an older build extracted for this item under the legacy name,
/// reused as is so re-running an existing case neither duplicates it nor
/// orphans the marks and logs that point at it. Only when the legacy name
/// was unambiguous (no other item mapped onto it).
pub(crate) fn legacy_extracted_file(
    extracted_root: &Path,
    note: Option<&str>,
    legacy_counts: &HashMap<String, usize>,
) -> Option<PathBuf> {
    let legacy = legacy_extracted_relative_path(note?);
    if legacy_counts.get(&path_key(&legacy)).copied() != Some(1) {
        return None;
    }
    let path = extracted_root.join(legacy);
    (fs::metadata(&path).is_ok_and(|meta| meta.is_file() && meta.len() > 0)).then_some(path)
}

/// A listing is published by its inspection summary. Never guess from
/// the newest file: the following run may still be writing its list.
fn inspection_entries(summary_path: &Path, summary: &serde_json::Value) -> Option<PathBuf> {
    let name = if let Some(path) = summary["entries_jsonl_path"].as_str() {
        path.rsplit(['/', '\\']).next()?.to_owned()
    } else {
        let run = summary_path
            .file_stem()?
            .to_str()?
            .strip_prefix("tsk-inspection-")?;
        format!("tsk-files-{run}.jsonl")
    };
    if !name.starts_with("tsk-files-") || !name.ends_with(".jsonl") {
        return None;
    }
    let path = summary_path.with_file_name(name);
    path.is_file().then_some(path)
}

/// Locate the latest standalone list for inventory, including older cases
/// with no inspection metadata. An unbound list cannot identify an image.
pub fn latest_entries_jsonl(case_dir: &Path) -> Option<PathBuf> {
    published_entries_jsonl(case_dir)
        .or_else(|| newest_in_filesystem_dir(case_dir, "tsk-files-", ".jsonl"))
}

/// Only a published listing may supply names, inodes or offsets for an image.
pub(crate) fn published_entries_jsonl(case_dir: &Path) -> Option<PathBuf> {
    published_listing(case_dir).map(|(path, _)| path)
}

fn published_listing(case_dir: &Path) -> Option<(PathBuf, serde_json::Value)> {
    let path = newest_in_filesystem_dir(case_dir, "tsk-inspection-", ".json")?;
    let summary = serde_json::from_str(&fs::read_to_string(&path).ok()?).ok()?;
    Some((inspection_entries(&path, &summary)?, summary))
}

/// Whether the newest inspections of two image locations listed exactly the
/// same files.
pub(crate) fn same_listing(case_dir: &Path, a: &str, b: &str, offset: u64) -> bool {
    let newest = |image: &str| {
        let mut found: Vec<PathBuf> = fs::read_dir(case_dir.join("db/filesystem"))
            .ok()?
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| {
                        name.starts_with("tsk-inspection-") && name.ends_with(".json")
                    })
            })
            .collect();
        found.sort();
        found.iter().rev().find_map(|path| {
            let summary: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(path).ok()?).ok()?;
            (summary["image_path"] == image && summary["partition_offset"] == offset)
                .then(|| fs::read_to_string(inspection_entries(path, &summary)?).ok())
                .flatten()
        })
    };
    // The tool's own lines: what we read out of one (`deleted`) may differ
    // between the versions that wrote the two listings.
    let lines = |text: String| -> Vec<String> {
        text.lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                serde_json::from_str::<serde_json::Value>(line)
                    .ok()
                    .and_then(|row| Some(row["raw_line"].as_str()?.to_string()))
                    .unwrap_or_else(|| line.to_string())
            })
            .collect()
    };
    newest(a)
        .map(lines)
        .zip(newest(b).map(lines))
        .is_some_and(|(a, b)| !a.is_empty() && a == b)
}

/// The image listed at `from` is no longer there, and `to` lists exactly
/// the same files: the examiner's copy moved (another drive letter).
fn image_moved(case_dir: &Path, from: &str, to: &Path, offset: u64) -> bool {
    matches!(Path::new(from).try_exists(), Ok(false))
        && same_listing(case_dir, from, &to.to_string_lossy(), offset)
}

#[derive(Default)]
pub(crate) struct CheckedListing {
    pub text: String,
    summary: serde_json::Value,
    pub warning: Option<String>,
}

pub(crate) fn checked_listing(case_dir: &Path) -> Result<Option<CheckedListing>, String> {
    let Some(path) = newest_in_filesystem_dir(case_dir, "tsk-inspection-", ".json") else {
        return Ok(None);
    };
    let summary: serde_json::Value = serde_json::from_str(
        &crate::util::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?,
    )
    .map_err(|e| format!("{}: {e}", path.display()))?;
    let listing = inspection_entries(&path, &summary)
        .ok_or_else(|| format!("missing inspection listing: {}", path.display()))?;
    let text =
        crate::util::read_to_string(&listing).map_err(|e| format!("{}: {e}", listing.display()))?;
    let mut usable = String::new();
    let mut skipped = 0;
    let mut samples = Vec::new();
    for (i, line) in text
        .lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
    {
        if serde_json::from_str::<serde_json::Value>(line).is_ok_and(|v| v.is_object()) {
            usable.push_str(line);
            usable.push('\n');
        } else {
            skipped += 1;
            if samples.len() < 10 {
                samples.push((i + 1).to_string());
            }
        }
    }
    let warning = (skipped > 0).then(|| {
        format!(
            "파일 목록에서 {skipped}개 행을 읽지 못했습니다. 행 번호(최대 10개) {}",
            samples.join(", ")
        )
    });
    Ok(Some(CheckedListing {
        text: usable,
        summary,
        warning,
    }))
}

/// One inspected volume. Storage paths never determine card identity.
/// Keep the first spelling of a confirmed move for existing selectors.
pub(crate) struct CardSource {
    pub image: String,
    pub offset: u64,
    previous: HashSet<String>,
    scope: Option<String>,
    legacy_ids: HashMap<String, String>,
}

impl CardSource {
    pub(crate) fn load(case: &Path, image: &Path, offset: u64) -> Result<Self, String> {
        let image = crate::util::canonicalize_display(image).unwrap_or_else(|_| image.to_owned());
        let image = crate::scan::source_key(&image);
        let mut previous = HashSet::new();
        let mut checked = HashSet::new();
        let mut first = None;
        let mut original = image.clone();
        for (index, path) in inspection_history(case)?.into_iter().enumerate() {
            let Some(row) = crate::util::read_to_string(&path)
                .ok()
                .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            else {
                continue;
            };
            if row["partition_offset"] != offset {
                continue;
            }
            let Some(from) = row["image_path"].as_str() else {
                continue;
            };
            if index == 0 {
                first = Some(from.to_owned());
            }
            if from != image
                && checked.insert(from.to_owned())
                && image_moved(case, from, Path::new(&image), offset)
            {
                if previous.is_empty() {
                    original = from.to_owned();
                }
                previous.insert(from.to_owned());
            }
        }
        if previous.len() > 1 {
            eprintln!(
                "warning: multiple missing images match {image}, keeping their reservations separate"
            );
            previous.clear();
            original = image.clone();
        }
        let scope = (first.as_ref() != Some(&original)).then(|| Self::key(&original, offset));
        Ok(Self {
            image,
            offset,
            previous,
            scope,
            legacy_ids: HashMap::new(),
        })
    }

    fn proven_output(
        &self,
        path: &Path,
        inode: &str,
        proofs: &HashMap<PathBuf, Vec<crate::cli::handlers::forensic::InodeOutputRecord>>,
    ) -> bool {
        std::iter::once(&self.image)
            .chain(&self.previous)
            .any(|image| {
                crate::cli::handlers::forensic::proven_own_output_in(
                    path,
                    image,
                    self.offset,
                    inode,
                    proofs,
                )
            })
    }

    // Return the exact list that was checked. A concurrent inspection
    // must not swap a different card's entries into this batch.
    pub(crate) fn entries(&self, case: &Path) -> Result<PathBuf, String> {
        let (path, row) = published_listing(case).ok_or(
            "no filesystem inspection entries found; run inspect-image or inspect-e01 --filesystem first"
        )?;
        if row["image_path"] != self.image || row["partition_offset"] != self.offset {
            return Err(
                "latest inspection does not match the requested image and partition".into(),
            );
        }
        Ok(path)
    }

    fn key(image: &str, offset: u64) -> String {
        crate::sha256::digest_bytes(serde_json::json!([image, offset]).to_string().as_bytes())
    }

    pub(crate) fn matches(&self, image: &str, offset: u64) -> bool {
        offset == self.offset && (image == self.image || self.previous.contains(image))
    }

    /// A previous scan could append its own volume token after the inode.
    /// Only a stored candidate of this volume can bind such a selector.
    pub(crate) fn bind_previous(&mut self, rows: &[crate::recovery_scan::RecoveryCandidate]) {
        for row in rows {
            if row.source == "deleted-entry"
                && self.matches(&row.image_path, row.partition_offset)
                && let Some(inode) = row.inode.as_ref()
                && row
                    .id
                    .strip_prefix(&format!("fls:{inode}:"))
                    .is_some_and(|s| s.len() == 24 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            {
                self.legacy_ids.insert(inode.clone(), row.id.clone());
            }
        }
    }

    pub(crate) fn record_id(&self, inode: &str) -> String {
        if let Some(id) = self.legacy_ids.get(inode) {
            return id.clone();
        }
        match &self.scope {
            None => format!("fls:{inode}"),
            Some(key) => format!("fls:{key}:{inode}"),
        }
    }

    /// Bare inodes and legacy fls:<inode> refer to the explicitly supplied
    /// image. Never pass a scope (or a malformed selector) through to icat.
    pub(crate) fn inode<'a>(&self, selector: &'a str) -> Result<&'a str, String> {
        let raw = selector.trim();
        let value = raw.strip_prefix("fls:").unwrap_or(raw);
        if let Some((inode, _)) = value.split_once(':')
            && self.legacy_ids.get(inode).is_some_and(|id| id == raw)
        {
            return Ok(inode);
        }
        let inode = match value.split_once(':') {
            Some((key, inode))
                if raw.starts_with("fls:")
                    && (key == Self::key(&self.image, self.offset)
                        || self
                            .previous
                            .iter()
                            .any(|path| key == Self::key(path, self.offset))) =>
            {
                inode
            }
            Some(_) => {
                return Err(format!(
                    "selector {selector} does not match the image and partition"
                ));
            }
            None => value,
        };
        if inode.is_empty() || inode.contains(':') {
            return Err(format!("invalid inode selector: {selector}"));
        }
        Ok(inode)
    }
}

pub(crate) fn viewer_listing(case_dir: &Path) -> Result<String, String> {
    let Some(CheckedListing {
        mut text,
        summary,
        warning,
    }) = checked_listing(case_dir)?
    else {
        return Ok(String::new());
    };
    if let Some(message) = warning {
        text.push_str(
            &serde_json::json!({"kind":"recovery-warning","message":message}).to_string(),
        );
    }
    text.push('\n');
    let mut source = CardSource::load(
        case_dir,
        Path::new(
            summary["image_path"]
                .as_str()
                .ok_or("missing inspection image")?,
        ),
        summary["partition_offset"]
            .as_u64()
            .ok_or("missing partition offset")?,
    )?;
    source.bind_previous(&crate::recovery_scan::readable_candidates(case_dir).0);
    let mut listed = String::with_capacity(text.len());
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let mut row: serde_json::Value = serde_json::from_str(line).map_err(|e| e.to_string())?;
        if row["deleted"] == true
            && let Some(inode) = row["inode"].as_str().filter(|s| !s.is_empty())
        {
            row["record_id"] = source.record_id(inode).into();
            listed.push_str(&row.to_string());
        } else {
            listed.push_str(line);
        }
        listed.push('\n');
    }
    let mut text = listed;
    let source_key = source.scope;
    text.push_str(&serde_json::json!({"kind":"listing-origin","source_key":source_key,"image_path":summary["image_path"],"partition_offset":summary["partition_offset"]}).to_string());
    Ok(text)
}

pub(crate) struct ListedNames {
    case_dir: PathBuf,
    image: PathBuf,
    offset: u64,
    names: HashMap<String, Option<String>>,
}
impl ListedNames {
    pub(crate) fn load(case_dir: &Path) -> Option<Self> {
        let (path, summary) = published_listing(case_dir)?;
        let mut names = HashMap::new();
        for line in crate::util::read_to_string(&path).ok()?.lines() {
            let Ok(row) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            if let (Some(id), Some(name)) = (row["inode"].as_str(), row["path"].as_str()) {
                // Hard links: the inode alone cannot tell two names apart.
                names
                    .entry(id.to_owned())
                    .and_modify(|prev| *prev = None)
                    .or_insert_with(|| Some(name.to_owned()));
            }
        }
        Some(Self {
            case_dir: case_dir.to_owned(),
            image: PathBuf::from(summary["image_path"].as_str()?),
            offset: summary["partition_offset"].as_u64()?,
            names,
        })
    }
    pub(crate) fn get(&self, case: &Path, image: &Path, offset: u64, inode: &str) -> Option<&str> {
        if self.image != image || self.offset != offset || self.case_dir != case {
            return None;
        }
        self.names.get(inode)?.as_deref()
    }
}

fn newest_in_filesystem_dir(case_dir: &Path, prefix: &str, suffix: &str) -> Option<PathBuf> {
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

/// Allocated (live) video-candidate selectors from an inspect-image entries
/// file, the inode as selector and the filesystem path as note.
pub(crate) fn allocated_video_selectors(
    entries_jsonl: &Path,
) -> Result<Vec<SelectionItem>, String> {
    Ok(read_entries(entries_jsonl, Listed::Allocated)?
        .into_iter()
        .map(|entry| entry.item)
        .collect())
}

/// Deleted video-candidate selectors from an inspect-image entries file —
/// the auto-target list for `recover-batch --deleted-videos`. The path is
/// kept as a note so the audit record shows what each inode was.
pub(crate) fn deleted_video_selectors(entries_jsonl: &Path) -> Result<Vec<SelectionItem>, String> {
    Ok(read_entries(entries_jsonl, Listed::Deleted)?
        .into_iter()
        .map(|entry| entry.item)
        .collect())
}

/// `fls -l` sizes of the live videos in an entries file, by inode.
pub(crate) fn listed_sizes(entries_jsonl: &Path) -> Result<HashMap<String, u64>, String> {
    Ok(read_entries(entries_jsonl, Listed::Allocated)?
        .into_iter()
        .filter_map(|entry| Some((entry.item.selector, entry.size_bytes?)))
        .collect())
}

/// Which video rows of an entries file to read.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Listed {
    Allocated,
    Deleted,
}

/// One video row of an entries file.
struct VideoEntry {
    item: SelectionItem,
    size_bytes: Option<u64>,
}

fn read_entries(entries_jsonl: &Path, listed: Listed) -> Result<Vec<VideoEntry>, String> {
    let text = fs::read_to_string(entries_jsonl)
        .map_err(|err| format!("failed to read {}: {err}", entries_jsonl.display()))?;
    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    for (line_no, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let value: serde_json::Value = serde_json::from_str(trimmed).map_err(|err| {
            format!(
                "invalid entries line {}:{}: {err}",
                entries_jsonl.display(),
                line_no + 1
            )
        })?;
        let deleted = value.get("deleted").and_then(|v| v.as_bool()) == Some(true);
        let video = value.get("video_candidate").and_then(|v| v.as_bool()) == Some(true);
        let Some(inode) = value.get("inode").and_then(|v| v.as_str()) else {
            continue;
        };
        if deleted == (listed == Listed::Deleted)
            && video
            && !inode.is_empty()
            && seen.insert(inode.to_string())
        {
            entries.push(VideoEntry {
                item: SelectionItem {
                    selector: inode.to_string(),
                    kind: Some("filesystem".to_string()),
                    action: Some(
                        match listed {
                            Listed::Allocated => "extract",
                            Listed::Deleted => "recover",
                        }
                        .to_string(),
                    ),
                    format: None,
                    time_seconds: None,
                    notes: value
                        .get("path")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                },
                size_bytes: value.get("size_bytes").and_then(|v| v.as_u64()),
            });
        }
    }
    Ok(entries)
}

/// One live video of the newest inspection and where it is (or will be)
/// under `artifacts/extracted`.
pub struct ListedFile {
    pub inode: String,
    pub card_path: String,
    pub relative: PathBuf,
    /// From `fls -l`; `None` for an inspection made before sizes were listed.
    pub size_bytes: Option<u64>,
}

impl ListedFile {
    pub(crate) fn origin(&self, image: &Path, offset: u64) -> serde_json::Value {
        let mut origin = listed_origin(image, offset, &self.inode);
        origin["card_path"] = self.card_path.as_str().into();
        origin
    }
}

/// The newest inspection's image and its live videos.
pub struct AllocatedListing {
    pub image_path: PathBuf,
    pub partition_offset: u64,
    pub files: Vec<ListedFile>,
}

pub(crate) fn listed_origin(image: &Path, offset: u64, inode: &str) -> serde_json::Value {
    let image = crate::util::canonicalize_display(image).unwrap_or_else(|_| image.to_owned());
    serde_json::json!({"image_path":crate::scan::source_key(&image),"partition_offset":offset,"inode":inode})
}

/// Earlier indexes only reserved a path. Recover its original owner from
/// the first published listing which planned that path, before consulting
/// the current listing (which may be a different card).
fn inspection_history(case_dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut paths = Vec::new();
    let entries = match fs::read_dir(case_dir.join("db/filesystem")) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(paths),
        other => other.map_err(|e| e.to_string())?,
    };
    for entry in entries {
        let path = entry.map_err(|e| e.to_string())?.path();
        if path
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.starts_with("tsk-inspection-") && s.ends_with(".json"))
        {
            paths.push(path);
        }
    }
    paths.sort();
    Ok(paths)
}

fn legacy_reservations(
    case_dir: &Path,
    root: &Path,
    current: &Path,
    mut missing: std::collections::HashSet<String>,
    owners: &mut HashMap<String, serde_json::Value>,
) -> Result<(), String> {
    if missing.is_empty() {
        return Ok(());
    }
    for path in inspection_history(case_dir)? {
        if path == current || missing.is_empty() {
            continue;
        }
        // An unreadable old inspection proves no owner; it must not stop
        // the current one from being listed or played.
        let Some(summary) = crate::util::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        else {
            continue;
        };
        let (Some(image), Some(offset), Some(listing)) = (
            summary["image_path"].as_str(),
            summary["partition_offset"].as_u64(),
            inspection_entries(&path, &summary),
        ) else {
            continue;
        };
        let Ok(entries) = read_entries(&listing, Listed::Allocated) else {
            continue;
        };
        let items: Vec<_> = entries.into_iter().map(|entry| entry.item).collect();
        for (item, target) in items.iter().zip(plan_extract_targets(&items, true)) {
            if let Some(target) = target {
                let key = path_key(&root.join(target));
                if missing.remove(&key) {
                    owners.insert(key, listed_origin(Path::new(image), offset, &item.selector));
                }
            }
        }
    }
    Ok(())
}

/// The newest inspection's live videos with their planned paths (the same
/// plan `recover-batch --allocated-videos` extracts to). `Ok(None)` when
/// the case has no filesystem inspection.
pub fn allocated_listing(case_dir: &Path) -> Result<Option<AllocatedListing>, String> {
    let Some(summary_path) = newest_in_filesystem_dir(case_dir, "tsk-inspection-", ".json") else {
        return Ok(None);
    };

    let summary: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(&summary_path)
            .map_err(|err| format!("failed to read {}: {err}", summary_path.display()))?,
    )
    .map_err(|err| {
        format!(
            "invalid inspection summary {}: {err}",
            summary_path.display()
        )
    })?;
    let entries_path = inspection_entries(&summary_path, &summary)
        .ok_or_else(|| format!("missing inspection listing: {}", summary_path.display()))?;
    let image_path = summary
        .get("image_path")
        .and_then(|v| v.as_str())
        .map(PathBuf::from)
        .ok_or_else(|| format!("{} names no image_path", summary_path.display()))?;
    let partition_offset = summary
        .get("partition_offset")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| format!("{} names no partition_offset", summary_path.display()))?;
    let entries = read_entries(&entries_path, Listed::Allocated)?;
    let items: Vec<SelectionItem> = entries.iter().map(|entry| entry.item.clone()).collect();
    let source = CardSource::load(case_dir, &image_path, partition_offset)?;
    let targets = extraction_plan(case_dir, &source, &items, true)?;
    let files = entries
        .into_iter()
        .zip(targets)
        .filter_map(|(entry, target)| {
            Some(ListedFile {
                inode: entry.item.selector,
                card_path: entry.item.notes.unwrap_or_default(),
                relative: target?.relative,
                size_bytes: entry.size_bytes,
            })
        })
        .collect();
    Ok(Some(AllocatedListing {
        image_path,
        partition_offset,
        files,
    }))
}

#[derive(Clone)]
pub(crate) struct Extraction {
    pub relative: PathBuf,
    pub existing: bool,
    pub reserved: bool,
}

/// Resolve both a full inspection and an arbitrary extract selection against
/// all reservations, including paths that have never been materialized.
pub(crate) fn extraction_plan(
    case: &Path,
    source: &CardSource,
    items: &[SelectionItem],
    all: bool,
) -> Result<Vec<Option<Extraction>>, String> {
    use crate::cli::handlers::forensic::{self, OutputChoice};
    let targets = plan_extract_targets(items, all);
    let mut plan = vec![None; items.len()];
    if targets.iter().all(Option::is_none) {
        return Ok(plan);
    }
    let root = extracted_root(&crate::util::canonicalize_display(case).map_err(|e| e.to_string())?);
    let mut reservations = HashMap::new();
    let mut missing = HashSet::new();
    let mut paths = Vec::new();
    for row in crate::scan::index_values(case)?.0 {
        let Some(path) = crate::model::record_os_path(&row) else {
            continue;
        };
        let path = crate::util::strip_windows_extended_prefix(&path);
        let Ok(relative) = path.strip_prefix(&root) else {
            continue;
        };
        if relative
            .components()
            .any(|part| !matches!(part, std::path::Component::Normal(_)))
        {
            return Err(format!(
                "invalid extraction reservation: {}",
                path.display()
            ));
        }
        let key = path_key(&path);
        if let Some(owner) = row.get("listed_source") {
            reservations.insert(key.clone(), owner.clone());
        } else if row["modified_unix"].is_null() {
            missing.insert(key.clone());
        }
        paths.push((key, relative.to_owned()));
    }
    let current = newest_in_filesystem_dir(case, "tsk-inspection-", ".json").unwrap_or_default();
    legacy_reservations(case, &root, &current, missing, &mut reservations)?;
    let mut owned = HashMap::new();
    for (key, relative) in paths {
        if let Some(owner) = reservations.get(&key)
            && let (Some(image), Some(offset), Some(inode)) = (
                owner["image_path"].as_str(),
                owner["partition_offset"].as_u64(),
                owner["inode"].as_str(),
            )
            && source.matches(image, offset)
        {
            owned.insert(inode.to_owned(), relative);
        }
    }
    let mut proofs = None;
    let mut claimed = HashSet::new();
    for ((item, target), slot) in items.iter().zip(targets).zip(&mut plan) {
        let Some(mut base) = target else { continue };
        let inode = item.selector.as_str();
        let reserved = owned.get(inode);
        let available = |path: &Path| {
            let key = path_key(path);
            !claimed.contains(&key)
                && (!reservations.contains_key(&key)
                    || reserved.is_some_and(|p| path_key(&root.join(p)) == key))
        };
        if let Some(path) = reserved {
            base = path.clone();
        } else if !available(&root.join(&base)) {
            let origin = listed_origin(Path::new(&source.image), source.offset, inode);
            let tag = crate::sha256::digest_bytes(origin.to_string().as_bytes());
            base = with_name_tag(&base, &format!("__src{}", &tag[..16]));
        }
        let path = root.join(&base);
        let choice = forensic::choose_available_output(
            &path,
            &format!("__ino{}", crate::util::sanitize_filename(inode)),
            available,
            |candidate| {
                let records =
                    proofs.get_or_insert_with(|| forensic::inode_output_records_by_path(case));
                source.proven_output(candidate, inode, records)
            },
        )?;
        let existing = matches!(choice, OutputChoice::Same(_));
        let (OutputChoice::Same(path) | OutputChoice::Fresh(path)) = choice;
        claimed.insert(path_key(&path));
        let relative = path
            .strip_prefix(&root)
            .map_err(|e| e.to_string())?
            .to_owned();
        *slot = Some(Extraction {
            relative,
            existing,
            reserved: reserved.is_some(),
        });
    }
    Ok(plan)
}

// Earlier batches could have written a second card at a stale first
// card's path. Existence alone is not an extraction receipt.
fn verify_extraction(case: &Path, path: &Path, wanted: &str) -> Result<(), String> {
    let (rows, _) = crate::scan::index_values(case)?;
    let Some(owner) = rows
        .iter()
        .find(|row| {
            crate::model::record_os_path(row).is_some_and(|p| {
                path_key(&crate::util::strip_windows_extended_prefix(&p)) == wanted
            })
        })
        .and_then(|row| row.get("listed_source"))
    else {
        return Ok(());
    };
    let image = owner["image_path"]
        .as_str()
        .ok_or("missing extraction image")?;
    let offset = owner["partition_offset"]
        .as_u64()
        .ok_or("missing extraction partition")?;
    let inode = owner["inode"].as_str().ok_or("missing extraction inode")?;
    let source = CardSource::load(case, Path::new(image), offset)?;
    let proofs = crate::cli::handlers::forensic::inode_output_records_by_path(case);
    if source.proven_output(path, inode, &proofs) {
        Ok(())
    } else {
        Err(format!(
            "{}: extraction source unverified for inode {inode}",
            path.display()
        ))
    }
}

/// Makes `path` exist when it is a live file this case listed but has not
/// read yet: copies that one inode out of the image (audited and hashed in
/// `evidence/logs/tsk-audit.jsonl`, like any icat recovery). `Ok(true)`
/// when the file exists afterwards; `Ok(false)` when `path` is not such a
/// file, so the caller reports it missing as before.
///
/// Concurrent callers (several Range requests of one video, the server and
/// a CLI export child) are serialized by a lock file per target, so one
/// copy runs and the rest find the published file.
pub fn ensure_materialized(case_dir: &Path, path: &Path) -> Result<bool, String> {
    // A deleted-video candidate (artifacts/Recovery/…) of the triage scan.
    if crate::recovery_scan::ensure_candidate(case_dir, path)? {
        return Ok(true);
    }
    let wanted = path_key(&crate::util::strip_windows_extended_prefix(path));
    let roots: Vec<PathBuf> = [
        Some(case_dir.to_path_buf()),
        crate::util::canonicalize_display(case_dir).ok(),
    ]
    .into_iter()
    .flatten()
    .map(|dir| extracted_root(&dir))
    .collect();
    if !roots
        .iter()
        .any(|root| wanted.starts_with(&format!("{}/", path_key(root))))
    {
        return Ok(path.is_file());
    }
    if path.is_file() {
        verify_extraction(case_dir, path, &wanted)?;
        return Ok(true);
    }
    let Some(listing) = allocated_listing(case_dir)? else {
        return Ok(false);
    };
    let Some((target, file)) = listing.files.iter().find_map(|file| {
        roots
            .iter()
            .map(|root| root.join(&file.relative))
            .find(|candidate| path_key(candidate) == wanted)
            .map(|candidate| (candidate, file))
    }) else {
        return Ok(false);
    };
    // Keyed by inode, not by the requested spelling: recover-batch's workers
    // take the same lock for the same inode.
    let _lock = lock_target(
        case_dir,
        &inode_lock_key(listing.partition_offset, &file.inode),
    )?;
    if target.is_file() {
        verify_extraction(case_dir, &target, &wanted)?;
        return Ok(true);
    }
    let context = tsk::RecoverContext::new(&listing.image_path, "icat")?;
    let options = TskRecoverOptions {
        partition_offset: listing.partition_offset,
        inode: file.inode.clone(),
        output_path: Some(target.clone()),
        recover_deleted: false,
        include_slack: false,
        skip_sparse_holes: true,
        icat_bin: "icat".to_string(),
        timeout_secs: None,
        // A live-file copy is an extraction, not a recovery (merge review M2).
        extract: true,
    };
    match tsk::recover_inode_in(case_dir, &context, &options, true) {
        Ok(_) => Ok(true),
        Err(err) if target.is_file() => {
            verify_extraction(case_dir, &target, &wanted)?;
            eprintln!("warning: {err} (the file was read meanwhile)");
            Ok(true)
        }
        Err(err) => Err(format!("{} ({}): {err}", file.card_path, file.inode)),
    }
}

/// The [`lock_target`] key of one inode's read-out (`partition offset` +
/// inode), shared by playback/export reads and recover-batch.
pub(crate) fn inode_lock_key(partition_offset: u64, inode: &str) -> String {
    format!("inode:{partition_offset}:{}", inode.trim())
}

/// Exclusive lock on `db/extract-locks/<hash of key>.lock`, held until the
/// returned file is dropped. Blocks while another thread or process reads
/// the same target.
pub(crate) fn lock_target(case_dir: &Path, key: &str) -> Result<fs::File, String> {
    use fs2::FileExt;
    let dir = case_dir.join("db/extract-locks");
    fs::create_dir_all(&dir).map_err(|err| format!("failed to create {}: {err}", dir.display()))?;
    let digest = crate::sha256::digest_bytes(key.as_bytes());
    let path = dir.join(format!("{}.lock", &digest[..24]));
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|err| format!("failed to open {}: {err}", path.display()))?;
    file.lock_exclusive()
        .map_err(|err| format!("failed to lock {}: {err}", path.display()))?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_inspection(case: &Path, entries: &str) {
        let dir = case.join("db/filesystem");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("tsk-inspection-100.json"),
            r#"{"image_path":"C:\\img\\card.E01","partition_offset":2048}"#,
        )
        .unwrap();
        fs::write(dir.join("tsk-files-100.jsonl"), entries).unwrap();
    }

    #[test]
    fn published_listing_keeps_readable_rows_and_reports_the_damaged_line() {
        let case = crate::util::unique_dir(&std::env::temp_dir().join("listing-warning"));
        write_inspection(&case, "{\"inode\":\"1\"}\n{\n{\"inode\":\"3\"}");
        let CheckedListing { text, warning, .. } = checked_listing(&case).unwrap().unwrap();
        assert_eq!(text.lines().count(), 2);
        assert!(warning.unwrap().ends_with(" 2"));
        fs::remove_file(case.join("db/filesystem/tsk-files-100.jsonl")).unwrap();
        assert!(viewer_listing(&case).is_err());
        fs::remove_dir_all(case).unwrap();
    }

    #[test]
    fn recovery_names_require_the_inspected_source() {
        let case = crate::util::unique_dir(&std::env::temp_dir().join("listed-source"));
        let lines=(0..30).map(|i|serde_json::json!({"inode":i.to_string(),"path":format!("20241001_1300{i:02}/clip.mp4")}).to_string()).collect::<Vec<_>>().join("\n");
        write_inspection(&case, &lines);
        let names = ListedNames::load(&case).unwrap();
        let source = Path::new(r"C:\img\card.E01");
        for i in 0..30 {
            let id = i.to_string();
            assert_eq!(
                names.get(&case, source, 2048, &id).unwrap(),
                format!("20241001_1300{i:02}/clip.mp4")
            );
            assert!(names.get(&case, source, 0, &id).is_none());
            assert!(names.get(&case, Path::new("B"), 2048, &id).is_none());
        }
        fs::remove_dir_all(case).unwrap();
    }
    #[test]
    fn selectors_and_reservations_follow_only_the_inspected_volume() {
        let case = crate::util::unique_dir(&std::env::temp_dir().join("volume-reservations"));
        let dir = case.join("db/filesystem");
        fs::create_dir_all(&dir).unwrap();
        let case = crate::util::canonicalize_display(&case).unwrap();
        let a = case.join("a.img");
        let b = case.join("b.img");
        let moved = case.join("이동 (2).img");
        fs::write(&a, b"a").unwrap();
        fs::write(&b, b"b").unwrap();
        let inspect = |run: u8, image: &Path| {
            fs::write(
                dir.join(format!("tsk-inspection-{run}.json")),
                serde_json::json!({"image_path":image,"partition_offset":0}).to_string(),
            )
            .unwrap();
            fs::write(
                dir.join(format!("tsk-files-{run}.jsonl")),
                r#"{"inode":"4","path":"20260131_235959_NF.MP4","video_candidate":true}
{"inode":"5","path":"gone.mp4","deleted":true,"video_candidate":true}"#,
            )
            .unwrap();
            allocated_listing(&case).unwrap().unwrap().files.remove(0)
        };
        let reserve = |file: &ListedFile, image: &Path, id: &str| {
            serde_json::json!({
            "id":id,"listed_source":file.origin(image,0),"source_path":extracted_root(&case).join(&file.relative)
        }).to_string()
        };
        let first = inspect(1, &a);
        let first_row = reserve(&first, &a, "vid_000001");
        fs::write(case.join("db/videos.jsonl"), &first_row).unwrap();
        let second = inspect(2, &b);
        assert_ne!(first.relative, second.relative);
        assert_eq!(first.card_path, second.card_path);
        let source = CardSource::load(&case, &b, 0).unwrap();
        let id = source.record_id("5");
        assert!(viewer_listing(&case).unwrap().contains(&id));
        assert_eq!(source.inode(&id).unwrap(), "5");
        assert_eq!(source.inode("fls:4").unwrap(), "4");
        assert_eq!(source.inode("100-128-1").unwrap(), "100-128-1");
        assert!(CardSource::load(&case, &a, 0).unwrap().inode(&id).is_err());
        assert!(CardSource::load(&case, &b, 1).unwrap().inode(&id).is_err());
        fs::write(
            case.join("db/videos.jsonl"),
            format!("{first_row}\n{}", reserve(&second, &b, "vid_000002")),
        )
        .unwrap();
        fs::rename(&b, &moved).unwrap();
        assert_eq!(inspect(3, &moved).relative, second.relative);
        assert_eq!(
            CardSource::load(&case, &moved, 0).unwrap().record_id("5"),
            id
        );
        fs::create_dir_all(extracted_root(&case)).unwrap();
        let foreign = extracted_root(&case).join(first.relative);
        fs::write(&foreign, b"b").unwrap();
        assert!(ensure_materialized(&case, &foreign).is_err());
        fs::remove_dir_all(case).unwrap();
    }

    #[test]
    fn older_unmaterialized_paths_keep_their_original_owner() {
        let case = crate::util::unique_dir(&std::env::temp_dir().join("listed-owner"));
        let entry = r#"{"inode":"32","path":"100/clip.mp4","deleted":false,"video_candidate":true,"size_bytes":10}"#;
        write_inspection(&case, entry);
        let path = allocated_listing(&case).unwrap().unwrap().files[0]
            .relative
            .clone();
        let root = extracted_root(&crate::util::canonicalize_display(&case).unwrap());
        fs::write(
            case.join("db/videos.jsonl"),
            serde_json::json!({"id":"vid_000001","source_path":root.join(&path),"size_bytes":10})
                .to_string(),
        )
        .unwrap();
        let dir = case.join("db/filesystem");
        fs::write(
            dir.join("tsk-inspection-101.json"),
            r#"{"image_path":"B.img","partition_offset":2048}"#,
        )
        .unwrap();
        // The same files under a new image path, the old one gone: moved.
        fs::write(dir.join("tsk-files-101.jsonl"), entry).unwrap();
        assert_eq!(
            allocated_listing(&case).unwrap().unwrap().files[0].relative,
            path
        );
        // Another card with a file of that name, and an old inspection
        // that can no longer be read beside it.
        fs::write(dir.join("tsk-inspection-099.json"), "{").unwrap();
        fs::write(
            dir.join("tsk-files-101.jsonl"),
            entry.replace("\"32\"", "\"75\"").replace(":10}", ":20}"),
        )
        .unwrap();
        assert_ne!(
            allocated_listing(&case).unwrap().unwrap().files[0].relative,
            path
        );
        fs::remove_dir_all(case).unwrap();
    }

    #[test]
    fn listing_plans_live_videos_only_with_sizes() {
        let case = std::env::temp_dir().join(format!("ft-lazy-listing-{}", std::process::id()));
        let _ = fs::remove_dir_all(&case);
        write_inspection(
            &case,
            concat!(
                r#"{"inode":"519","path":"EVENT/a.avi","deleted":false,"video_candidate":true,"size_bytes":3016}"#,
                "\n",
                r#"{"inode":"525","path":"EVENT/b.avi","deleted":true,"video_candidate":true,"size_bytes":10}"#,
                "\n",
                r#"{"inode":"600","path":"USER/x.txt","deleted":false,"video_candidate":false}"#,
                "\n",
                r#"{"inode":"1030","path":"상시/정상.avi","deleted":false,"video_candidate":true}"#,
                "\n"
            ),
        );
        let listing = allocated_listing(&case).unwrap().unwrap();
        assert_eq!(listing.partition_offset, 2048);
        assert_eq!(listing.image_path, PathBuf::from("C:\\img\\card.E01"));
        let rows: Vec<(String, String, Option<u64>)> = listing
            .files
            .iter()
            .map(|f| {
                (
                    f.inode.clone(),
                    f.relative.to_string_lossy().replace('\\', "/"),
                    f.size_bytes,
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                ("519".to_string(), "EVENT/a.avi".to_string(), Some(3016)),
                ("1030".to_string(), "상시/정상.avi".to_string(), None),
            ]
        );
        // Not a listed file: left to the caller, nothing is read.
        assert!(!ensure_materialized(&case, &case.join("artifacts/other/x.avi")).unwrap());
        assert!(!ensure_materialized(&case, &extracted_root(&case).join("EVENT/zzz.avi")).unwrap());
        let _ = fs::remove_dir_all(&case);
    }

    /// Merge review M1 for the lazy index: a file already at a planned path
    /// stays this listing's only when the tsk audit proves it came from this
    /// image, partition and inode; another source's file moves the entry to
    /// the `__ino<inode>` name recover-batch writes.
    #[test]
    fn listing_never_claims_another_sources_file() {
        let case = std::env::temp_dir().join(format!("ft-lazy-m1-{}", std::process::id()));
        let _ = fs::remove_dir_all(&case);
        write_inspection(
            &case,
            concat!(
                r#"{"inode":"519","path":"EVENT/a.avi","deleted":false,"video_candidate":true,"size_bytes":5}"#,
                "\n"
            ),
        );
        let existing = extracted_root(&case).join("EVENT").join("a.avi");
        fs::create_dir_all(existing.parent().unwrap()).unwrap();
        fs::write(&existing, b"other").unwrap();
        let relative = |case: &Path| {
            allocated_listing(case).unwrap().unwrap().files[0]
                .relative
                .to_string_lossy()
                .replace('\\', "/")
        };
        // No audit record proves it: another card's copy, never this entry.
        assert_eq!(relative(&case), "EVENT/a__ino519.avi");

        // The audit proves it is this image's inode 519: the entry keeps it.
        let lane = case.join("evidence/logs/tsk-audit.jsonl");
        fs::create_dir_all(lane.parent().unwrap()).unwrap();
        let row = serde_json::json!({
            "schema_version": 1,
            "event": "extract-inode",
            "image_path": "C:\\img\\card.E01",
            "partition_offset": 2048,
            "inode": "519",
            "output_path": crate::util::canonicalize_display(&existing).unwrap(),
            "size_bytes": 5,
        });
        crate::audit::append_chained_jsonl(&lane, &row.to_string()).unwrap();
        assert_eq!(relative(&case), "EVENT/a.avi");
        let _ = fs::remove_dir_all(&case);
    }

    #[test]
    fn a_case_without_inspection_has_no_listing() {
        let case = std::env::temp_dir().join(format!("ft-lazy-none-{}", std::process::id()));
        let _ = fs::remove_dir_all(&case);
        fs::create_dir_all(&case).unwrap();
        assert!(allocated_listing(&case).unwrap().is_none());
        assert!(!ensure_materialized(&case, &extracted_root(&case).join("a.avi")).unwrap());
        let _ = fs::remove_dir_all(&case);
    }
    #[test]
    fn redo_incomplete_listing() {
        let dir = std::env::temp_dir().join(format!("ft-orphan-{}", std::process::id()));
        write_inspection(&dir, "");
        fs::write(dir.join("db/filesystem/tsk-files-200.jsonl"), "new").unwrap();
        assert!(
            super::latest_entries_jsonl(&dir)
                .unwrap()
                .ends_with("tsk-files-100.jsonl")
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn standalone_inventory_cannot_supply_image_offsets() {
        let root = std::env::temp_dir().join(format!("ft-standalone-{}", std::process::id()));
        fs::create_dir_all(root.join("db/filesystem")).unwrap();
        let list = root.join("db/filesystem/tsk-files-1.jsonl");
        fs::write(&list, "{}").unwrap();
        assert_eq!(super::latest_entries_jsonl(&root), Some(list));
        assert!(super::published_entries_jsonl(&root).is_none());
        assert!(crate::native_image::listed_files(&root).is_err());
    }
}
