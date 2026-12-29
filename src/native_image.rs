//! The files of a FAT32 / exFAT image without Sleuth Kit.
//!
//! Writes the same inspection files an fls run writes, so the review index,
//! the lazy read-out and the reports work unchanged. A row's inode is
//! fat<entry offset>, and the row states where the file's bytes are: that
//! is what the read-out copies.

use crate::ewf::ImageRead;
use crate::fatfs::Volume;
use crate::tsk::{FlsEntry, InspectSummaryInput, MmlsPartition, TskInspectResult};
use crate::util::{json_escape, now_unix, unique_path, write_text};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

const READER: &str = "fat-native";
const INODE: &str = "fat";

pub(crate) fn is_native_inode(inode: &str) -> bool {
    inode.starts_with(INODE)
}

/// Whether the newest inspection of the case was made by this reader.
pub(crate) fn listed_natively(case_dir: &Path) -> bool {
    crate::recovery_scan::newest_named(case_dir, "tsk-inspection-", ".json")
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .is_some_and(|summary| summary["reader"] == READER)
}

/// A listed file's bytes in the image.
#[derive(Clone)]
pub(crate) struct NativeFile {
    pub runs: Vec<(u64, u64)>,
    pub size: u64,
}

impl NativeFile {
    pub fn stored(&self) -> u64 {
        self.runs.iter().map(|run| run.1).sum()
    }
}

/// The files of the newest inspection by inode.
pub(crate) fn listed_files(case_dir: &Path) -> Result<HashMap<String, NativeFile>, String> {
    let path = crate::lazy_extract::published_entries_jsonl(case_dir)
        .ok_or("the listing of the image is missing")?;
    let text = std::fs::read_to_string(&path)
        .map_err(|err| format!("failed to read {}: {err}", path.display()))?;
    let mut files = HashMap::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let row: serde_json::Value = serde_json::from_str(line)
            .map_err(|err| format!("invalid row in {}: {err}", path.display()))?;
        if let (Some(inode), Some(size), Ok(runs)) = (
            row["inode"].as_str(),
            row["size_bytes"].as_u64(),
            serde_json::from_value(row["byte_runs"].clone()),
        ) {
            files.insert(inode.to_string(), NativeFile { runs, size });
        }
    }
    Ok(files)
}

/// The chosen volume, its offset in 512-byte sectors and the partitions.
type OpenedImage = (Volume<Box<dyn ImageRead>>, u64, Vec<MmlsPartition>);

/// The FAT32 / exFAT volume of an image: the one at the given sector, else
/// the first one its partition table names.
fn open_volume(
    image: &Path,
    offset: Option<u64>,
    warnings: &mut Vec<String>,
) -> Result<OpenedImage, String> {
    let mut reader = crate::ewf::open_image(image)?;
    let found = crate::fatfs::find_volumes(&mut reader)
        .map_err(|err| format!("{}: {err}", image.display()))?;
    let partitions = found
        .iter()
        .enumerate()
        .map(|(index, (partition, kind))| MmlsPartition {
            slot: format!("{index:03}"),
            start: partition.start / 512,
            end: partition
                .start
                .saturating_add(partition.bytes)
                .saturating_sub(1)
                / 512,
            length: partition.bytes / 512,
            description: format!("{} ({})", kind.label(), partition.kind),
            allocated: true,
        })
        .collect();
    let start = match offset {
        Some(sector) => sector
            .checked_mul(512)
            .ok_or("partition offset overflows")?,
        None => {
            let chosen = found
                .iter()
                .find(|(partition, _)| partition.kind != "EFI System")
                .or(found.first())
                .ok_or_else(|| {
                    format!(
                        "{}: FAT32·exFAT 볼륨이 없습니다 — NTFS 등 다른 파일시스템은 Sleuth Kit을 설치해야 볼 수 있습니다",
                        image.display()
                    )
                })?;
            if found.len() > 1 {
                warnings.push(format!(
                    "이미지에 볼륨이 {}개 있어 섹터 {}의 볼륨만 읽었습니다",
                    found.len(),
                    chosen.0.start / 512
                ));
            }
            chosen.0.start
        }
    };
    let volume =
        Volume::open(reader, start).map_err(|err| format!("{}: {err}", image.display()))?;
    Ok((volume, start / 512, partitions))
}

/// Lists the live files of the image into the case, like inspect-image.
/// The files of the FAT32 / exFAT volume at `offset` as they are now, live
/// and deleted. Nothing is written to a case.
pub(crate) fn list_now(image: &Path, offset: u64) -> Result<Vec<crate::tsk::ListedNow>, String> {
    let (mut volume, ..) = open_volume(image, Some(offset), &mut Vec::new())?;
    let scan = volume.list()?;
    let mut files = Vec::with_capacity(scan.live.len() + scan.entries.len());
    for (file, deleted) in scan
        .live
        .iter()
        .map(|file| (file, false))
        .chain(scan.entries.iter().map(|file| (file, true)))
    {
        files.push(crate::tsk::ListedNow {
            inode: format!("{INODE}{}", file.offset),
            path: file.card_path(),
            size: Some(file.size),
            deleted,
            runs: if deleted {
                Vec::new()
            } else {
                volume.file_runs(file)?
            },
        });
    }
    Ok(files)
}

pub(crate) fn inspect(
    case_dir: &Path,
    image: &Path,
    offset: Option<u64>,
    max_entries: usize,
) -> Result<TskInspectResult, String> {
    let image_path = crate::tsk::canonical_image_path(image)?;
    let inspected_unix = now_unix()?;
    let stamp = crate::card_volume::image_stamp_now(&image_path);
    let mut warnings = Vec::new();
    let (mut volume, partition_offset, partitions) =
        open_volume(&image_path, offset, &mut warnings)?;
    let mut scan = volume.list()?;
    warnings.extend(
        scan.limits
            .iter()
            .map(|limit| format!("리더 한계: {limit}")),
    );
    let entries_truncated = scan.live.len() > max_entries;
    if entries_truncated {
        warnings.push(format!(
            "filesystem listing truncated from {} to {max_entries} entries",
            scan.live.len()
        ));
        scan.live.truncate(max_entries);
    }
    let (mut entries, mut jsonl, mut log) = (Vec::new(), String::new(), String::new());
    for file in &scan.live {
        let path = file.card_path();
        let runs = volume
            .file_runs(file)
            .map_err(|err| format!("{path}: {err}"))?;
        if runs.iter().map(|run| run.1).sum::<u64>() < file.size {
            warnings.push(format!(
                "{path}: 크기는 {}바이트지만 저장 기록에는 그 일부만 있어 그만큼만 읽습니다",
                file.size
            ));
        }
        let inode = format!("{INODE}{}", file.offset);
        let entry = FlsEntry {
            raw_line: format!("r/r {inode}: {path}"),
            file_type: Some("r/r".to_string()),
            inode: Some(inode),
            video_candidate: crate::tsk::path_has_video_extension(&path),
            path: Some(path),
            deleted: false,
            size_bytes: Some(file.size),
        };
        let mut row: serde_json::Value =
            serde_json::from_str(&entry.to_json()).map_err(|err| err.to_string())?;
        row["byte_runs"] = serde_json::json!(runs);
        row["modified"] = serde_json::json!(file.times.modified);
        jsonl.push_str(&format!("{row}\n"));
        log.push_str(&format!("{}\t{}\n", entry.raw_line, file.size));
        entries.push(entry);
    }
    let database = case_dir.join("db/filesystem");
    let log_path = unique_path(
        &case_dir
            .join("evidence/logs")
            .join(format!("fat-listing-{inspected_unix}.txt")),
    );
    let entries_jsonl_path =
        unique_path(&database.join(format!("tsk-files-{inspected_unix}.jsonl")));
    let summary_path = unique_path(&database.join(format!("tsk-inspection-{inspected_unix}.json")));
    let deleted = scan.entries.len();
    let summary = crate::tsk::inspect_summary_json(&InspectSummaryInput {
        image_path: &image_path,
        inspected_unix,
        partition_offset,
        partitions: &partitions,
        entries: &entries,
        fls_completed: true,
        warnings: &warnings,
        mmls_log_path: &log_path,
        fls_log_path: &log_path,
        entries_jsonl_path: &entries_jsonl_path,
        volume: crate::card_volume::summary_fields(case_dir, &image_path, partition_offset, stamp)?,
    });
    let mut summary: serde_json::Value =
        serde_json::from_str(&summary).map_err(|err| err.to_string())?;
    summary["reader"] = serde_json::json!(READER);
    summary["deleted_count"] = serde_json::json!(deleted);
    let write = |path: &PathBuf, text: &str| {
        write_text(path, text).map_err(|err| format!("failed to write {}: {err}", path.display()))
    };
    write(&log_path, &log)?;
    write(&entries_jsonl_path, &jsonl)?;
    write(&summary_path, &format!("{summary:#}\n"))?;
    crate::tsk::append_tsk_audit(
        case_dir,
        &format!(
            "{{\"schema_version\":1,\"event\":\"inspect-image-filesystem\",\"reader\":\"{READER}\",\"filesystem\":\"{}\",\"inspected_unix\":{inspected_unix},\"image_path\":\"{}\",\"partition_offset\":{partition_offset},\"partition_count\":{},\"entry_count\":{},\"deleted_count\":{deleted},\"video_candidate_count\":{},\"fls_completed\":true,\"entries_jsonl_path\":\"{}\",\"summary_path\":\"{}\",\"warnings\":{}}}",
            volume.kind().label(),
            json_escape(&image_path.to_string_lossy()),
            partitions.len(),
            entries.len(),
            entries.iter().filter(|entry| entry.video_candidate).count(),
            json_escape(&entries_jsonl_path.to_string_lossy()),
            json_escape(&summary_path.to_string_lossy()),
            crate::audit::json_string_array(&warnings),
        ),
    )?;
    Ok(TskInspectResult {
        image_path,
        inspected_unix,
        partition_offset,
        partitions,
        entries,
        fls_completed: true,
        deleted_unlisted: deleted,
        entries_truncated,
        warnings,
        mmls_log_path: log_path.clone(),
        fls_log_path: log_path,
        entries_jsonl_path,
        summary_path,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fatfs::tests::{Fat32Builder, mp4_bytes};

    /// The listing names folders and files, and a file reads out byte for
    /// byte even when it is stored in two pieces.
    #[test]
    fn a_listed_file_reads_out_without_sleuth_kit() {
        let case = std::env::temp_dir().join(format!("ft-native-image-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&case);
        std::fs::create_dir_all(case.join("db/filesystem")).unwrap();
        std::fs::create_dir_all(case.join("evidence/logs")).unwrap();
        let mut fat = Fat32Builder::new(8, 70_000);
        let (folder, _) = fat.mkdir(2, "EVENT");
        let video = mp4_bytes(3, 9 * 4096 + 17);
        let mut clusters = fat.place(300, 4);
        clusters.extend(fat.place(500, 6));
        for pair in clusters.windows(2) {
            fat.fat_mut()[pair[0] as usize] = pair[1];
        }
        let file = fat.add_file_in(folder, "CLIP.MP4", &video, clusters);
        let gone = fat.add_file(folder, "GONE.MP4", &video);
        fat.delete(&gone, false);
        assert_eq!(file.first, 300);
        let image = case.join("card.img");
        std::fs::write(&image, fat.build()).unwrap();

        let listed = inspect(&case, &image, None, 1000).unwrap();
        assert!(listed_natively(&case));
        assert_eq!(listed.entries.len(), 1, "live files only");
        assert_eq!(listed.deleted_unlisted, 1);
        let summary = std::fs::read_to_string(&listed.summary_path).unwrap();
        let summary: serde_json::Value = serde_json::from_str(&summary).unwrap();
        assert_eq!(summary["deleted_count"], 1);
        assert_eq!(listed.entries[0].path.as_deref(), Some("EVENT/CLIP.MP4"));
        let inode = listed.entries[0].inode.clone().unwrap();
        assert_eq!(listed_files(&case).unwrap()[&inode].runs.len(), 2);
        let out = crate::tsk::recover_inode(
            &case,
            &image,
            &crate::tsk::TskRecoverOptions {
                partition_offset: listed.partition_offset,
                inode,
                output_path: None,
                recover_deleted: false,
                include_slack: false,
                skip_sparse_holes: false,
                icat_bin: "icat".to_string(),
                timeout_secs: None,
                extract: true,
            },
        )
        .unwrap();
        assert!(std::fs::read(&out.output_path).unwrap() == video);
        assert_eq!(out.sha256, crate::sha256::digest_bytes(&video));
        std::fs::remove_dir_all(case).unwrap();
    }
}
