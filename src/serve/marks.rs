//! Review-mark saves: the import API, the durable queue used while a job
//! holds the case, and the journal of conflicts the queue could not apply.
//!
//! Lock order: `MARKS_GATE`, then the job state lock — never the reverse.

use super::jobs::run_step;
use super::*;

/// Serializes marks applies against the phase-2 steps that hold long case-DB
/// transactions (scan-folder hashing) or read the marks (make-review).
static MARKS_GATE: Mutex<()> = Mutex::new(());

pub(crate) fn marks_gate() -> MutexGuard<'static, ()> {
    MARKS_GATE
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
}

const PENDING_MARKS_DIR: &str = "marks-pending";
/// `<sequence>.applied` beside `<sequence>.json`: see [`retire_queue_file`].
const APPLIED_MARKER_EXTENSION: &str = "applied";

/// The queued bodies still to apply, in arrival order. No folder = nothing
/// queued; a folder that cannot be listed is an error, never an empty queue.
fn pending_marks_files(case_dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut files = queued_files(case_dir)?;
    let mut pending = Vec::new();
    for path in files.drain(..) {
        let marker = applied_marker(&path);
        if !marker
            .try_exists()
            .map_err(|err| format!("{}: {err}", marker.display()))?
        {
            pending.push(path);
        }
    }
    Ok(pending)
}

/// Every queued body on disk, applied ones another program still holds
/// included.
fn queued_files(case_dir: &Path) -> Result<Vec<PathBuf>, String> {
    let dir = case_dir.join(PENDING_MARKS_DIR);
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(format!(
                "저장 대기 폴더를 읽지 못했습니다 ({}): {err}",
                dir.display()
            ));
        }
    };
    let mut files = Vec::new();
    for entry in entries {
        let path = entry.map_err(|e| format!("{}: {e}", dir.display()))?.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let meta = path
            .symlink_metadata()
            .map_err(|e| format!("{}: {e}", path.display()))?;
        if !meta.is_file() {
            return Err(format!("invalid pending file {}", path.display()));
        }
        if meta.len() > 0 {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

/// Arrival sequence of a queued file (`<digits>.json`), if its name is one.
fn queued_sequence(path: &Path) -> Option<u128> {
    path.file_stem()?.to_str()?.parse::<u128>().ok()
}

/// R4-B10: process-wide high-water mark of queue sequence numbers.
static QUEUE_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Claims the next queue file name in `dir` and returns it. Names are a
/// monotonic sequence — strictly above every queued file already present
/// (also those named by a wall clock in older builds) and above every name
/// this process handed out — and are claimed with `create_new`, so neither
/// a clock step backwards nor two saves in the same instant can reorder
/// or overwrite queued marks. The caller replaces the empty claim with the
/// body atomically. Callers hold the marks gate.
pub(crate) fn claim_queue_file(dir: &Path) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let on_disk = std::fs::read_dir(dir)?
        .flatten()
        .filter_map(|entry| queued_sequence(&entry.path()))
        .max()
        .unwrap_or(0);
    let mut next = on_disk
        .max(u128::from(QUEUE_SEQUENCE.load(Ordering::SeqCst)))
        .saturating_add(1);
    for _ in 0..1024 {
        let path = dir.join(format!("{next:032}.json"));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(_) => {
                QUEUE_SEQUENCE.fetch_max(u64::try_from(next).unwrap_or(u64::MAX), Ordering::SeqCst);
                return Ok(path);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => next += 1,
            Err(err) => return Err(err),
        }
    }
    Err(std::io::Error::other("no free queue file name"))
}

/// Number of queued (accepted but not yet applied) marks imports; `None`
/// when the queue cannot be listed.
pub(crate) fn checked_review_queue(case_dir: &Path) -> Result<(usize, usize), String> {
    validate_conflicts(case_dir)?;
    Ok((
        pending_marks_files(case_dir)?.len(),
        unresolved_queue_conflict_count(case_dir)?,
    ))
}

pub(crate) fn pending_marks_count(case_dir: &Path) -> Option<usize> {
    pending_marks_files(case_dir).ok().map(|files| files.len())
}

/// Nothing is queued — known, not assumed: false when the folder cannot be
/// listed.
fn queue_is_empty(case_dir: &Path) -> bool {
    pending_marks_files(case_dir).is_ok_and(|files| files.is_empty())
}

/// Append-only journal of ids a queued (deferred) import could not apply
/// because the case had moved on (save protocol v2). Each conflict line
/// keeps the client's original entry, the server value and the time, so
/// nothing an examiner typed is ever lost; a later patch that applies the
/// id appends a `resolved` line. `/api/status.mark_conflicts` counts the
/// unresolved ids.
pub(crate) const PENDING_MARK_CONFLICTS_FILE: &str = "marks-pending/conflicts.jsonl";

fn pending_mark_conflicts_path(case_dir: &Path) -> PathBuf {
    case_dir.join(PENDING_MARK_CONFLICTS_FILE)
}

fn append_jsonl_lines(path: &Path, lines: &[String]) -> Result<(), String> {
    use std::io::Write;
    if lines.is_empty() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("failed to create {}: {err}", parent.display()))?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(path)
        .map_err(|err| format!("failed to open {}: {err}", path.display()))?;
    // A crash mid-append leaves a cut last line: end it first, or the next
    // entry becomes part of it and is lost with it.
    let mut last = [0u8; 1];
    let cut = file.seek(SeekFrom::End(-1)).is_ok()
        && file.read_exact(&mut last).is_ok()
        && last != *b"\n";
    if cut {
        file.write_all(b"\n")
            .map_err(|err| format!("failed to append to {}: {err}", path.display()))?;
    }
    for line in lines {
        file.write_all(line.as_bytes())
            .and_then(|_| file.write_all(b"\n"))
            .map_err(|err| format!("failed to append to {}: {err}", path.display()))?;
    }
    file.sync_data()
        .map_err(|err| format!("failed to sync {}: {err}", path.display()))
}

/// Journals the conflicts of a queued import together with the client's
/// original entries (read back from the queued body, verbatim).
fn record_queue_conflicts(
    case_dir: &Path,
    queued_file: &Path,
    outcome: &crate::case_db::PatchOutcome,
) -> Result<(), String> {
    if outcome.conflicts.is_empty() {
        return Ok(());
    }
    let body: serde_json::Value = crate::util::read_to_string(queued_file)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(serde_json::Value::Null);
    let find = |key: &str, id: &str| -> serde_json::Value {
        body.get(key)
            .and_then(serde_json::Value::as_array)
            .and_then(|items| {
                items
                    .iter()
                    .find(|item| item.get("id").and_then(serde_json::Value::as_str) == Some(id))
            })
            .cloned()
            .unwrap_or(serde_json::Value::Null)
    };
    let now = crate::util::now_unix().unwrap_or(0);
    let source = queued_file
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default();
    // R5-S11: every new conflict line carries the next journal sequence
    // number — the stable cursor `/api/mark-conflicts?after=` pages by.
    // Callers hold the marks gate, so no other writer appends meanwhile.
    let mut next_seq =
        replay_conflict_journal_seq(&String::from_utf8_lossy(&read_conflict_journal(case_dir)?)).1;
    let lines: Vec<String> = outcome
        .conflicts
        .iter()
        .map(|conflict| {
            next_seq += 1;
            let deleted = body
                .get("deleted_ids")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|ids| ids.iter().any(|v| v.as_str() == Some(&conflict.id)));
            serde_json::json!({
                "seq": next_seq,
                "recorded_unix": now,
                "source": source,
                "id": conflict.id,
                "server_revision": conflict.server_revision,
                "server": conflict.server,
                "mine": {
                    "mark": find("marks", &conflict.id),
                    "tags": find("tags", &conflict.id).get("tags").cloned().unwrap_or(serde_json::Value::Null),
                    "deleted": deleted,
                    "base_revision": body.get("base_revisions").and_then(|b| b.get(&conflict.id)).cloned().unwrap_or(serde_json::Value::Null),
                },
                "client_id": body.get("client_id").cloned().unwrap_or(serde_json::Value::Null),
                "examiner": body.get("examiner").cloned().unwrap_or(serde_json::Value::Null),
            })
            .to_string()
        })
        .collect();
    append_jsonl_lines(&pending_mark_conflicts_path(case_dir), &lines)
}

/// One record's open (unresolved) queue conflict: the latest journaled
/// entry for it, the highest server revision any of its open entries saw
/// (what a resolving save must have seen), and how many open entries the
/// journal holds for it.
pub(crate) struct OpenQueueConflict {
    /// R5-S11: journal sequence of the line that opened this conflict —
    /// stable for as long as it stays open (paging cursor).
    seq: u64,
    id: String,
    latest: serde_json::Value,
    server_revision: u64,
    entries: usize,
}

/// Replays journal text into the open conflicts (first-seen order of the
/// currently open run of each id). R4-B3: an id index keeps this linear —
/// the old `Vec` scan per line was quadratic in the number of ids.
fn replay_conflict_journal(text: &str) -> Vec<OpenQueueConflict> {
    replay_conflict_journal_seq(text).0
}

/// R5-S11: the journal sequence of each line, in order: a line's own
/// `seq`, else (lines written before R5) one more than the previous line;
/// a `seq_high` line (written by compaction) raises the running maximum so
/// numbers handed out before a compaction are never handed out again.
fn journal_line_seqs(values: &[Option<serde_json::Value>]) -> (Vec<u64>, u64) {
    let mut last = 0u64;
    let mut out = Vec::with_capacity(values.len());
    for value in values {
        if let Some(high) = value
            .as_ref()
            .and_then(|v| v.get("seq_high"))
            .and_then(serde_json::Value::as_u64)
        {
            last = last.max(high);
            out.push(high);
            continue;
        }
        let seq = value
            .as_ref()
            .and_then(|v| v.get("seq"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(last + 1);
        last = last.max(seq);
        out.push(seq);
    }
    (out, last)
}

/// [`replay_conflict_journal`] plus the highest sequence number in use.
fn replay_conflict_journal_seq(text: &str) -> (Vec<OpenQueueConflict>, u64) {
    use std::collections::HashMap;
    let values: Vec<Option<serde_json::Value>> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            serde_json::from_str::<serde_json::Value>(line.trim_start_matches('\u{feff}')).ok()
        })
        .collect();
    let (seqs, high) = journal_line_seqs(&values);
    // One slot per open run; a resolved id's slot is emptied and a later
    // conflict for it opens a new slot at the end.
    let mut slots: Vec<Option<OpenQueueConflict>> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for (value, seq) in values.into_iter().zip(seqs) {
        let Some(value) = value else {
            continue;
        };
        if let Some(id) = value.get("resolved").and_then(serde_json::Value::as_str) {
            if let Some(slot) = index.remove(id) {
                slots[slot] = None;
            }
        } else if let Some(id) = value.get("id").and_then(serde_json::Value::as_str) {
            let revision = value
                .get("server_revision")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            match index.get(id).and_then(|&slot| slots[slot].as_mut()) {
                Some(entry) => {
                    entry.server_revision = entry.server_revision.max(revision);
                    entry.entries += 1;
                    entry.latest = value;
                }
                None => {
                    index.insert(id.to_string(), slots.len());
                    slots.push(Some(OpenQueueConflict {
                        seq,
                        id: id.to_string(),
                        latest: value,
                        server_revision: revision,
                        entries: 1,
                    }));
                }
            }
        }
    }
    (slots.into_iter().flatten().collect(), high)
}

/// `(path, len, mtime)` → parsed open conflicts (R4-B3 count cache):
/// `/api/status` polls every second, and the journal only changes by an
/// append or a compaction — both change the key.
type ConflictCacheEntry = (
    PathBuf,
    u64,
    Option<SystemTime>,
    Arc<Vec<OpenQueueConflict>>,
);
static CONFLICT_CACHE: Mutex<Vec<ConflictCacheEntry>> = Mutex::new(Vec::new());
const CONFLICT_CACHE_CAP: usize = 8;

thread_local! {
    /// Journal parses performed on this thread (tests prove the cache).
    pub(crate) static CONFLICT_JOURNAL_PARSES: std::cell::Cell<u64> =
        const { std::cell::Cell::new(0) };
}

/// The conflict journal's bytes; empty when there is none. A file that
/// exists but cannot be read is an error: it is not "no conflicts".
fn read_conflict_journal(case_dir: &Path) -> Result<Vec<u8>, String> {
    let path = pending_mark_conflicts_path(case_dir);
    match std::fs::read(&path) {
        Ok(bytes) => Ok(bytes),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(format!(
            "저장 충돌 기록을 읽지 못했습니다 ({}): {err}",
            path.display()
        )),
    }
}

// A torn append must not hide earlier conflicts from the resolution UI.
// Reports and sealing need complete coverage, even after known ids are resolved.
fn validate_conflicts(case_dir: &Path) -> Result<(), String> {
    let path = pending_mark_conflicts_path(case_dir);
    validate_journal_rows(&path, &read_conflict_journal(case_dir)?)?;
    let archive = case_dir.join(MARK_CONFLICTS_ARCHIVE_FILE);
    match std::fs::read(&archive) {
        Ok(bytes) => validate_journal_rows(&archive, &bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("{}: {e}", archive.display())),
    }
}

fn validate_journal_rows(path: &Path, bytes: &[u8]) -> Result<(), String> {
    for (i, line) in bytes.split(|&b| b == b'\n').enumerate() {
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let line = line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(line);
        let row: serde_json::Value = serde_json::from_slice(line)
            .map_err(|e| format!("{}:{}: {e}", path.display(), i + 1))?;
        if !row["id"].is_string() && !row["resolved"].is_string() && !row["seq_high"].is_u64() {
            if !row.is_object()
                || ["id", "resolved", "seq_high"]
                    .iter()
                    .any(|key| row.get(key).is_some())
            {
                return Err(format!(
                    "{}:{}: invalid conflict entry",
                    path.display(),
                    i + 1
                ));
            }
            eprintln!(
                "warning: {}:{}: unknown conflict journal entry preserved",
                path.display(),
                i + 1
            );
        }
    }
    Ok(())
}

/// Unresolved queue conflicts: distinct ids whose last journal entry is a
/// conflict (not a `resolved` line), in first-seen order. Cached per
/// journal file size + mtime (R4-B3).
fn open_queue_conflicts(case_dir: &Path) -> Result<Arc<Vec<OpenQueueConflict>>, String> {
    let path = pending_mark_conflicts_path(case_dir);
    let (len, mtime) = match std::fs::metadata(&path) {
        Ok(meta) => (meta.len(), meta.modified().ok()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Arc::new(Vec::new()));
        }
        Err(err) => {
            return Err(format!(
                "저장 충돌 기록을 읽지 못했습니다 ({}): {err}",
                path.display()
            ));
        }
    };
    let lock = || CONFLICT_CACHE.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((_, _, _, hit)) = lock()
        .iter()
        .find(|(p, l, m, _)| *p == path && *l == len && *m == mtime)
    {
        return Ok(Arc::clone(hit));
    }
    let bytes = read_conflict_journal(case_dir)?;

    let text = String::from_utf8_lossy(&bytes);
    CONFLICT_JOURNAL_PARSES.with(|count| count.set(count.get() + 1));
    let open = Arc::new(replay_conflict_journal(&text));
    // Only cache what the key really describes: a write that landed while
    // this read ran changed size/mtime and must not be cached as this one.
    let unchanged = std::fs::metadata(&path)
        .is_ok_and(|after| after.len() == len && after.modified().ok() == mtime)
        && bytes.len() as u64 == len;
    if unchanged {
        let mut cache = lock();
        cache.retain(|(p, _, _, _)| *p != path);
        if cache.len() >= CONFLICT_CACHE_CAP {
            cache.remove(0);
        }
        cache.push((path, len, mtime, Arc::clone(&open)));
    }
    Ok(open)
}

/// R4-B3: journal archive — compaction moves every line that no longer
/// describes an open conflict here (appended, never rewritten), so the
/// complete history stays on disk.
pub(crate) const MARK_CONFLICTS_ARCHIVE_FILE: &str = "marks-pending/conflicts-archive.jsonl";

/// Compaction threshold: at least this many lines, more than half closed.
const CONFLICT_COMPACT_MIN_LINES: usize = 512;

/// R4-B3: rewrites the journal down to the lines of conflicts that are
/// still open (the ones after each open id's last `resolved` marker),
/// after first appending every other line — verbatim, in order — to
/// [`MARK_CONFLICTS_ARCHIVE_FILE`]. Archive first, then an atomic rewrite:
/// a crash in between leaves duplicates in the archive, never a loss.
/// Replaying the compacted journal yields exactly the same open set.
/// Returns `(archived, kept)` line counts. Callers hold the marks gate.
pub(crate) fn compact_conflict_journal(case_dir: &Path) -> Result<(usize, usize), String> {
    use std::collections::HashMap;
    let path = pending_mark_conflicts_path(case_dir);
    let bytes = read_conflict_journal(case_dir)?;
    let text = std::str::from_utf8(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let parsed: Vec<Option<serde_json::Value>> = lines
        .iter()
        .map(|l| serde_json::from_str(l.trim().trim_start_matches('\u{feff}')).ok())
        .collect();
    // R5-S11: kept lines keep their sequence numbers (stamped in when they
    // had none), and the high-water mark survives as a `seq_high` line.
    let (seqs, high) = journal_line_seqs(&parsed);
    // Index of the last `resolved` marker per id.
    let mut last_resolved: HashMap<String, usize> = HashMap::new();
    for (at, value) in parsed.iter().enumerate() {
        if let Some(id) = value
            .as_ref()
            .and_then(|v| v.get("resolved"))
            .and_then(serde_json::Value::as_str)
        {
            last_resolved.insert(id.to_string(), at);
        }
    }
    let mut keep = Vec::new();
    let mut archive = Vec::new();
    for (at, line) in lines.iter().enumerate() {
        let open_entry = parsed[at]
            .as_ref()
            .filter(|v| v.get("resolved").is_none())
            .and_then(|v| v.get("id"))
            .and_then(serde_json::Value::as_str)
            .is_some_and(|id| last_resolved.get(id).is_none_or(|&r| r < at));
        if open_entry {
            let stamped = match &parsed[at] {
                Some(serde_json::Value::Object(map)) if !map.contains_key("seq") => {
                    let mut map = map.clone();
                    map.insert("seq".into(), serde_json::json!(seqs[at]));
                    serde_json::Value::Object(map).to_string()
                }
                _ => line.to_string(),
            };
            keep.push(stamped);
        } else {
            archive.push(line.to_string());
        }
    }
    if archive.is_empty() {
        return Ok((0, keep.len()));
    }
    append_jsonl_lines(&case_dir.join(MARK_CONFLICTS_ARCHIVE_FILE), &archive)?;
    let kept = keep.len();
    keep.insert(0, serde_json::json!({ "seq_high": high }).to_string());
    let mut body = keep.join("\n");
    if !body.is_empty() {
        body.push('\n');
    }
    crate::util::write_text_atomic(&path, &body)
        .map_err(|err| format!("failed to rewrite {}: {err}", path.display()))?;
    Ok((archive.len(), kept))
}

/// Compacts the journal once it is large and mostly history (R4-B3).
fn maybe_compact_conflict_journal(case_dir: &Path) -> Result<(), String> {
    let bytes = read_conflict_journal(case_dir)?;
    let text = String::from_utf8_lossy(&bytes);
    let total = text.lines().filter(|l| !l.trim().is_empty()).count();
    if total < CONFLICT_COMPACT_MIN_LINES {
        return Ok(());
    }
    let open_lines: usize = replay_conflict_journal(&text)
        .iter()
        .map(|entry| entry.entries)
        .sum();
    if open_lines * 2 < total {
        compact_conflict_journal(case_dir).map(|_| ())
    } else {
        Ok(())
    }
}

/// Default and maximum page size of `/api/mark-conflicts` and
/// `/api/marks-pending` (R4-B3/B6).
pub(crate) const API_PAGE_DEFAULT: usize = 500;
pub(crate) const API_PAGE_MAX: usize = 5000;

/// `(offset, limit)` from `?offset=&limit=` (defaults 0 / 500, limit
/// clamped to 1..=5000; an unparsable value falls back to the default).
pub(crate) fn page_params(query: &str) -> (usize, usize) {
    let offset = query_value(query, "offset")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let limit = query_value(query, "limit")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(API_PAGE_DEFAULT)
        .clamp(1, API_PAGE_MAX);
    (offset, limit)
}

/// R5-S11: `?after=<seq>` — the stable cursor (entries with a larger
/// sequence number), `None` when absent or unparsable.
pub(crate) fn page_after(query: &str) -> Option<u64> {
    query_value(query, "after").and_then(|v| v.trim().parse::<u64>().ok())
}

/// Number of unresolved queue conflicts (distinct ids). `/api/finalize`
/// refuses while it is above zero or unknown.
pub(crate) fn unresolved_queue_conflict_count(case_dir: &Path) -> Result<usize, String> {
    let count = open_queue_conflicts(case_dir)?.len();
    if count == 0 {
        validate_conflicts(case_dir)?;
    }
    Ok(count)
}

/// `/api/status.mark_conflicts`: `{count, ids}` with at most 50 ids, plus
/// `error` when the journal could not be read (the count is then unknown).
pub(crate) fn pending_mark_conflicts(case_dir: &Path) -> serde_json::Value {
    let open = match open_queue_conflicts(case_dir) {
        Ok(open) => open,
        Err(err) => return serde_json::json!({"count": 0, "ids": [], "error": err}),
    };
    serde_json::json!({
        "count": open.len(),
        "ids": open.iter().take(50).map(|entry| entry.id.as_str()).collect::<Vec<_>>(),
    })
}

/// `GET /api/mark-conflicts?offset=&limit=` (contract §10.2; paginated by
/// R4-B3): unresolved queue conflicts, one per record id in first-seen
/// order, with the server value each met and the entry the window
/// originally queued (`queued`, verbatim from the queued body: `{mark,
/// tags, deleted, base_revision}`), so the viewer can show "my value"
/// exactly as it was submitted. `count` is the total over all pages and
/// `next_offset` is `null` on the last page.
pub(crate) fn api_mark_conflicts_page(request: &Request, state: &SharedState) -> String {
    let (offset, limit) = page_params(&request.query);
    mark_conflicts_page_at(state, offset, limit, page_after(&request.query))
}

/// The pre-R4 unpaginated shape (`{ok, count, conflicts}`, every open
/// conflict), kept for the existing unit tests until track F ports them
/// to [`api_mark_conflicts_page`].
#[cfg(test)]
pub(crate) fn api_mark_conflicts(state: &SharedState) -> String {
    let mut body: serde_json::Value =
        serde_json::from_str(&mark_conflicts_page(state, 0, usize::MAX)).unwrap_or_default();
    if let Some(map) = body.as_object_mut() {
        for key in ["offset", "limit", "next_offset", "after", "next_after"] {
            map.remove(key);
        }
    }
    body.to_string()
}

#[cfg(test)]
fn mark_conflicts_page(state: &SharedState, offset: usize, limit: usize) -> String {
    mark_conflicts_page_at(state, offset, limit, None)
}

/// R5-S11: with `after = Some(seq)` the page is the first `limit` open
/// conflicts whose sequence number is above `seq` (offset ignored) and
/// `next_after` is the cursor of the next page (`null` on the last). An
/// open conflict keeps its number until it is resolved and a new one gets
/// a larger number, so resolving or adding entries between two requests
/// can never make a page skip one — the old `offset` paging could. The
/// `offset` form stays for older viewers.
fn mark_conflicts_page_at(
    state: &SharedState,
    offset: usize,
    limit: usize,
    after: Option<u64>,
) -> String {
    let (case_dir, binding) = {
        let guard = state_lock(state);
        (guard.case_dir.clone(), guard.case_binding())
    };
    let open = match case_dir.as_deref().map(open_queue_conflicts).transpose() {
        Ok(open) => open.unwrap_or_default(),
        Err(err) => return api_err(&err),
    };
    let total = open.len();
    let skip = match after {
        Some(after) => open.iter().take_while(|entry| entry.seq <= after).count(),
        None => offset,
    };
    let page: Vec<&OpenQueueConflict> = open.iter().skip(skip).take(limit).collect();
    let next_after = (skip + page.len() < total)
        .then(|| page.last().map(|entry| entry.seq))
        .flatten();
    let conflicts: Vec<serde_json::Value> = page
        .iter()
        .map(|entry| {
            let field = |key: &str| {
                entry
                    .latest
                    .get(key)
                    .cloned()
                    .unwrap_or(serde_json::Value::Null)
            };
            serde_json::json!({
                "seq": entry.seq,
                "id": entry.id,
                "server_revision": entry.server_revision,
                "server": field("server"),
                "queued": field("mine"),
                "client_id": field("client_id"),
                "recorded_unix": field("recorded_unix"),
                "entries": entry.entries,
            })
        })
        .collect();
    let end = skip.saturating_add(conflicts.len());
    serde_json::json!({
        "ok": true,
        "count": total,
        "offset": skip,
        "limit": limit,
        "after": after,
        "next_offset": (end < total).then_some(end),
        "next_after": next_after,
        "caseBinding":binding, "conflicts": conflicts,
    })
    .to_string()
}

/// Total bytes `/api/marks-pending` reads from the queue in one request.
const MARKS_PENDING_READ_CAP: u64 = 64 * 1024 * 1024;

/// `GET /api/marks-pending?offset=&limit=` (R4-B6, for the viewer's A4
/// reload path): what the durable queue holds, folded per record id in
/// arrival order — the LATEST queued value of each id (`mark` — the
/// queued mark object verbatim, `null` once a later body deleted it;
/// `tags`; `deleted`; `base_revision`; `queued_file`). Read-only. Files
/// that could not be read or parsed are listed in `unreadable` (never
/// skipped silently).
pub(crate) fn api_marks_pending(request: &Request, state: &SharedState) -> String {
    let (case_dir, binding) = {
        let guard = state_lock(state);
        (guard.case_dir.clone(), guard.case_binding())
    };
    let Some(case_dir) = case_dir else {
        return api_err("열린 케이스가 없습니다.");
    };
    let (offset, limit) = page_params(&request.query);
    let mut body =
        marks_pending_json_at(&case_dir, offset, limit, pending_page_after(&request.query));
    body["caseBinding"] = binding.into();
    body.to_string()
}

/// R6-S2: a `/api/marks-pending` cursor — the position `(file_seq,
/// index)` of an id's FIRST appearance: the queued file's arrival number
/// and the index of the item inside that file (marks, then tags, then
/// deleted ids, counted together). Ordered lexicographically.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct PendingCursor {
    pub(crate) seq: u64,
    pub(crate) index: u64,
}

impl PendingCursor {
    /// `"<seq>:<index>"`, the string the API hands out.
    pub(crate) fn text(&self) -> String {
        format!("{}:{}", self.seq, self.index)
    }

    /// Parses `"<seq>:<index>"`, or a bare `<seq>` (the R5 numeric
    /// cursor: everything of that file counts as seen).
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        match text.split_once(':') {
            Some((seq, index)) => Some(PendingCursor {
                seq: seq.trim().parse().ok()?,
                index: index.trim().parse().ok()?,
            }),
            None => Some(PendingCursor {
                seq: text.parse().ok()?,
                index: u64::MAX,
            }),
        }
    }
}

/// `?after=` of `/api/marks-pending` (R6-S2): a string cursor or, from
/// an R5 viewer, a number. `None` when absent or unparsable.
pub(crate) fn pending_page_after(query: &str) -> Option<PendingCursor> {
    query_value(query, "after").and_then(|v| PendingCursor::parse(&v))
}

/// Pure part of [`api_marks_pending`] (offset paging).
#[cfg(test)]
pub(crate) fn marks_pending_json(
    case_dir: &Path,
    offset: usize,
    limit: usize,
) -> serde_json::Value {
    marks_pending_json_at(case_dir, offset, limit, None)
}

/// R5-S11 / R6-S2: each folded entry carries `seq` (the arrival number of
/// the queued file the id FIRST appears in) and `cursor` (`"<seq>:<index>"`,
/// the item's position inside that file). `after = Some(cursor)` pages by
/// it (offset ignored) and `next_after` is the next page's cursor STRING.
/// The R5 cursor was the bare file number, so a page that ended in the
/// middle of a big file (one save of 800 ids, limit 500) made the next
/// page skip the rest of that file. Draining a file between two requests
/// can only move an id to a LATER position (seen twice, never skipped),
/// and a new file always gets a larger number.
pub(crate) fn marks_pending_json_at(
    case_dir: &Path,
    offset: usize,
    limit: usize,
    after: Option<PendingCursor>,
) -> serde_json::Value {
    use std::collections::HashMap;
    let files = match pending_marks_files(case_dir) {
        Ok(files) => files,
        Err(err) => return serde_json::json!({"ok": false, "error": err}),
    };
    let mut order: Vec<(PendingCursor, String)> = Vec::new();
    let mut entries: HashMap<String, serde_json::Map<String, serde_json::Value>> = HashMap::new();
    let mut unreadable: Vec<serde_json::Value> = Vec::new();
    let mut read_bytes = 0u64;
    let mut truncated = false;
    for path in &files {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        if read_bytes.saturating_add(size) > MARKS_PENDING_READ_CAP {
            truncated = true;
            break;
        }
        read_bytes += size;
        let body = match crate::util::read_to_string(path)
            .map_err(|err| err.to_string())
            .and_then(|text| {
                serde_json::from_str::<serde_json::Value>(&text).map_err(|e| e.to_string())
            }) {
            Ok(body) => body,
            Err(err) => {
                unreadable.push(serde_json::json!({"file": name, "error": err}));
                continue;
            }
        };
        let items = |key: &str| {
            body.get(key)
                .and_then(serde_json::Value::as_array)
                .cloned()
                .unwrap_or_default()
        };
        let file_seq = queued_sequence(path)
            .map(|n| u64::try_from(n).unwrap_or(u64::MAX))
            .unwrap_or(0);
        let mut item_index = 0u64;
        let mut touch = |id: &str, fields: Vec<(&str, serde_json::Value)>| {
            let position = PendingCursor {
                seq: file_seq,
                index: item_index,
            };
            item_index += 1;
            if !entries.contains_key(id) {
                order.push((position, id.to_string()));
            }
            let item = entries.entry(id.to_string()).or_insert_with(|| {
                let mut map = serde_json::Map::new();
                map.insert("seq".into(), serde_json::json!(file_seq));
                map.insert("cursor".into(), serde_json::json!(position.text()));
                map.insert("id".into(), serde_json::Value::String(id.to_string()));
                map.insert("mark".into(), serde_json::Value::Null);
                map.insert("tags".into(), serde_json::Value::Null);
                map.insert("deleted".into(), serde_json::Value::Bool(false));
                map.insert("base_revision".into(), serde_json::Value::Null);
                map
            });
            item.insert(
                "queued_file".into(),
                serde_json::Value::String(name.clone()),
            );
            if let Some(base) = body.get("base_revisions").and_then(|b| b.get(id)) {
                item.insert("base_revision".into(), base.clone());
            }
            if let Some(client) = body.get("client_id") {
                item.insert("client_id".into(), client.clone());
            }
            for (key, value) in fields {
                item.insert(key.into(), value);
            }
        };
        for mark in items("marks") {
            if let Some(id) = mark.get("id").and_then(serde_json::Value::as_str) {
                let id = id.to_string();
                let mut fields = Vec::new();
                if let Some(tags) = mark.get("tags") {
                    fields.push(("tags", tags.clone()));
                }
                fields.push(("deleted", serde_json::Value::Bool(false)));
                fields.push(("mark", mark));
                touch(&id, fields);
            }
        }
        for tags in items("tags") {
            if let Some(id) = tags.get("id").and_then(serde_json::Value::as_str) {
                let value = tags.get("tags").cloned().unwrap_or(serde_json::Value::Null);
                touch(id, vec![("tags", value)]);
            }
        }
        for id in items("deleted_ids") {
            if let Some(id) = id.as_str() {
                touch(
                    id,
                    vec![
                        ("mark", serde_json::Value::Null),
                        ("deleted", serde_json::Value::Bool(true)),
                    ],
                );
            }
        }
    }
    let total = order.len();
    // `order` is first-appearance order, i.e. ascending cursor (files in
    // arrival order, items in file order).
    let skip = match after {
        Some(after) => order
            .iter()
            .take_while(|(position, _)| *position <= after)
            .count(),
        None => offset,
    };
    let mut last_cursor: Option<PendingCursor> = None;
    let page: Vec<serde_json::Value> = order
        .iter()
        .skip(skip)
        .take(limit)
        .filter_map(|(position, id)| {
            last_cursor = Some(*position);
            entries.remove(id).map(serde_json::Value::Object)
        })
        .collect();
    let end = skip.saturating_add(page.len());
    let next_after = (end < total)
        .then(|| last_cursor.map(|cursor| cursor.text()))
        .flatten();
    serde_json::json!({
        "ok": true,
        "files": files.len(),
        "count": total,
        "offset": skip,
        "limit": limit,
        "after": after.map(|cursor| if cursor.index == u64::MAX {
            cursor.seq.to_string()
        } else {
            cursor.text()
        }),
        "next_offset": (end < total).then_some(end),
        "next_after": next_after,
        "entries": page,
        "unreadable": unreadable,
        "truncated": truncated,
    })
}

/// After a successful in-process import: an id with an open queue
/// conflict is journaled as resolved only when a patch-v2 body APPLIED it
/// with a base at least the journaled server revision — i.e. the window
/// that saw the conflict decided it (contract §10.2). Legacy and patch-v1
/// bodies (`bases == None`) never resolve; neither does a v2 save applied
/// with an older base (same-window or unchanged-content exception).
fn resolve_queue_conflicts(
    case_dir: &Path,
    outcome: &crate::case_db::PatchOutcome,
    bases: Option<&std::collections::BTreeMap<String, u64>>,
) {
    let Some(bases) = bases else {
        return;
    };
    if outcome.applied.is_empty() || !pending_mark_conflicts_path(case_dir).is_file() {
        return;
    }
    // Unreadable: nothing is resolved, and finalize refuses meanwhile.
    let Ok(open) = open_queue_conflicts(case_dir) else {
        return;
    };
    if open.is_empty() {
        return;
    }
    let now = crate::util::now_unix().unwrap_or(0);
    let lines: Vec<String> = outcome
        .applied
        .iter()
        .filter(|(id, _)| {
            open.iter().any(|entry| {
                // R5 (base −1 contract): an "unsafe base" save (a draft
                // edited while the viewer was read-only) never decides a
                // conflict — it only lands when identical to the server
                // value, so it says nothing about which side the examiner
                // chose. (`u64::MAX >= revision` would otherwise resolve.)
                let base = bases.get(id).copied().unwrap_or(0);
                &entry.id == id
                    && base != crate::case_db::UNSAFE_BASE_REVISION
                    && base >= entry.server_revision
            })
        })
        .map(|(id, revision)| {
            serde_json::json!({"resolved": id, "revision": revision, "unix": now}).to_string()
        })
        .collect();
    // Best effort: a failure here leaves the conflict visible (never hides it).
    if append_jsonl_lines(&pending_mark_conflicts_path(case_dir), &lines).is_ok() {
        // R4-B3: keep the journal small once most of it is history; a
        // failed compaction leaves the complete journal as it was.
        let _ = maybe_compact_conflict_journal(case_dir);
    }
}

#[cfg(test)]
thread_local! {
    /// Test hook: removing an applied queue file fails, as while an
    /// antivirus or indexer holds the fresh file.
    pub(crate) static FAIL_QUEUE_REMOVAL: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// Removes a queue file whose marks are stored. While another program holds
/// it (an antivirus, an indexer) a marker beside it says it was applied, so
/// that no later drain, also after a restart, applies it again over a newer
/// save; the next drain retries the removal. Fails only when neither works.
fn retire_queue_file(path: &Path) -> std::io::Result<()> {
    let marker = applied_marker(path);
    if let Err(err) = remove_queue_file(path) {
        return std::fs::write(&marker, b"")
            .map_err(|_| err)
            .inspect(|()| crate::util::sync_parent_directory(&marker));
    }
    // Only once the body is gone: a marker left alone does nothing.
    let _ = std::fs::remove_file(&marker);
    Ok(())
}

/// Markers whose body is gone (the removal was cut short) do nothing.
fn remove_orphan_markers(case_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(case_dir.join(PENDING_MARKS_DIR)) else {
        return;
    };
    for path in entries.flatten().map(|entry| entry.path()) {
        if path
            .extension()
            .is_some_and(|ext| ext == APPLIED_MARKER_EXTENSION)
            && !path.with_extension("json").exists()
        {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn applied_marker(path: &Path) -> PathBuf {
    path.with_extension(APPLIED_MARKER_EXTENSION)
}

fn remove_queue_file(path: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    if FAIL_QUEUE_REMOVAL.with(|fail| fail.get()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "injected: file in use",
        ));
    }
    match std::fs::remove_file(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// Applies every queued marks import in arrival order. A file is removed
/// only after its import committed, so a failure leaves it queued. Ids a
/// queued v2 body could no longer apply (the case moved on) are journaled
/// in `marks-pending/conflicts.jsonl` with the client's original entry —
/// never dropped — and surfaced through `/api/status.mark_conflicts`. The
/// caller holds `MARKS_GATE`. Returns how many files were applied.
pub(crate) fn drain_pending_marks(state: &SharedState, case_dir: &Path) -> Result<usize, String> {
    let mut applied = 0;
    let mut conflicts = 0usize;
    remove_orphan_markers(case_dir);
    for path in queued_files(case_dir)? {
        if applied_marker(&path).exists() {
            let _ = retire_queue_file(&path);
            continue;
        }
        let outcome = crate::cli::handlers::import_marks_quiet(case_dir, &path)
            .map_err(|err| format!("대기 중이던 마크 반영 실패 ({}): {err}", path.display()))?;
        // The journal is written BEFORE the queued file goes, so a crash in
        // between re-imports (idempotent) rather than losing the entry.
        record_queue_conflicts(case_dir, &path, &outcome).map_err(|err| {
            format!(
                "대기 중이던 마크 충돌 기록 실패 ({}): {err}",
                path.display()
            )
        })?;
        let bases = crate::selection::parse_marks_file(&path)
            .ok()
            .and_then(|marks| marks.base_revisions);
        resolve_queue_conflicts(case_dir, &outcome, bases.as_ref());
        conflicts += outcome.conflicts.len();
        applied += 1;
        state_lock(state).marks_epoch += 1;
        retire_queue_file(&path).map_err(|err| {
            format!(
                "반영을 마친 저장 대기 파일을 정리하지 못했습니다 ({}): {err} — 폴더에 쓸 수 있는지 확인하십시오. 편집은 화면에 남아 있고 자동으로 다시 저장합니다.",
                path.display()
            )
        })?;
    }
    if applied > 0 {
        state_lock(state).logs.push(format!(
            "저장 대기 중이던 판독 마크 {applied}건을 반영했습니다."
        ));
    }
    if conflicts > 0 {
        state_lock(state).logs.push(format!(
            "대기열 반영 중 충돌 {conflicts}건 — 뷰어에서 확인하십시오 (marks-pending/conflicts.jsonl)."
        ));
    }
    Ok(applied)
}

/// The `/api/import-marks` success body (save protocol v2 contract, also
/// returned for legacy bodies): `applied` maps every applied id to its
/// revision after the patch, `conflicts` lists ids not applied with the
/// server's value, `batch_done` says whether this request completed its
/// batch (always true without `batch`), `report_url` is set only when
/// make-report ran.
fn import_marks_response(
    marks: &crate::selection::MarksFile,
    outcome: &crate::case_db::PatchOutcome,
    deferred: Option<usize>,
    report_refreshed: bool,
) -> String {
    let batch_done = marks.batch.as_ref().is_none_or(|batch| batch.is_last());
    let mut body = serde_json::json!({
        "ok": true,
        "protocol": marks.protocol.wire_name(),
        "stored": outcome.stored,
        "applied": outcome.applied_map(),
        "conflicts": outcome.conflicts,
        "batch_done": batch_done,
        "deferred": deferred.is_some(),
        "report_url": report_refreshed.then_some("case/reports/case-report.html"),
    });
    if let Some(pending) = deferred {
        body["pending"] = serde_json::json!(pending);
    }
    body.to_string()
}

/// True while a job that holds `busy` accepts marks through the durable
/// queue instead of refusing them: phase-2 enrichment (UX-02) and a
/// background recover/carve job (UX-06), whose make-review re-runs until
/// it has seen every queued mark.
///
/// R4-B4: exactly those two — an enrichment step in progress
/// (`enrichment` set) or a running case job. `review-partial` alone is
/// not enough: an index-only case opened for review is `review-partial`
/// too, and a short busy job there (verify-sources, an advanced tool) used
/// to strand saves in a queue nothing drained.
pub(crate) fn marks_must_queue(guard: &JobState) -> bool {
    guard.busy
        && (guard.enrichment.is_some()
            || guard
                .case_job
                .as_ref()
                .is_some_and(|job| job.state == "running"))
}

/// R4-B4: how long a save waits for a short busy job before it is told to
/// retry (never queued: nothing would drain it).
pub(crate) const MARKS_BUSY_WAIT: Duration = Duration::from_secs(2);

/// Refusal when the busy job did not end within [`MARKS_BUSY_WAIT`]: the
/// client keeps the edit dirty and retries (`retry: true`).
pub(crate) fn marks_busy_retry_response() -> String {
    serde_json::json!({
        "ok": false,
        "busy": true,
        "retry": true,
        "retry_after_ms": 1000,
        "error": "다른 작업이 진행 중이라 지금 저장하지 못했습니다 — 편집은 그대로 두고 잠시 후 자동으로 다시 저장합니다.",
    })
    .to_string()
}

/// R4-B4 outcome of waiting for `busy` on behalf of a marks save.
pub(crate) enum MarksBusy<'a> {
    /// `busy` taken for this save.
    Acquired(super::state::BusyGuard<'a>),
    /// A job that queues marks started meanwhile: take the queue route.
    Queue,
    /// Still busy after the wait (or shutdown): refusal body.
    Refused(String),
}

/// Takes `busy` for a marks save, waiting up to `wait` for a short busy
/// job to end (polling, no state lock held while waiting).
pub(crate) fn acquire_busy_for_marks(state: &SharedState, wait: Duration) -> MarksBusy<'_> {
    let deadline = std::time::Instant::now() + wait;
    loop {
        {
            let guard = state_lock(state);
            if marks_must_queue(&guard) {
                return MarksBusy::Queue;
            }
            if let Some(refusal) = shutdown_refusal(&guard) {
                return MarksBusy::Refused(api_err(&refusal));
            }
        }
        match try_acquire_busy(state) {
            Ok(busy) => return MarksBusy::Acquired(busy),
            Err(_) if std::time::Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(25));
            }
            Err(_) => return MarksBusy::Refused(marks_busy_retry_response()),
        }
    }
}

/// R4-B4: applies marks queued while a job held `busy`, right after
/// `busy` is released (called by the busy guards on drop, outside the
/// state lock). Skipped when another thread — or this one, further up the
/// stack — holds the marks gate: that holder drains the queue itself.
pub(crate) fn drain_after_busy_release(state: &SharedState) {
    let case_dir = {
        let guard = state_lock(state);
        if guard.busy {
            return;
        }
        guard.case_dir.clone()
    };
    let Some(case_dir) = case_dir else {
        return;
    };
    if queue_is_empty(&case_dir) {
        return;
    }
    let _gate = match MARKS_GATE.try_lock() {
        Ok(gate) => gate,
        Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => {
            #[cfg(test)]
            SKIPPED_DRAINS.with(|skipped| skipped.set(skipped.get() + 1));
            return;
        }
    };
    drain_queue_under_gate(state, &case_dir);
}

/// Applies the marks an earlier session left queued in the case just bound:
/// no job is running that would do it, and the viewer showed them as waiting
/// (and blocked finalize) until the next edit.
pub(crate) fn drain_leftover_queue(state: &SharedState) {
    let Some(case_dir) = state_lock(state).case_dir.clone() else {
        return;
    };
    if queue_is_empty(&case_dir) {
        return;
    }
    let _gate = marks_gate();
    drain_queue_under_gate(state, &case_dir);
}

/// The caller holds the marks gate.
fn drain_queue_under_gate(state: &SharedState, case_dir: &Path) {
    // Applied under `busy` so no job starts writing the case meanwhile; if
    // one already did, it drains at its own end.
    let Ok(_busy) = try_acquire_busy(state) else {
        return;
    };
    if state_lock(state).case_dir.as_deref() != Some(case_dir) {
        return;
    }
    if let Err(err) = drain_pending_marks(state, case_dir) {
        let mut guard = state_lock(state);
        if !guard.warnings.iter().any(|(_, known)| *known == err) {
            guard.logs.push(format!("오류: {err}"));
            guard.warnings.push((0, err));
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Test hook (R5-S10): runs right after a marks body was queued, with
    /// the marks gate still held — where a job's release used to strand it.
    pub(crate) static AFTER_QUEUE_WRITE: std::cell::RefCell<Option<Box<dyn Fn()>>> =
        const { std::cell::RefCell::new(None) };
    /// Drains this thread left to the holder of the gate. The gate is one per
    /// process, so in tests the holder can be another test's server.
    pub(crate) static SKIPPED_DRAINS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Marks import while phase-2 enrichment is running (`review-partial` +
/// busy). Validate/anomaly steps only take short case-DB transactions, so
/// the marks are applied at once (SQLite's busy timeout covers the
/// overlap). During `hash` (one long scan transaction) and `make-review`
/// (reads the marks) the body is queued durably on disk and applied right
/// after that step, so nothing is lost and make-review always sees them.
fn import_marks_during_enrichment(
    state: &SharedState,
    case_dir: &Path,
    marks_body: &str,
    marks: &crate::selection::MarksFile,
) -> String {
    let _gate = marks_gate();
    // Re-checked under the gate: enrichment may have just finished.
    let (partial, step, rebound) = {
        let guard = state_lock(state);
        (
            marks_must_queue(&guard),
            guard.enrichment.map(|e| e.step),
            guard.case_dir.as_deref() != Some(case_dir),
        )
    };
    // R4-B11: the marks were checked against `case_dir`; a case switched
    // meanwhile must not receive them.
    if rebound {
        return api_err(CASE_SWITCHED_ERROR);
    }
    if !partial {
        return api_err("진행 중이던 작업이 방금 끝났습니다 — 잠시 후 다시 저장하십시오.");
    }
    let direct = matches!(step, Some("validate") | Some("audio") | Some("anomalies"))
        && queue_is_empty(case_dir);
    if !direct {
        let dir = case_dir.join(PENDING_MARKS_DIR);
        // R4-B10: a monotonic, create_new-claimed name instead of the wall
        // clock (which can step back or repeat and reorder the queue).
        let path = match claim_queue_file(&dir) {
            Ok(path) => path,
            Err(err) => {
                return api_err(&format!(
                    "저장 대기 폴더를 쓸 수 없습니다 ({}): {err} — 폴더를 확인하십시오. 편집은 화면에 남아 있고 자동으로 다시 저장합니다.",
                    dir.display()
                ));
            }
        };
        if let Err(err) = crate::util::write_text_atomic(&path, marks_body) {
            // The empty claim holds nothing; never leave it half-written.
            let _ = std::fs::remove_file(&path);
            return api_err(&format!("대기열 저장 실패: {err}"));
        }
        state_lock(state).logs.push(
            "작업 진행 중이라 판독 마크를 대기열에 저장했습니다 (해당 단계 직후 반영).".into(),
        );
        #[cfg(test)]
        AFTER_QUEUE_WRITE.with(|hook| {
            if let Some(hook) = hook.borrow().as_ref() {
                hook();
            }
        });
        let response = import_marks_response(
            marks,
            &crate::case_db::PatchOutcome::default(),
            Some(pending_marks_count(case_dir).unwrap_or(1)),
            false,
        );
        // R5-S10: the job may have released `busy` while this request held
        // the marks gate — its drain then skipped (the gate holder is
        // supposed to drain) and the file just queued would sit until the
        // NEXT job ended. Re-check once the gate is free: if nothing holds
        // `busy` any more, apply the queue now (outside the state lock).
        drop(_gate);
        drain_after_busy_release(state);
        return response;
    }
    let marks_path = case_dir.join("marks-imported.json");
    if let Err(err) = crate::util::write_text_atomic(&marks_path, marks_body) {
        return api_err(&err.to_string());
    }
    match crate::cli::handlers::import_marks_quiet(case_dir, &marks_path) {
        Ok(outcome) => {
            resolve_queue_conflicts(case_dir, &outcome, marks.base_revisions.as_ref());
            state_lock(state).marks_epoch += 1;
            import_marks_response(marks, &outcome, None, false)
        }
        Err(err) => api_err(&err),
    }
}

/// Accepts the viewer's marks JSON (legacy export, patch-v1 or patch-v2),
/// applies it to the case in-process and refreshes the report so
/// examiner marks land in the deliverable.
pub(crate) fn api_import_marks(request: &Request, state: &SharedState) -> String {
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(err) => return api_err(&err.to_string()),
    };
    api_import_marks_with_runner(request, state, &|args| run_step(&exe, args, state))
}

/// [`api_import_marks`] with the `make-report` child invocation injected
/// (tests count how often the report is rebuilt). The import itself runs
/// in-process so conflicts can be returned to the client.
///
/// `make-report` runs once per batch — for a request without `batch` or
/// for the last chunk (`index == total-1`) — never for an earlier chunk.
/// Each chunk is its own transaction; a chunk the client retries after a
/// failure is idempotent per record (revision-checked).
pub(crate) fn api_import_marks_with_runner(
    request: &Request,
    state: &SharedState,
    runner: &dyn Fn(&[String]) -> Result<String, String>,
) -> String {
    import_marks_with_hooks(request, state, runner, &|| {})
}

/// Refusal when the bound case changed between reading it and taking
/// `busy` (R4-B11).
pub(crate) const CASE_SWITCHED_ERROR: &str =
    "작업 대상 케이스가 방금 바뀌었습니다 — 화면을 새로 고친 뒤 다시 시도하십시오.";

/// [`api_import_marks_with_runner`] with a hook that runs after the marks
/// were checked against the bound case and before `busy` is taken (tests
/// switch the case there, R4-B11).
pub(crate) fn import_marks_with_hooks(
    request: &Request,
    state: &SharedState,
    runner: &dyn Fn(&[String]) -> Result<String, String>,
    before_busy: &dyn Fn(),
) -> String {
    let marks_body = match body_value(&request.body, "marks_json") {
        Some(text) if !text.trim().is_empty() => text,
        _ => {
            return "{\"ok\":false,\"error\":\"마크 JSON이 비어 있습니다.\"}".to_string();
        }
    };
    let case_dir = state_lock(state).case_dir.clone();
    let Some(case_dir) = case_dir else {
        return "{\"ok\":false,\"error\":\"먼저 INPUT 분석을 실행하십시오.\"}".to_string();
    };
    let marks_path = case_dir.join("marks-imported.json");
    let marks =
        match crate::selection::parse_marks_text(&marks_body, &marks_path).and_then(|marks| {
            crate::selection::enforce_case_binding(
                &case_dir,
                marks.case_id.as_deref(),
                &marks_path,
                crate::selection::ImportKind::Marks,
            )
            .map(|_| marks)
        }) {
            Ok(marks) => marks,
            Err(err) => return serde_json::json!({"ok": false, "error": err}).to_string(),
        };
    before_busy();
    // R4-B4: queue only while a job that drains the queue runs; any other
    // busy job is waited for briefly, then the client is told to retry.
    let _busy = match acquire_busy_for_marks(state, MARKS_BUSY_WAIT) {
        MarksBusy::Acquired(busy) => busy,
        MarksBusy::Queue => {
            return import_marks_during_enrichment(state, &case_dir, &marks_body, &marks);
        }
        MarksBusy::Refused(body) => return body,
    };
    // R4-B11: re-read under `busy` — open-case cannot switch the case any
    // more, and these marks were validated for `case_dir`.
    if state_lock(state).case_dir.as_deref() != Some(case_dir.as_path()) {
        return api_err(CASE_SWITCHED_ERROR);
    }
    // Anything queued during phase 2 is applied before this import.
    {
        let _gate = marks_gate();
        if let Err(err) = drain_pending_marks(state, &case_dir) {
            return api_err(&err);
        }
    }
    // P12: written atomically like the enrichment path — a torn file from
    // a crash mid-write must never be what import-marks reads.
    if let Err(err) = crate::util::write_text_atomic(&marks_path, &marks_body) {
        return api_err(&err.to_string());
    }
    let outcome = {
        let _gate = marks_gate();
        match crate::cli::handlers::import_marks_quiet(&case_dir, &marks_path) {
            Ok(outcome) => {
                resolve_queue_conflicts(&case_dir, &outcome, marks.base_revisions.as_ref());
                state_lock(state).marks_epoch += 1;
                outcome
            }
            Err(err) => return api_err(&err),
        }
    };
    let refresh_report = marks.batch.as_ref().is_none_or(|batch| batch.is_last());
    let mut report_error: Option<String> = None;
    if refresh_report {
        let case_text = case_dir.to_string_lossy().to_string();
        let refreshed = runner(&["make-report".into(), case_text]);
        // R12-S2: a recovered journal kept only for the stale report goes
        // once the report is rendered again (never a live finalize's).
        if refreshed.is_ok() && state_lock(state).phase != "finalizing" {
            super::finalize_journal::clear_if_resolved(&case_dir, state);
        }
        let mut guard = state_lock(state);
        match refreshed {
            Ok(_) => {
                // R11-S5: the report on disk is current again.
                guard.report_stale = false;
                guard
                    .logs
                    .push("판독 마크를 반영해 보고서를 갱신했습니다.".into())
            }
            // R4-B7: the marks ARE stored — reporting the save as failed
            // made the viewer retry (and conflict with itself). The report
            // failure is reported separately and stays visible.
            Err(err) => {
                let message = format!(
                    "판독 마크는 저장했지만 보고서를 갱신하지 못했습니다 — 최종화 전에 다시 생성됩니다: {err}"
                );
                guard.logs.push(format!("경고: {message}"));
                guard.warnings.push((4, message));
                report_error = Some(err);
            }
        }
        if !outcome.conflicts.is_empty() {
            guard.logs.push(format!(
                "판독 마크 {}건은 다른 창에서 먼저 바뀌어 적용하지 않았습니다 — 뷰어에서 확인하십시오.",
                outcome.conflicts.len()
            ));
        }
    }
    let mut body: serde_json::Value = serde_json::from_str(&import_marks_response(
        &marks,
        &outcome,
        None,
        refresh_report && report_error.is_none(),
    ))
    .unwrap_or_else(|_| serde_json::json!({"ok": true}));
    if let Some(err) = report_error {
        body["report_error"] = serde_json::Value::String(err);
    }
    body.to_string()
}
