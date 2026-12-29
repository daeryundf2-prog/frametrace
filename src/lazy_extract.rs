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
    let inode_of = |item: &SelectionItem| {
        let selector = item.selector.trim();
        selector
            .strip_prefix("fls:")
            .unwrap_or(selector)
            .to_string()
    };
    let base: Vec<Option<PathBuf>> = selection
        .iter()
        .map(|item| {
            (is_extract || item.action.as_deref() == Some("extract")).then(|| {
                let inode = inode_of(item);
                extracted_relative_path(item.notes.as_deref().unwrap_or(&inode))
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
                with_name_tag(&path, &crate::util::sanitize_filename(&inode_of(item)))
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
    let source_key = crate::sha256::digest_bytes(
        serde_json::json!([summary["image_path"], summary["partition_offset"]])
            .to_string()
            .as_bytes(),
    );
    // Keep legacy fls:<inode> marks on the original inspection only.
    let first = inspection_history(case_dir)?.into_iter().next();
    let original = first
        .and_then(|path| crate::util::read_to_string(&path).ok())
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .is_some_and(|row| {
            row["partition_offset"] == summary["partition_offset"]
                && (row["image_path"] == summary["image_path"]
                    || row["image_path"]
                        .as_str()
                        .zip(summary["image_path"].as_str())
                        .zip(summary["partition_offset"].as_u64())
                        .is_some_and(|((from, to), offset)| {
                            image_moved(case_dir, from, Path::new(to), offset)
                        }))
        });
    let source_key = (!original).then_some(source_key);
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
    for entry in fs::read_dir(case_dir.join("db/filesystem")).map_err(|e| e.to_string())? {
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
    let targets = plan_extract_targets(&items, true);
    // Merge review M1 for the listing: a file already at a planned path is
    // this listing's only when the tsk audit proves it came from this image,
    // partition and inode — otherwise (a reused case, another card) the
    // entry moves to the `__ino<inode>` name recover-batch would write, so
    // the review never shows another source's bytes under this record.
    let root =
        extracted_root(&crate::util::canonicalize_display(case_dir).map_err(|e| e.to_string())?);
    let image_identity = crate::util::canonicalize_display(&image_path)
        .unwrap_or_else(|_| image_path.clone())
        .to_string_lossy()
        .to_string();
    let (rows, _) = crate::scan::index_values(case_dir)?;
    let mut reservations = HashMap::new();
    let mut missing = std::collections::HashSet::new();
    for row in rows {
        let Some(path) = crate::model::record_os_path(&row) else {
            continue;
        };
        let path = crate::util::strip_windows_extended_prefix(&path);
        if let Some(owner) = row.get("listed_source") {
            reservations.insert(path_key(&path), owner.clone());
        } else if row["modified_unix"].is_null() && path.starts_with(&root) {
            missing.insert(path_key(&path));
        }
    }
    legacy_reservations(case_dir, &root, &summary_path, missing, &mut reservations)?;
    let mut proofs = None;
    let mut origin = listed_origin(&image_path, partition_offset, "");
    let mut moved = HashMap::new();
    let files = entries
        .into_iter()
        .zip(targets)
        .filter_map(|(entry, target)| {
            let mut planned = target?;
            origin["inode"] = entry.item.selector.as_str().into();
            let mut occupied = |p: &Path| {
                let Some(old) = reservations.get(&path_key(&root.join(p))) else {
                    return false;
                };
                if *old == origin {
                    return false;
                }
                // The same card under the image's new location.
                let from = old["image_path"].as_str().unwrap_or_default();
                old["inode"] != origin["inode"]
                    || old["partition_offset"] != origin["partition_offset"]
                    || !*moved.entry(from.to_string()).or_insert_with(|| {
                        image_moved(case_dir, from, &image_path, partition_offset)
                    })
            };
            if occupied(&planned) {
                let tag = crate::sha256::digest_bytes(origin.to_string().as_bytes());
                planned = with_name_tag(&planned, &format!("__src{}", &tag[..16]));
            }
            let base = root.join(&planned);
            let relative = if fs::symlink_metadata(&base).is_err() {
                planned
            } else {
                let proofs = proofs.get_or_insert_with(|| {
                    crate::cli::handlers::forensic::inode_output_records_by_path(case_dir)
                });
                let inode = entry.item.selector.as_str();
                let chosen = match crate::cli::handlers::forensic::choose_output_path_by(
                    &base,
                    &format!("__ino{}", crate::util::sanitize_filename(inode)),
                    |candidate| {
                        crate::cli::handlers::forensic::proven_own_output_in(
                            candidate,
                            &image_identity,
                            partition_offset,
                            inode,
                            proofs,
                        )
                    },
                ) {
                    crate::cli::handlers::forensic::OutputChoice::Same(path)
                    | crate::cli::handlers::forensic::OutputChoice::Fresh(path) => path,
                };
                chosen
                    .strip_prefix(&root)
                    .map(Path::to_path_buf)
                    .unwrap_or(planned)
            };
            Some(ListedFile {
                inode: entry.item.selector,
                card_path: entry.item.notes.unwrap_or_default(),
                relative,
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
    if crate::recovery_scan::ensure_candidate(case_dir, path)? || path.is_file() {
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
    if !roots.iter().any(|root| wanted.starts_with(&path_key(root))) {
        return Ok(false);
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
