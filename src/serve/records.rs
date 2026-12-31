//! Paged record APIs (/api/records, /api/records-meta) and filesystem-inspection lookup.

use super::*;
use std::collections::{HashMap, VecDeque};

/// PERF-07: one pre-lowercased record, so a search does no per-request
/// `to_lowercase` over every field of every record.
pub(crate) struct SearchRow {
    id: Option<String>,
    fields: Vec<String>,
}

struct SearchIndexEntry {
    case_dir: PathBuf,
    generation: u64,
    overlaid: bool,
    rows: Arc<Vec<SearchRow>>,
}

static SEARCH_INDEX_CACHE: Mutex<Option<SearchIndexEntry>> = Mutex::new(None);

const SEARCH_FIELDS: [&str; 5] = [
    "id",
    "relative_path",
    "source_path",
    "name",
    "original_name",
];

fn build_search_rows(videos: &[serde_json::Value]) -> Vec<SearchRow> {
    videos
        .iter()
        .map(|video| SearchRow {
            id: video.get("id").and_then(|v| v.as_str()).map(str::to_string),
            fields: SEARCH_FIELDS
                .iter()
                .filter_map(|key| video.get(*key).and_then(|v| v.as_str()))
                .map(str::to_lowercase)
                .collect(),
        })
        .collect()
}

/// Lowercased search rows for `videos`, reused while the index generation
/// (index file or live checkpoint changed) is unchanged. Holds one entry —
/// the current case — so memory is bounded by a single index.
pub(crate) fn cached_search_rows(
    case_dir: &Path,
    generation: u64,
    overlaid: bool,
    videos: &[serde_json::Value],
) -> Arc<Vec<SearchRow>> {
    let mut guard = SEARCH_INDEX_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(entry) = guard.as_ref()
        && entry.case_dir == case_dir
        && entry.generation == generation
        && entry.overlaid == overlaid
        && entry.rows.len() == videos.len()
    {
        return Arc::clone(&entry.rows);
    }
    let rows = Arc::new(build_search_rows(videos));
    *guard = Some(SearchIndexEntry {
        case_dir: case_dir.to_path_buf(),
        generation,
        overlaid,
        rows: Arc::clone(&rows),
    });
    rows
}

type FileStamp = Option<(SystemTime, u64)>;

struct FtsCacheEntry {
    case_dir: PathBuf,
    query: String,
    stamp: (FileStamp, FileStamp),
    hit: Option<Arc<crate::case_db::FtsSearchHit>>,
}

/// Each entry holds the full indexed-id set, so keep only a few queries.
pub(crate) const FTS_CACHE_CAPACITY: usize = 8;
static FTS_CACHE: Mutex<VecDeque<FtsCacheEntry>> = Mutex::new(VecDeque::new());

#[cfg(test)]
pub(crate) fn records_fts_cache_len() -> usize {
    FTS_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .len()
}

fn file_stamp(path: &Path) -> FileStamp {
    path.metadata()
        .ok()
        .map(|meta| (meta.modified().unwrap_or(UNIX_EPOCH), meta.len()))
}

/// The case DB changes through the main file or (WAL mode) its `-wal`
/// sidecar, so both feed the cache key.
fn case_db_stamp(case_dir: &Path) -> (FileStamp, FileStamp) {
    let db = crate::case_db::case_db_path(case_dir);
    let mut wal = db.clone().into_os_string();
    wal.push("-wal");
    (file_stamp(&db), file_stamp(Path::new(&wal)))
}

/// [`crate::case_db::fts_search_video_ids`] memoized by (case, query, DB
/// stamp), LRU-bounded. Errors are not cached.
pub(crate) fn cached_fts_search(
    case_dir: &Path,
    query: &str,
) -> Option<Arc<crate::case_db::FtsSearchHit>> {
    let stamp = case_db_stamp(case_dir);
    {
        let mut cache = FTS_CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(position) = cache
            .iter()
            .position(|e| e.case_dir == case_dir && e.query == query && e.stamp == stamp)
        {
            let entry = cache.remove(position)?;
            let hit = entry.hit.clone();
            cache.push_back(entry);
            return hit;
        }
    }
    let hit = crate::case_db::fts_search_video_ids(case_dir, query)
        .ok()?
        .map(Arc::new);
    let mut cache = FTS_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    cache.retain(|e| !(e.case_dir == case_dir && e.query == query));
    cache.push_back(FtsCacheEntry {
        case_dir: case_dir.to_path_buf(),
        query: query.to_string(),
        stamp,
        hit: hit.clone(),
    });
    while cache.len() > FTS_CACHE_CAPACITY {
        cache.pop_front();
    }
    hit
}

/// B9: the serialized `audioLevels` map for one case, valid while the
/// audio lane, the index generation and `db/videos.jsonl` are unchanged.
struct AudioLevelsCacheEntry {
    case_dir: PathBuf,
    key: (String, u64, FileStamp),
    json: Arc<String>,
}

/// A few cases (a reopened previous case stays warm); each entry is one
/// serialized map.
const AUDIO_LEVELS_CACHE_CAPACITY: usize = 4;
static AUDIO_LEVELS_CACHE: Mutex<VecDeque<AudioLevelsCacheEntry>> = Mutex::new(VecDeque::new());

#[cfg(test)]
thread_local! {
    /// How often this thread computed the map (cache misses).
    pub(crate) static AUDIO_LEVELS_COMPUTED: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

/// The compact `audioLevels` JSON (plan §2.4) bound to the current index,
/// as text. Rows come from the shared parsed index (no re-read of
/// `videos.jsonl`, no re-parse of nested ffprobe JSON) — the jsonl is read
/// only while no `video_index.json` exists yet. Cached by (audio lane
/// stamp, index generation, jsonl stamp); errors are never cached.
pub(crate) fn cached_audio_levels_json(
    state: &SharedState,
    case_dir: &Path,
) -> Result<Arc<String>, String> {
    // R5 (P8): every sound lane (a damaged lane continues in a new file)
    // and the keyring fingerprint are part of the key, so a new lane or a
    // key change refreshes the map.
    let key = (
        crate::audio_level::levels_cache_key(case_dir),
        index_generation(state, case_dir),
        file_stamp(&case_dir.join("db/videos.jsonl")),
    );
    if let Some(entry) = AUDIO_LEVELS_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .find(|entry| entry.case_dir == case_dir && entry.key == key)
    {
        return Ok(Arc::clone(&entry.json));
    }
    #[cfg(test)]
    AUDIO_LEVELS_COMPUTED.with(|count| count.set(count.get() + 1));
    let rows: Vec<crate::audio_level::IndexRow> = match cached_index(state, case_dir) {
        Ok(index) => match index.get("videos").and_then(|v| v.as_array()) {
            Some(videos) => videos
                .iter()
                .filter_map(crate::audio_level::IndexRow::from_json)
                .collect(),
            None => crate::audio_level::read_index(case_dir)?,
        },
        Err(_) => crate::audio_level::read_index(case_dir)?,
    };
    let logged = crate::audio_level::latest_logged_results(case_dir)?;
    let levels = crate::audio_level::apply_levels(&rows, &logged);
    let json = Arc::new(crate::audio_level::audio_levels_json(&levels).to_string());
    let mut cache = AUDIO_LEVELS_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    cache.retain(|entry| entry.case_dir != case_dir);
    cache.push_back(AudioLevelsCacheEntry {
        case_dir: case_dir.to_path_buf(),
        key,
        json: Arc::clone(&json),
    });
    while cache.len() > AUDIO_LEVELS_CACHE_CAPACITY {
        cache.pop_front();
    }
    Ok(json)
}

struct ThumbListing {
    case_dir: PathBuf,
    dir_mtime: SystemTime,
    stems: Arc<Vec<String>>,
}

static THUMB_LISTING_CACHE: Mutex<Option<ThumbListing>> = Mutex::new(None);

/// Sorted `review/thumbs/*.jpg` stems, cached by the directory's mtime
/// (PERF-05). A listing taken within 2 s of the directory's last change is
/// not cached: filesystems with coarse mtime could otherwise hide a file
/// added in the same tick.
pub(crate) fn cached_thumb_stems(case_dir: &Path) -> Arc<Vec<String>> {
    let dir = case_dir.join("review/thumbs");
    let mtime = dir.metadata().ok().and_then(|m| m.modified().ok());
    if let Some(mtime) = mtime
        && let Some(entry) = THUMB_LISTING_CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
        && entry.case_dir == case_dir
        && entry.dir_mtime == mtime
    {
        return Arc::clone(&entry.stems);
    }
    let mut stems: Vec<String> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("jpg")
                && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
            {
                stems.push(stem.to_string());
            }
        }
    }
    stems.sort();
    let stems = Arc::new(stems);
    let settled = mtime.is_some_and(|m| {
        SystemTime::now()
            .duration_since(m)
            .is_ok_and(|age| age > Duration::from_secs(2))
    });
    if let (Some(mtime), true) = (mtime, settled) {
        *THUMB_LISTING_CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(ThumbListing {
            case_dir: case_dir.to_path_buf(),
            dir_mtime: mtime,
            stems: Arc::clone(&stems),
        });
    }
    stems
}

/// `GET /api/records?offset=0&limit=500&q=foo` — paged slice of the case
/// video index so the reviewer UI does not have to parse one giant inline
/// JSON block for a large case. `q` is a case-insensitive substring match
/// over id/paths/name; the JSON index stays the shape authority so the
/// API can never drift from what the viewer renders offline.
/// Returns the parsed `db/video_index.json`, shared via `Arc` (PERF-01).
/// The global state lock is held only to look up / store the cache entry —
/// never while reading, parsing or filtering — so a large index no longer
/// stalls every other endpoint, and a page fetch costs one `Arc` clone
/// instead of a deep copy of the whole document.
pub(crate) fn cached_index(
    state: &SharedState,
    case_dir: &Path,
) -> Result<Arc<serde_json::Value>, String> {
    let index_path = case_dir.join("db/video_index.json");
    let index_error = |err: std::io::Error| {
        if err.kind() == std::io::ErrorKind::NotFound {
            "no case index yet".to_string()
        } else {
            format!("{}: {err}", index_path.display())
        }
    };
    let meta = index_path
        .metadata()
        .or_else(|_| {
            // Same swap window as the read below.
            std::thread::sleep(std::time::Duration::from_millis(50));
            index_path.metadata()
        })
        .map_err(index_error)?;
    let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
    let len = meta.len();
    if let Some(cache) = &state_lock(state).index_cache
        && cache.path == index_path
        && cache.mtime == mtime
        && cache.len == len
    {
        return Ok(Arc::clone(&cache.value));
    }
    // The file exists: a failed read is the moment another process swaps
    // it (Windows refuses opens during the replace) — read again shortly
    // instead of telling the viewer there is no index.
    let mut read = crate::util::read_to_string(&index_path);
    for _ in 0..4 {
        if read.is_ok() || !index_path.is_file() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
        read = crate::util::read_to_string(&index_path);
    }
    let text = read.map_err(index_error)?;
    let value = Arc::new(
        serde_json::from_str::<serde_json::Value>(&text)
            .map_err(|_| "case index is not valid JSON")?,
    );
    if !value["videos"].is_array() {
        return Err("case index: videos must be an array".into());
    }
    state_lock(state).index_cache = Some(IndexCache {
        path: index_path,
        mtime,
        len,
        value: Arc::clone(&value),
    });
    Ok(value)
}

/// Path of the in-flight scan checkpoint (`scan_folder` appends one
/// verbatim record line per processed file; deleted when the run ends).
pub(crate) fn scan_progress_path(case_dir: &Path) -> PathBuf {
    case_dir.join("db/scan-progress.jsonl")
}

/// Current index generation for `case_dir` (UX-02). Stats the index and
/// the live checkpoint and bumps `JobState::index_generation` whenever
/// either changed since the last call, so the counter only ever grows and
/// any reader comparing two values sees "changed" exactly when the data
/// a live page would return changed. The state lock is held only for the
/// compare-and-bump, never across filesystem calls.
pub(crate) fn index_generation(state: &SharedState, case_dir: &Path) -> u64 {
    let stat = |path: PathBuf| {
        path.metadata()
            .ok()
            .filter(|meta| meta.is_file())
            .map(|meta| (meta.modified().unwrap_or(UNIX_EPOCH), meta.len()))
    };
    let fingerprint = IndexFingerprint {
        case_dir: case_dir.to_path_buf(),
        index: stat(case_dir.join("db/video_index.json")),
        progress: stat(scan_progress_path(case_dir)),
    };
    let mut guard = state_lock(state);
    if guard.index_fingerprint.as_ref() != Some(&fingerprint) {
        guard.overlay_cache = None;
        guard.index_generation = guard.index_generation.wrapping_add(1);
        guard.index_fingerprint = Some(fingerprint);
    }
    guard.index_generation
}

/// Records from a live scan checkpoint. The header line (it carries a
/// `checkpoint` key) is skipped; a line that does not parse — normally
/// only the torn last line of a write in progress — is counted, never
/// silently dropped, so the caller can report it.
fn read_live_checkpoint(case_dir: &Path) -> Result<(Vec<serde_json::Value>, usize), String> {
    let path = scan_progress_path(case_dir);
    let read =
        || crate::util::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()));
    let mut text = read()?;
    if !text.ends_with('\n')
        && text
            .lines()
            .next_back()
            .is_some_and(|line| serde_json::from_str::<serde_json::Value>(line).is_err())
    {
        std::thread::sleep(std::time::Duration::from_millis(30));
        text = read()?;
    }
    let mut records = Vec::new();
    let mut skipped = 0usize;
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        match serde_json::from_str::<serde_json::Value>(line) {
            Ok(value) if value.get("checkpoint").is_some() => {}
            Ok(value) if value.is_object() && value.get("id").is_some() => records.push(value),
            _ => skipped += 1,
        }
    }
    Ok((records, skipped))
}

/// [`read_live_checkpoint`] memoized by path+mtime+len (NICE): a poll
/// against an unchanged checkpoint costs one `stat` and an `Arc` clone.
/// Like [`cached_index`], the state lock is never held while reading.
type LiveRows = (Arc<Vec<serde_json::Value>>, usize);
#[cfg(test)]
pub(crate) fn cached_live_checkpoint(state: &SharedState, case_dir: &Path) -> LiveRows {
    checked_live_checkpoint(state, case_dir).unwrap()
}

fn checked_live_checkpoint(state: &SharedState, case_dir: &Path) -> Result<LiveRows, String> {
    let path = scan_progress_path(case_dir);
    let meta = match path.metadata() {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((Arc::new(Vec::new()), 0)),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
    let len = meta.len();
    if let Some(cache) = &state_lock(state).live_cache
        && cache.path == path
        && cache.mtime == mtime
        && cache.len == len
    {
        return Ok((Arc::clone(&cache.records), cache.skipped));
    }
    let (records, skipped) = read_live_checkpoint(case_dir)?;
    let records = Arc::new(records);
    state_lock(state).live_cache = Some(LiveCache {
        path,
        mtime,
        len,
        records: Arc::clone(&records),
        skipped,
    });
    Ok((records, skipped))
}

/// Overlays live checkpoint records on the index list: a record whose id
/// (or, failing that, source path) is already indexed replaces it in
/// place — order and offsets stay stable for the pager — and unknown
/// records (a first scan still running) are appended in checkpoint order.
pub(crate) fn overlay_live_records(
    base: &[serde_json::Value],
    live: Vec<serde_json::Value>,
) -> Vec<serde_json::Value> {
    let key_of = |video: &serde_json::Value, field: &str| {
        if field == "source_path"
            && let Some(raw) = video["source_path_raw_hex"].as_str()
        {
            return Some(format!("\0{raw}"));
        }
        video
            .get(field)
            .and_then(|v| v.as_str())
            .map(str::to_string)
    };
    #[cfg(test)]
    OVERLAY_CALLS.with(|n| n.set(n.get() + 1));
    let mut merged: Vec<serde_json::Value> = base.to_vec();
    let mut by_id: HashMap<String, usize> = HashMap::new();
    let mut by_path: HashMap<String, usize> = HashMap::new();
    for (position, video) in merged.iter().enumerate() {
        if let Some(id) = key_of(video, "id") {
            by_id.insert(id, position);
        }
        if let Some(path) = key_of(video, "source_path") {
            by_path.insert(path, position);
        }
    }
    for record in live {
        let position = key_of(&record, "id")
            .and_then(|id| by_id.get(&id).copied())
            .or_else(|| key_of(&record, "source_path").and_then(|p| by_path.get(&p).copied()));
        match position {
            Some(position) => merged[position] = record,
            None => {
                let position = merged.len();
                if let Some(id) = key_of(&record, "id") {
                    by_id.insert(id, position);
                }
                if let Some(path) = key_of(&record, "source_path") {
                    by_path.insert(path, position);
                }
                merged.push(record);
            }
        }
    }
    merged
}

pub(crate) fn api_records(request: &Request, state: &SharedState) -> String {
    // A recover/carve job keeps the review phase (it may be
    // `review-partial`) but is not the scan pipeline: its busy never makes
    // a leftover checkpoint live.
    let (case_dir, phase, busy, binding) = {
        let guard = state_lock(state);
        let case_job_running = guard
            .case_job
            .as_ref()
            .is_some_and(|job| job.state == "running");
        (
            guard.case_dir.clone(),
            guard.phase,
            guard.busy && !case_job_running,
            guard.case_binding(),
        )
    };
    let Some(case_dir) = case_dir else {
        return "{\"ok\":false,\"error\":\"no case open\"}".to_string();
    };
    // UX-02: `live=1` while the pipeline is still producing data overlays
    // the scan checkpoint on the (possibly hash-less) index so the viewer
    // sees enriched records as they land. Outside those phases the
    // checkpoint is a leftover of an interrupted run and is ignored —
    // including in `review-partial` without an active job (an index-only
    // case opened via /api/open-case, or phase 2 cancelled/failed): a
    // dead run's checkpoint must not be presented as live data.
    let live_phase = busy && matches!(phase, "running" | "review-partial");
    let live = live_phase && query_value(&request.query, "live").as_deref() == Some("1");
    let generation = index_generation(state, &case_dir);
    // Index-only version for the strict (non-live) pager: a restart is
    // warranted when the index file itself changed, not merely because a
    // checkpoint line was appended.
    let etag = case_dir
        .join("db/video_index.json")
        .metadata()
        .ok()
        .map(|meta| {
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            format!("{mtime}-{}", meta.len())
        });
    let index = match cached_index(state, &case_dir) {
        Ok(index) => Some(index),
        // A first scan still running has no index yet — the checkpoint
        // alone is the live list.
        Err(err)
            if err == "no case index yet" && live && scan_progress_path(&case_dir).is_file() =>
        {
            None
        }
        Err(err) if err == "no case index yet" && !live_phase => {
            return api_err("db/video_index.json 파일이 없습니다");
        }
        Err(err) => return api_err(&err),
    };
    let empty = Vec::new();
    let base = index
        .as_ref()
        .and_then(|index| index.get("videos"))
        .and_then(|v| v.as_array())
        .unwrap_or(&empty);
    let (live_records, live_skipped) = if live {
        match checked_live_checkpoint(state, &case_dir) {
            Ok(pair) => pair,
            Err(e) => return api_err(&e),
        }
    } else {
        (Arc::new(Vec::new()), 0)
    };
    let live_count = live_records.len();
    let overlaid;
    let videos: &Vec<serde_json::Value> = if live && live_count > 0 {
        let cached = state_lock(state)
            .overlay_cache
            .as_ref()
            .filter(|(g, _)| *g == generation)
            .map(|(_, rows)| Arc::clone(rows));
        overlaid = cached.unwrap_or_else(|| {
            let merged = Arc::new(overlay_live_records(base, (*live_records).clone()));
            let mut guard = state_lock(state);
            if guard.index_generation == generation {
                guard.overlay_cache = Some((generation, Arc::clone(&merged)));
            }
            merged
        });
        &overlaid
    } else {
        base
    };
    let query = query_value(&request.query, "q")
        .filter(|q| !q.is_empty())
        .map(|q| q.to_lowercase());
    // FTS5 trigram index accelerates the same substring contract for
    // DB-indexed records; `None` (no db, short query, or any error)
    // falls back to the full substring scan rather than returning an
    // honest-but-wrong empty set. Results are cached per (query, DB
    // stamp) so paging through a result set does not reopen the DB.
    let fts = query
        .as_deref()
        .and_then(|q| cached_fts_search(&case_dir, q));
    let rows = query
        .as_ref()
        .map(|_| cached_search_rows(&case_dir, generation, live && live_count > 0, videos));
    let matched_index = |position: usize| -> bool {
        let (Some(q), Some(rows)) = (query.as_deref(), rows.as_ref()) else {
            return true;
        };
        let row = &rows[position];
        let substring_match = || row.fields.iter().any(|text| text.contains(q));
        if let Some(hit) = &fts {
            let (hits, indexed) = &**hit;
            return match row.id.as_deref() {
                Some(id) if hits.contains(id) => true,
                // Indexed in the db but not in FTS results = no match;
                // anything else (carved/filesystem records outside the
                // videos table) still gets the substring contract.
                Some(id) if indexed.contains(id) => false,
                _ => substring_match(),
            };
        }
        substring_match()
    };
    let offset = query_value(&request.query, "offset")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let limit = query_value(&request.query, "limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(500)
        .clamp(1, 5000);
    let mut page = Vec::new();
    let mut total = 0;
    if query.is_none() {
        total = videos.len();
        page.extend(videos.iter().skip(offset).take(limit).cloned());
    } else {
        for (position, video) in videos.iter().enumerate() {
            if matched_index(position) {
                if total >= offset && page.len() < limit {
                    page.push(video.clone());
                }
                total += 1;
            }
        }
    }
    serde_json::json!({
        "ok": true,
        "caseBinding":binding,
        "total": total,
        "offset": offset,
        "videos": page,
        "generation": generation,
        "etag": etag,
        "live": live,
        "phase": phase,
        "live_records": live_count,
        "live_skipped": live_skipped,
    })
    .to_string()
}

/// `GET /api/records-meta` — the non-record half of the viewer data
/// bundle (manifest, logs, thumbs map, annotations, deepfake reports) so
/// the paged API can fully replace the inline `__FRAMETRACE_DATA__`
/// payload when the viewer is served over the workstation.
pub(crate) fn api_records_meta(state: &SharedState) -> String {
    let (dir, binding) = {
        let guard = state_lock(state);
        (guard.case_dir.clone(), guard.case_binding())
    };
    let Some(case_dir) = dir else {
        return "{\"ok\":false,\"error\":\"no case open\"}".to_string();
    };
    let index = cached_index(state, &case_dir);
    if let Err(e) = &index
        && e != "no case index yet"
    {
        return api_err(e);
    }
    let media = || review_media(&case_dir, index.as_deref().ok());
    // The proxy audit lane and output receipts can be checked independently
    // of the other lanes. Keep one index snapshot for both halves.
    thread::scope(|scope| {
        let worker = if case_dir.join("artifacts/proxies/proxy-log.jsonl").is_file() {
            thread::Builder::new().spawn_scoped(scope, media).ok()
        } else {
            None
        };
        records_meta(state, &case_dir, binding, index.as_deref().ok(), || {
            worker.map_or_else(media, |job| job.join().expect("review media worker"))
        })
    })
}

struct ReviewMedia {
    fls_entries: Vec<serde_json::Value>,
    thumbs: serde_json::Map<String, serde_json::Value>,
    proxies: Vec<String>,
    proxy_paths: serde_json::Map<String, serde_json::Value>,
}

fn review_media(case_dir: &Path, index: Option<&serde_json::Value>) -> ReviewMedia {
    use crate::video_export::ReviewThumbnail;

    // R5-S15: per-record proxy paths (the viewer uses only these).
    let mut sources = crate::media_receipt::ReviewSources::default();
    let names = crate::artifacts::viewer_proxy_names(case_dir, index, &mut sources);
    let proxy_paths = record_proxy_paths(case_dir, index, &names);
    let mut fls_entries: Vec<serde_json::Value> =
        match crate::lazy_extract::viewer_listing(case_dir) {
            Ok(text) => text
                .lines()
                .filter_map(|line| serde_json::from_str(line).ok())
                .collect(),
            Err(error) => vec![serde_json::json!({"kind":"recovery-warning","message":error})],
        };
    fls_entries.extend(crate::recovery_scan::viewer_candidates(case_dir));
    // Same thumb mapping the bundle generator emits: review/thumbs/<id>.jpg
    // relative to the served viewer page.
    let mut thumbs = serde_json::Map::new();
    let by_id: HashMap<_, _> = index
        .and_then(|v| v["videos"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|row| Some((row["id"].as_str()?, row)))
        .collect();
    let read_outs = crate::read_out::ReadOuts::load(case_dir);
    let mut withheld = 0;
    for stem in cached_thumb_stems(case_dir).iter() {
        if read_outs.foreign(stem) {
            continue;
        }
        if let Some(row) = by_id.get(stem.as_str()) {
            let picture = case_dir.join("review/thumbs").join(format!("{stem}.jpg"));
            match crate::video_export::review_thumbnail(row, &picture, &mut sources) {
                ReviewThumbnail::Current => {}
                ReviewThumbnail::Stale => continue,
                // Asking ffprobe for each would hold the page up. The page
                // requests a new picture (`/api/thumb`) while the source is
                // connected.
                ReviewThumbnail::TrackUnknown => {
                    if !crate::model::record_os_path(row).is_some_and(|path| path.is_file()) {
                        withheld += 1;
                    }
                    continue;
                }
            }
        }
        thumbs.insert(
            stem.clone(),
            serde_json::Value::String(format!("thumbs/{stem}.jpg")),
        );
    }
    if let Some(message) = sources.warning() {
        fls_entries.push(serde_json::json!({"kind":"recovery-warning","message":message}));
    }
    if withheld > 0 {
        let message = crate::video_export::withheld_thumbnails_note(withheld);
        fls_entries.push(serde_json::json!({"kind":"recovery-warning","message":message}));
    }
    // Proxies already on disk so the viewer can prefer them for
    // browser-unplayable containers without a redundant generate pass.
    let proxies = crate::artifacts::proxy_paths(&case_dir.join("artifacts/proxies"), &names);
    ReviewMedia {
        fls_entries,
        thumbs,
        proxies,
        proxy_paths,
    }
}

fn records_meta(
    state: &SharedState,
    case_dir: &Path,
    binding: String,
    index: Option<&serde_json::Value>,
    load_media: impl FnOnce() -> ReviewMedia,
) -> String {
    let read_json = |path: PathBuf| -> serde_json::Value {
        crate::util::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or(serde_json::Value::Null)
    };
    // The scan object minus the (paged) videos array — built from the
    // shared index cache so the (large) videos array is neither re-parsed
    // nor cloned here.
    let scan = match index {
        Some(serde_json::Value::Object(map)) => {
            let mut scan: serde_json::Map<String, serde_json::Value> = map
                .iter()
                .filter(|(key, _)| key.as_str() != "videos")
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            scan.insert("videos".to_string(), serde_json::Value::Array(Vec::new()));
            // The pages of rows are cached by the index alone.
            let read_outs = crate::read_out::ReadOuts::load(case_dir);
            let mut read_outs = read_outs.to_json();
            super::moved::explain(case_dir, &map["videos"], &mut read_outs);
            scan.insert("read_outs".to_string(), read_outs);
            serde_json::Value::Object(scan)
        }
        Some(other) => other.clone(),
        None => serde_json::Value::Null,
    };
    // `{marks, tags, revisions, writers}` — the object make-review embeds
    // plus `writers` (which window wrote each current revision, §10.2). A
    // read failure is reported inside the object (empty lists plus
    // `error`) rather than silently presented as "no annotations".
    let annotations = crate::case_db::review_annotations_value_with_writers(case_dir)
        .unwrap_or_else(|err| {
            serde_json::json!({
                "marks": [],
                "tags": [],
                "revisions": {},
                "writers": {},
                "error": err,
            })
        });
    // Plan §2.4: the measured-sound map, already bound to the current index
    // bytes (a measurement of other bytes is `stale`). A read failure is
    // reported beside an empty map, never presented as "nothing measured".
    let (audio_levels, audio_levels_error) = match cached_audio_levels_json(state, case_dir) {
        Ok(json) => (json, None),
        Err(err) => (Arc::new("{}".to_string()), Some(err)),
    };
    // U2: every joinLog entry carries the derived record's `record_id`
    // (`join:<first 16 hex of output_sha256>`), also for entries logged
    // before the field existed.
    // R9 P3 (contract with the viewer, track U): every log array entry is
    // read through `audit::read_lane_rows` and carries `trust` — "auth"
    // (authenticated here), "sc" (self-consistency only), "unauth" (keys
    // held here and not authenticated, or past a chain break; with a
    // `trust_note`), "pc:<key id>" (another PC's key — check it there).
    // Only "auth"/"sc" entries may be shown as confirmed / derived
    // results. `logChains` carries each lane's status for the same arrays.
    let mut log_chains = serde_json::Map::new();
    // R19 I2: the anomaly lane's `withheld` verdict from the very read its
    // rows come from (never a second read: a scan in between made the two
    // disagree; an unreadable lane is `unreadable`, not re-read).
    let mut anomaly_withheld = serde_json::Value::Null;
    // R20 I1: and the head, from that same read.
    let mut anomaly_head = serde_json::Value::Null;
    let mut lane_values = |name: &str, path: PathBuf| -> Vec<serde_json::Value> {
        let rel = path
            .strip_prefix(case_dir)
            .map(|rel| rel.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        let lane = crate::audit::read_lane_rows(&path);
        if name == "anomalyLog" {
            anomaly_withheld = crate::report::anomaly_lane_read_withheld_json(&lane);
            anomaly_head = crate::report::anomaly_head_check(case_dir, &lane)
                .to_json_in(crate::report::HeadLane::Anomaly);
        }
        match lane {
            Ok(lane) => {
                log_chains.insert(name.to_string(), lane.chain_json(&rel));
                lane.values_with_trust()
            }
            Err(err) => {
                log_chains.insert(
                    name.to_string(),
                    serde_json::json!({"path": rel, "status": "unreadable", "detail": err}),
                );
                Vec::new()
            }
        }
    };
    let join_log: Vec<serde_json::Value> = lane_values(
        "joinLog",
        case_dir
            .join(crate::join::JOINED_DIR)
            .join(crate::join::LOG_FILE),
    )
    .into_iter()
    .map(crate::join::with_record_id)
    .collect();
    let carve_log = lane_values(
        "carveLog",
        case_dir.join("artifacts/carved/carve-log.jsonl"),
    );
    let filesystem_log = lane_values(
        "filesystemLog",
        case_dir.join("evidence/logs/tsk-audit.jsonl"),
    );
    let validation_log = lane_values(
        "validationLog",
        case_dir.join("evidence/logs/validation-log.jsonl"),
    );
    let anomaly_log = lane_values(
        "anomalyLog",
        case_dir.join("evidence/logs/anomaly-log.jsonl"),
    );
    // R16 I2 (track U): the sign-off lane's head against the anomaly lane
    // — the same check the report's anomaly "현재 결과" uses
    // (`{status, reason_code, withhold_reason, detail}`); the viewer's
    // anomaly badge withholds / warns on it.
    // R18 I2 (P9, track U): `withheld` — the report's lane rules (an entry
    // this PC cannot use after the newest usable marker or inside its run,
    // a repair after it, an unmarked newer run), computed by the one shared
    // function from the very `anomalyLog` rows sent here: `null`, or
    // `{reason_code, codes, reason}`. A P7-superseded finding is then never
    // silently missing from a "current" count. R19 I2: computed in
    // `lane_values` from the same read as `anomalyLog`.
    let withheld = anomaly_withheld;
    log_chains.insert(
        "anomaly".to_string(),
        serde_json::json!({
            "head": anomaly_head,
            "withheld": withheld,
        }),
    );
    let ReviewMedia {
        mut fls_entries,
        thumbs,
        proxies,
        proxy_paths,
    } = load_media();
    fls_entries.extend(
        super::moved::carved_warnings(case_dir, &carve_log)
            .into_iter()
            .map(|message| serde_json::json!({"kind": "recovery-warning", "message": message})),
    );
    let body = serde_json::json!({
        "ok": true,
        "caseBinding":binding,
        "manifest": read_json(case_dir.join("case.json")),
        // The viewer absolutizes relative carve/recovery artifact paths
        // against this — same field name as the standalone data bundle.
        "caseDir": crate::audit::path_string(case_dir),
        "scan": scan,
        "carveLog": carve_log,
        "filesystemLog": filesystem_log,
        "validationLog": validation_log,
        "anomalyLog": anomaly_log,
        "logChains": log_chains,
        "flsEntries": fls_entries,
        "thumbs": thumbs,
        "annotations": annotations,
        "deepfake": crate::deepfake::collect_reports(case_dir),
        "telemetry": crate::telemetry::collect_reports(case_dir),
        "proxies": proxies,
        // R5-S15 (contract with the viewer, U16): `{record id: proxy path}`.
        "proxy_paths": proxy_paths,
        // Plan §1.8: one entry per completed lossless join (derived records).
        "joinLog": join_log,
        "audioLevelsError": audio_levels_error,
    });
    // `audioLevels` (up to ~6 MB for 100k records) is spliced in as the
    // cached text instead of being cloned into the body value.
    let mut text = serde_json::to_string(&body).unwrap_or_else(|_| "{\"ok\":false}".to_string());
    if text.ends_with('}') {
        text.pop();
        text.push_str(",\"audioLevels\":");
        text.push_str(&audio_levels);
        text.push('}');
    }
    text
}

/// R5-S15: the cached proxy of every viewer record that has one,
/// `{record id: absolute proxy path}`, decided here so the viewer never
/// guesses from file names (P9: a name-prefix guess gave a legacy carve id
/// — reused across carve runs — another run's proxy). Record ids are the
/// viewer's own: indexed `vid_*`, carved `id` (else the logged
/// `output_path`), `inode:<partition offset>:<inode or output_path>` for
/// recovered files, and the join log's `record_id`.
///
/// A path-free `proxy_<sanitized id>_<hash8>[_NNN].mp4` (D5) counts only
/// when `hash8` is that record's source path hash (the canonical spelling
/// the proxy generator hashed, or the spelling as logged); a pre-D5
/// `<sanitized id or path>_proxy_*.mp4` has no hash and matches by name
/// as before. The newest match wins. Runs outside the state lock.
fn record_proxy_paths(
    case_dir: &Path,
    index: Option<&serde_json::Value>,
    names: &[String],
) -> serde_json::Map<String, serde_json::Value> {
    let mut out = serde_json::Map::new();
    let dir = case_dir.join("artifacts/proxies");

    if names.is_empty() {
        return out;
    }
    let inventory = crate::artifacts::ProxyInventory::new(names);
    let mut consider =
        |id: &str, source: Option<PathBuf>, logged_path: Option<&str>, ambiguous: bool| {
            if !id.is_empty()
                && !out.contains_key(id)
                && let Some(name) = inventory.lookup(id, source.as_deref(), logged_path, ambiguous)
            {
                out.insert(
                    id.to_owned(),
                    crate::audit::path_string(&dir.join(name)).into(),
                );
            }
        };
    let text = |value: &serde_json::Value, key: &str| {
        value
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    };
    // R9 P3: only entries usable here map a record to a proxy.
    let read_lines = |rel: &str| -> Vec<serde_json::Value> {
        crate::audit::read_lane_rows(&case_dir.join(rel))
            .map(|lane| lane.usable_values())
            .unwrap_or_default()
    };
    if let Some(videos) = index
        .and_then(|index| index.get("videos"))
        .and_then(serde_json::Value::as_array)
    {
        for video in videos {
            if let Some(id) = text(video, "id") {
                let source = crate::model::record_os_path(video);
                consider(&id, source, None, false);
            }
        }
    }
    // Select the latest usable generation before looking for a proxy.
    // Never fall through to an older source when the latest has none.
    let carved = read_lines("artifacts/carved/carve-log.jsonl");
    let mut counts = HashMap::new();
    for item in &carved {
        if let Some(id) = text(item, "id") {
            *counts.entry(id).or_insert(0usize) += 1;
        }
    }
    let mut seen = std::collections::HashSet::new();
    for item in carved.into_iter().rev() {
        let output = text(&item, "output_path");
        let Some(id) = text(&item, "id")
            .filter(|id| !id.is_empty())
            .or_else(|| output.clone())
        else {
            continue;
        };
        if !seen.insert(id.clone()) {
            continue;
        }
        let source = output
            .as_deref()
            .map(|path| crate::util::resolve_case_artifact_path(case_dir, path));
        consider(
            &id,
            source,
            output.as_deref(),
            counts.get(&id).copied().unwrap_or_default() > 1,
        );
    }
    for item in read_lines("evidence/logs/tsk-audit.jsonl") {
        if text(&item, "event").as_deref() != Some("recover-inode") {
            continue;
        }
        let Some(output) = text(&item, "output_path").filter(|path| !path.is_empty()) else {
            continue;
        };
        let id = crate::tsk::recovered_record_id(&item);
        let source = crate::util::resolve_case_artifact_path(case_dir, &output);
        consider(&id, Some(source), Some(&output), false);
    }
    for item in read_lines(&format!(
        "{}/{}",
        crate::join::JOINED_DIR,
        crate::join::LOG_FILE
    )) {
        let item = crate::join::with_record_id(item);
        let (Some(id), Some(output)) = (text(&item, "record_id"), text(&item, "output_path"))
        else {
            continue;
        };
        let source = crate::util::resolve_case_artifact_path(case_dir, &output);
        consider(&id, Some(source), Some(&output), false);
    }
    out
}

/// Newest `db/filesystem/tsk-inspection-*.json` summary — carries the
/// image path and auto-selected partition offset the recover step needs.
pub(crate) fn newest_tsk_inspection(case_dir: &Path) -> Option<(PathBuf, u64)> {
    let path = std::fs::read_dir(case_dir.join("db/filesystem"))
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("tsk-inspection-") && name.ends_with(".json"))
        })
        .max()?;
    let text = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let image = value.get("image_path")?.as_str()?;
    let offset = value.get("partition_offset")?.as_u64()?;
    Some((PathBuf::from(image), offset))
}

#[cfg(test)]
#[path = "tests_r18_records.rs"]
mod tests_r18_records;

#[cfg(test)]
#[path = "tests_r19_records.rs"]
mod tests_r19_records;

#[cfg(test)]
thread_local! { pub(super) static OVERLAY_CALLS:std::cell::Cell<usize>=const{std::cell::Cell::new(0)}; }
