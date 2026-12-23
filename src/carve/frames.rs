use super::*;
use crate::frame_carve::{FootageScanner, FrameRun};
use crate::video_repair::{AvccProbe, reference_config};

/// Regions too small for a run worth carving.
const MIN_REGION_BYTES: u64 = 16 * 1024;

/// Frame runs without any file header (a deleted MP4 or AVI whose first
/// cluster was reused) in the `regions` no carved file claims.
pub(super) fn headerless_runs(
    source: &Path,
    case_dir: &Path,
    regions: &[(u64, u64)],
    progress: Option<&CarveProgress<'_>>,
) -> Result<Vec<FrameRun>, String> {
    let failed = |err: io::Error| format!("failed to read carve source: {err}");
    let reference = reference_config(case_dir).map(|(config, _)| config);
    let total: u64 = regions.iter().map(|(start, end)| end - start).sum();
    let mut done = 0u64;
    let mut file = File::open(source).map_err(failed)?;
    let mut chunk = vec![0u8; CHUNK_SIZE];
    let mut runs = Vec::new();
    for &(start, end) in regions {
        if end - start < MIN_REGION_BYTES {
            done += end - start;
            continue;
        }
        file.seek(SeekFrom::Start(start)).map_err(failed)?;
        let mut scanner = FootageScanner::new(reference.as_ref().map(AvccProbe::new), start);
        let mut left = end - start;
        while left > 0 {
            let take = left.min(CHUNK_SIZE as u64) as usize;
            file.read_exact(&mut chunk[..take]).map_err(failed)?;
            scanner.feed(&chunk[..take]);
            left -= take as u64;
            done += take as u64;
            if let Some(report) = progress
                && done % (64 * CHUNK_SIZE as u64) < take as u64
            {
                report(done, total);
            }
        }
        runs.extend(scanner.finish());
    }
    Ok(runs)
}

/// SHA-256 -> id of the case's indexed videos: a carved copy of one of them
/// is a duplicate, not a recovery.
pub(super) fn indexed_hashes(case_dir: &Path) -> HashMap<String, String> {
    let Ok(text) = std::fs::read_to_string(case_dir.join("db/videos.jsonl")) else {
        return HashMap::new();
    };
    text.lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter_map(|row| {
            let field = |key: &str| Some(row.get(key)?.as_str()?.to_string());
            Some((field("sha256")?.to_ascii_lowercase(), field("id")?))
        })
        .collect()
}
