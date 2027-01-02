use crate::audit;
use crate::tool_policy::{command_version, require_case_output_path, resolve_tool_binary};
use crate::util::{json_escape, now_unix, unique_available_path};
use crate::video_export::{resolve_video_source, sanitize_filename};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Transcode-class lanes default to no wall-clock cap (large legitimate
/// media can encode for a long time), but a hung decode must never wedge
/// the examiner's session forever: this hard ceiling only catches hangs,
/// not slow work. Callers can pass a larger value via options later.
const TRANSCODE_HARD_TIMEOUT_SECS: u64 = 600;

#[derive(Debug, Clone)]
pub struct ProxyOptions {
    pub output_path: Option<PathBuf>,
    pub max_width: u32,
    /// Timeout in seconds for the ffmpeg run (None = hard default above).
    pub timeout_secs: Option<u64>,
}

impl Default for ProxyOptions {
    fn default() -> Self {
        Self {
            output_path: None,
            max_width: 1280,
            timeout_secs: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ThumbnailOptions {
    pub output_path: Option<PathBuf>,
    pub time_seconds: f64,
    /// Playback clock as in export-video; otherwise seconds from file start.
    pub playback_time: bool,
    /// Timeout in seconds for the ffmpeg run (None = hard default above).
    pub timeout_secs: Option<u64>,
}

impl Default for ThumbnailOptions {
    fn default() -> Self {
        Self {
            output_path: None,
            time_seconds: 0.0,
            playback_time: false,
            timeout_secs: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DerivedArtifact {
    pub source_path: PathBuf,
    pub output_path: PathBuf,
    pub kind: String,
    pub created_unix: u64,
}

pub fn generate_proxy(
    case_dir: &Path,
    selector: &str,
    options: &ProxyOptions,
) -> Result<DerivedArtifact, String> {
    if options.max_width < 160 {
        return Err("--max-width must be at least 160".to_string());
    }
    let source_path = resolve_video_source(case_dir, selector)?;
    crate::video_export::media_path(&source_path)?;
    crate::dav::refuse_mixed_channels(&source_path, "프록시")?;
    let created_unix = now_unix()?;
    let output_path = if let Some(output_path) = &options.output_path {
        require_case_output_path(case_dir, output_path, "proxy")?;
        if output_path.exists() {
            return Err(format!(
                "output already exists: {} (choose a new --output path)",
                output_path.display()
            ));
        }
        output_path.clone()
    } else {
        // D5: path-free name — `proxy_<record id>_<hash8>.mp4`, never the
        // (often absolute) selector itself. Not reserved: an empty
        // placeholder left by a failure would be taken for the proxy.
        let record_id = artifact_record_id(case_dir, selector, &source_path);
        case_dir.join("artifacts/proxies").join(artifact_file_name(
            "proxy",
            &record_id,
            &source_path,
            "mp4",
        ))
    };
    ensure_parent(&output_path)?;

    let ffmpeg = resolve_tool_binary("ffmpeg", &["ffmpeg"])
        .map_err(|err| format!("{err} (install FFmpeg and ensure ffmpeg is in PATH)"))?;
    // A build without libx264 (e.g. the BtbN build the installer fetches):
    // use the best H.264 encoder this build really has (recorded in the
    // proxy log).
    let encoders = crate::ffmpeg_encoders::for_binary(&ffmpeg);
    // Fix round 16: a proxy frame too large for h264_mf (a tall portrait
    // video) uses the next working encoder — never a smaller proxy than
    // asked; the proxy log's note says why.
    let codecs = crate::ffmpeg_encoders::choice_for_frame(
        &ffmpeg,
        &encoders,
        crate::ffmpeg_encoders::output_frame_if_h264_mf(
            &encoders,
            &source_path,
            Some(options.max_width),
        ),
    );
    // Fix round 12 L2 (as round 11 H5 for exports): the version of the
    // binary that encodes, asked BEFORE encoding from the same resolved
    // path — asked afterwards by bare name, a guided install finishing
    // meanwhile would record the new build for a proxy made by the old one.
    let ffmpeg_version = command_version(&ffmpeg, &["ffmpeg"], "-version");
    // A range marked on the proxy is cut from the source: same pictures,
    // same times.
    let source = crate::video_export::MediaSource::probe(&source_path);
    let timing = crate::ffmpeg_encoders::source_timing_args(
        &ffmpeg_version,
        source.time_base(),
        codecs.video,
    );
    let input_sha = crate::media_receipt::review_digest(&source_path)?;
    if audit::indexed_source_hash(case_dir, selector, &source_path)
        .is_some_and(|s| !s.eq_ignore_ascii_case(&input_sha))
    {
        return Err("proxy input differs from index, rescan before generating a proxy".into());
    }
    let mut args = proxy_ffmpeg_args(&source_path, &output_path, options, &codecs, &timing);
    let mut artifact = DerivedArtifact {
        source_path,
        output_path,
        kind: "proxy".to_string(),
        created_unix,
    };
    encode_artifact(
        &ffmpeg,
        &mut args,
        &mut artifact,
        &input_sha,
        options.timeout_secs,
        options.output_path.is_none(),
    )?;
    append_artifact_log(
        case_dir,
        "artifacts/proxies/proxy-log.jsonl",
        &artifact,
        &args,
        &format!(
            "{},\"source_warnings\":{}",
            codecs.audit_fields(),
            audit::json_string_array(&source.warnings)
        ),
        &ffmpeg_version,
        Some(&input_sha),
    )?;
    for warning in &source.warnings {
        crate::util::print_result_warning(&format!("{selector}: {warning}"));
    }
    Ok(artifact)
}

fn encode_artifact(
    ffmpeg: &str,
    args: &mut [String],
    artifact: &mut DerivedArtifact,
    input_sha: &str,
    timeout: Option<u64>,
    automatic: bool,
) -> Result<(), String> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let output = &artifact.output_path;
    let kind = &artifact.kind;
    if let Some(parent) = output.parent() {
        for (path, result) in crate::join::sweep_stale_parts(parent) {
            if let Err(err) = result {
                eprintln!("warning: {err} ({})", path.display());
            }
        }
    }
    // A full-length final name may leave no room for the pid suffix.
    // The muxer is explicit for proxies, so only pictures need an extension.
    let part = loop {
        let seq = NEXT.fetch_add(1, Ordering::Relaxed);
        let short = output.with_file_name(format!("{kind}-{seq}"));
        let mut part = crate::join::pid_part_path(&short, std::process::id());
        if kind == "thumbnail"
            && let Some(ext) = output.extension()
        {
            part.add_extension(ext);
        }
        match std::fs::File::create_new(&part) {
            Ok(_) => break part,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("failed to reserve temporary {kind}: {e}")),
        }
    };
    let encode = || {
        let mut command = Command::new(ffmpeg);
        command.args(&args[..args.len() - 1]).arg(&part);
        let result = crate::util::run_with_timeout(
            &mut command,
            Some(timeout.unwrap_or(TRANSCODE_HARD_TIMEOUT_SECS)),
        )
        .map_err(|err| format!("failed to run ffmpeg for {kind}: {err}"))?;
        if !result.status.success() {
            return Err(format!(
                "{kind} generation failed: {}",
                String::from_utf8_lossy(&result.stderr).trim()
            ));
        }
        if part.metadata().map_or(0, |meta| meta.len()) == 0 {
            return Err("ffmpeg reported success but wrote no output bytes".to_string());
        }
        if crate::media_receipt::review_digest(&artifact.source_path)? != input_sha {
            return Err(format!("{kind} source changed during encoding"));
        }
        publish_artifact(&part, output, automatic)
    };
    let published = encode().inspect_err(|_| {
        let _ = crate::join::remove_file_retry(&part);
    })?;
    args[args.len() - 1] = audit::path_string(&published);
    artifact.output_path = published;
    Ok(())
}

fn publish_artifact(part: &Path, output: &Path, automatic: bool) -> Result<PathBuf, String> {
    let mut path = output.to_owned();
    loop {
        if crate::join::publish_part_as(part, &path)? {
            return Ok(path);
        }
        // Only an automatic name may change if another writer got there first.
        if automatic {
            let next = unique_available_path(output);
            if next != path {
                path = next;
                continue;
            }
        }
        return Err(format!(
            "output already exists: {} (choose a new --output path)",
            path.display()
        ));
    }
}

pub fn generate_thumbnail(
    case_dir: &Path,
    selector: &str,
    options: &ThumbnailOptions,
) -> Result<DerivedArtifact, String> {
    if options.time_seconds.is_sign_negative() || !options.time_seconds.is_finite() {
        return Err("--time must be a non-negative finite number".to_string());
    }
    let source_path = resolve_video_source(case_dir, selector)?;
    crate::video_export::media_path(&source_path)?;
    let indexed = audit::indexed_source_hash(case_dir, selector, &source_path);
    let input_sha = crate::video_export::thumbnail_input_hash(&source_path, indexed.as_deref())?;
    let (relative, input_seek) = crate::video_export::thumbnail_position(
        &source_path,
        options.time_seconds,
        options.playback_time,
    )?;
    let (basis, seek) = if options.playback_time {
        ("playback", crate::video_export::picture_seek(relative))
    } else {
        ("relative", format!("{relative:.3}"))
    };
    let created_unix = now_unix()?;
    let ffmpeg = resolve_tool_binary("ffmpeg", &["ffmpeg"])
        .map_err(|err| format!("{err} (install FFmpeg and ensure ffmpeg is in PATH)"))?;
    let output_path = if let Some(output_path) = &options.output_path {
        require_case_output_path(case_dir, output_path, "thumbnail")?;
        if output_path.exists() {
            return Err(format!(
                "output already exists: {} (choose a new --output path)",
                output_path.display()
            ));
        }
        output_path.clone()
    } else {
        // D5: path-free name — `thumb_<record id>_<hash8>.jpg`.
        let record_id = artifact_record_id(case_dir, selector, &source_path);
        case_dir
            .join("artifacts/thumbnails")
            .join(artifact_file_name("thumb", &record_id, &source_path, "jpg"))
    };
    ensure_parent(&output_path)?;

    let mut args = thumbnail_ffmpeg_args(&source_path, &output_path, seek, input_seek);
    // Fix round 12 L2: asked before running, from the resolved path.
    let ffmpeg_version = command_version(&ffmpeg, &["ffmpeg"], "-version");
    let mut artifact = DerivedArtifact {
        source_path,
        output_path,
        kind: "thumbnail".to_string(),
        created_unix,
    };
    encode_artifact(
        &ffmpeg,
        &mut args,
        &mut artifact,
        &input_sha,
        options.timeout_secs,
        options.output_path.is_none(),
    )?;
    append_artifact_log(
        case_dir,
        "artifacts/thumbnails/thumbnail-log.jsonl",
        &artifact,
        &args,
        &format!(
            ",\"time_basis\":\"{basis}\",\"requested_seconds\":{:?},\"relative_seconds\":{relative:?}",
            options.time_seconds
        ),
        &ffmpeg_version,
        Some(&input_sha),
    )
    .inspect_err(|_| {
        let _ = std::fs::remove_file(&artifact.output_path);
    })?;
    Ok(artifact)
}

/// D5: the path-free file name of a derived artifact:
/// `<kind>_<record id>_<hash8>.<ext>` (contract §8: `proxy_<record_id>_
/// <hash8>.mp4`, `thumb_<record_id>_<hash8>.jpg`). The record id is
/// sanitized for the file system; `hash8` is the first 8 hex digits of the
/// SHA-256 of the source path, so two sources behind one id (a re-scanned
/// case) never share a name, while the name reveals nothing of the path.
pub fn artifact_file_name(kind: &str, record_id: &str, source_path: &Path, ext: &str) -> String {
    format!(
        "{kind}_{}_{}.{ext}",
        sanitize_filename(record_id),
        source_hash8(source_path)
    )
}

/// First 8 hex digits of the SHA-256 of the source path as a string.
pub fn source_hash8(source_path: &Path) -> String {
    crate::sha256::digest_bytes(audit::path_string(source_path).as_bytes())[..8].to_string()
}

/// The record id a derived artifact of `selector` is filed under (D5): the
/// indexed video id, the carve id, `inode:<offset>:<inode>` for a
/// recovered file, the joined record id — or `file` for a source FrameTrace
/// has no record of. Never a path.
pub fn artifact_record_id(case_dir: &Path, selector: &str, source_path: &Path) -> String {
    let source = audit::path_string(source_path);
    // Only an existing case database is consulted (a lookup never creates one).
    if crate::case_db::case_db_path(case_dir).is_file()
        && let Ok(rows) = crate::case_db::load_video_ids(case_dir)
        && let Some(row) = rows.iter().find(|row| row.id == selector).or_else(|| {
            rows.iter()
                .find(|row| row.source_path == selector || row.source_path == source)
        })
    {
        return row.id.clone();
    }
    let same_file = |logged: &str| {
        let resolved = crate::util::resolve_case_artifact_path(case_dir, logged);
        resolved == source_path
            || audit::canonical_or_original(&resolved) == audit::canonical_or_original(source_path)
    };
    // R9 P3: only entries usable here name an artifact's record.
    let log_entries = |rel: &str| -> Vec<serde_json::Value> {
        audit::read_lane_rows(&case_dir.join(rel))
            .map(|lane| lane.usable_values())
            .unwrap_or_default()
    };
    let text = |value: &serde_json::Value, key: &str| {
        value.get(key).and_then(|v| v.as_str()).map(str::to_string)
    };
    for entry in log_entries("artifacts/carved/carve-log.jsonl").iter().rev() {
        if let (Some(id), Some(output)) = (text(entry, "id"), text(entry, "output_path"))
            && (id == selector || same_file(&output))
        {
            return id;
        }
    }
    for entry in log_entries("evidence/logs/tsk-audit.jsonl").iter().rev() {
        if text(entry, "event").as_deref() != Some("recover-inode") {
            continue;
        }
        if let Some(output) = text(entry, "output_path")
            && same_file(&output)
        {
            return crate::tsk::recovered_record_id(entry);
        }
    }
    for entry in log_entries("artifacts/joined/join-log.jsonl").iter().rev() {
        let entry = crate::join::with_record_id(entry.clone());
        if let (Some(id), Some(output)) = (text(&entry, "record_id"), text(&entry, "output_path"))
            && (id == selector || same_file(&output))
        {
            return id;
        }
    }
    "file".to_string()
}

/// The proxies of the case in the order they are to be used: path-free names
/// before older ones, and of one record's the last made (`_001`, a later
/// time stamp) first. Empty files (names reserved by a killed run) are none.
pub fn proxy_names(case_dir: &Path) -> Vec<String> {
    matching_proxy_names(case_dir, None, &mut Default::default(), None, |_| true)
}

pub(crate) fn viewer_proxy_names(
    case_dir: &Path,
    index: Option<&serde_json::Value>,
    sources: &mut crate::media_receipt::ReviewSources,
) -> Vec<String> {
    matching_proxy_names(
        case_dir,
        index.and_then(|index| index["videos"].as_array().map(Vec::as_slice)),
        sources,
        None,
        |_| true,
    )
}

fn proxy_key(name: &str) -> Option<(&str, &str)> {
    let body = name.strip_prefix("proxy_")?.strip_suffix(".mp4")?;
    let body = match body.rsplit_once('_') {
        Some((head, tail))
            if matches!(tail.len(), 3 | 4) && tail.bytes().all(|b| b.is_ascii_digit()) =>
        {
            head
        }
        _ => body,
    };
    let (stem, hash) = body.rsplit_once('_')?;
    (!stem.is_empty() && hash.len() == 8 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
        .then_some((stem, hash))
}

/// The same receipt-verified inventory drives queue reuse and playback.
/// Older TSV-only cases used "file" as the record stem.
#[derive(Default)]
pub(crate) struct ProxyInventory {
    fresh: std::collections::HashMap<(String, String), String>,
    legacy: std::collections::HashMap<String, String>,
}
impl ProxyInventory {
    pub(crate) fn new(names: &[String]) -> Self {
        let mut inventory = Self::default();
        for name in names {
            if let Some((stem, hash)) = proxy_key(name) {
                inventory
                    .fresh
                    .entry((stem.to_owned(), hash.to_ascii_lowercase()))
                    .or_insert_with(|| name.clone());
            }
            for (at, _) in name.match_indices("_proxy_") {
                inventory
                    .legacy
                    .entry(name[..at].to_string())
                    .or_insert_with(|| name.clone());
            }
        }
        inventory
    }

    pub(crate) fn lookup(
        &self,
        id: &str,
        source: Option<&Path>,
        logged_path: Option<&str>,
        ambiguous: bool,
    ) -> Option<&String> {
        let key = sanitize_filename(id);
        if let Some(path) = source {
            let find = |p: &Path| self.fresh.get(&(key.clone(), source_hash8(p)));
            if let Some(name) = find(path).or_else(|| {
                crate::util::canonicalize_display(path)
                    .ok()
                    .as_deref()
                    .and_then(find)
            }) {
                return Some(name);
            }
        }
        if !ambiguous && let Some(name) = self.legacy.get(&key) {
            return Some(name);
        }
        logged_path.and_then(|p| self.legacy.get(&sanitize_filename(p)))
    }
}

pub(crate) fn indexed_proxies(
    case_dir: &Path,
    index: &serde_json::Value,
) -> std::collections::HashMap<String, PathBuf> {
    let names = viewer_proxy_names(case_dir, Some(index), &mut Default::default());
    let inventory = ProxyInventory::new(&names);
    let tsv_only = !crate::case_db::case_db_path(case_dir).is_file();
    let mut result = std::collections::HashMap::new();
    for row in index["videos"].as_array().into_iter().flatten() {
        let (Some(id), Some(source)) = (row["id"].as_str(), crate::model::record_os_path(row))
        else {
            continue;
        };
        let name = inventory
            .lookup(id, Some(&source), None, false)
            .or_else(|| {
                if tsv_only {
                    inventory.lookup("file", Some(&source), None, true)
                } else {
                    None
                }
            });
        if let Some(name) = name {
            result.insert(
                id.to_string(),
                case_dir.join("artifacts/proxies").join(name),
            );
        }
    }
    result
}

struct ProxySource<'a> {
    id: &'a str,
    sha256: Option<&'a str>,
    size_bytes: Option<u64>,
    modified_unix: Option<u64>,
    modified_nanos: Option<u32>,
}

fn matching_proxy_names(
    case_dir: &Path,
    videos: Option<&[serde_json::Value]>,
    sources: &mut crate::media_receipt::ReviewSources,
    selected: Option<&Path>,
    matches: impl Fn(&str) -> bool,
) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(case_dir.join("artifacts/proxies"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            entry.file_type().is_ok_and(|kind| kind.is_file())
                && entry.metadata().is_ok_and(|meta| meta.len() > 0)
        })
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".mp4") && matches(name))
        .collect();
    if !names.is_empty() {
        let directory = case_dir.join("artifacts/proxies");
        let indexed = case_dir
            .join("db/videos.jsonl")
            .try_exists()
            .unwrap_or(true);
        // TSV-only cases predate source digests and support legacy proxies.
        let indexed = indexed
            || match std::fs::read(case_dir.join("db/video_index.json")) {
                Ok(bytes) => {
                    serde_json::from_slice::<serde_json::Value>(&bytes).map_or(true, |v| {
                        v["videos"]
                            .as_array()
                            .is_none_or(|rows| rows.iter().any(|row| row["sha256"].is_string()))
                    })
                }
                Err(e) => e.kind() != std::io::ErrorKind::NotFound,
            };
        let rows;
        let hashes: std::collections::HashMap<_, _> = if let Some(videos) = videos {
            videos
                .iter()
                .filter(|r| !r["source_path_raw_hex"].is_string())
                .filter_map(|r| {
                    Some((
                        Path::new(r["source_path"].as_str()?),
                        ProxySource {
                            id: r["id"].as_str()?,
                            sha256: r["sha256"].as_str(),
                            size_bytes: r["size_bytes"].as_u64(),
                            modified_unix: r["modified_unix"].as_u64(),
                            modified_nanos: r["modified_nanos"]
                                .as_u64()
                                .and_then(|n| n.try_into().ok()),
                        },
                    ))
                })
                .collect()
        } else {
            rows = match crate::scan::read_index_rows(case_dir) {
                Ok(index) => index.rows,
                Err(e) => {
                    eprintln!("warning: {e}");
                    return vec![];
                }
            };
            rows.iter()
                .filter(|row| row.source_path_raw_hex.is_none())
                .map(|row| {
                    (
                        Path::new(&row.source_path),
                        ProxySource {
                            id: &row.id,
                            sha256: row.sha256.as_deref(),
                            size_bytes: row.size_bytes,
                            modified_unix: row.modified_unix,
                            modified_nanos: None,
                        },
                    )
                })
                .collect()
        };
        let by_id: std::collections::HashMap<_, _> =
            hashes.iter().map(|(&path, row)| (row.id, path)).collect();
        let lane = match audit::read_lane_rows_cached(&directory.join("proxy-log.jsonl")) {
            Ok(lane) => lane,
            Err(e) => {
                eprintln!("warning: {e}");
                return vec![];
            }
        };
        let logs: std::collections::HashMap<_, _> = lane
            .usable()
            .filter_map(|entry| {
                let v = &entry.value;
                Some((Path::new(v["output_path"].as_str()?).file_name()?, v))
            })
            .collect();
        let read_outs = crate::read_out::ReadOuts::load(case_dir);
        let mut unverified = false;
        names.retain(|name| {
            let Some(event) = logs.get(std::ffi::OsStr::new(name)) else {
                unverified = true;
                return !indexed;
            };
            let (Some(path), Some(output)) = (
                event["source_path"].as_str(),
                event["output_sha256"].as_str(),
            ) else {
                unverified = true;
                return !indexed;
            };
            let source = Path::new(path);
            // A custom output name can claim a different record than the receipt.
            let differs = |expected: &Path| {
                expected != source
                    && crate::scan::source_key(expected) != crate::scan::source_key(source)
            };
            let wrong_source = |key: &str| by_id.get(key).is_some_and(|path| differs(path));
            // A TSV-only case may have neither an id in the name nor a
            // JSONL row. Its proxy_file_<hash> still identifies a path.
            if selected.is_some_and(differs)
                || proxy_key(name).is_some_and(|(key, hash)| {
                    wrong_source(key)
                        || (key == "file" && !hash.eq_ignore_ascii_case(&source_hash8(source)))
                })
                || name
                    .match_indices("_proxy_")
                    .any(|(at, _)| wrong_source(&name[..at]))
            {
                return false;
            }
            let row = hashes.get(source);
            let expected = match read_outs.at(source) {
                Some(crate::read_out::ReadOut::Foreign(_)) => return false,
                Some(crate::read_out::ReadOut::Confirmed(sha256)) => Some(sha256.as_str()),
                // Made of the file there now, or not: its own hash says.
                Some(_) => None,
                None => row.and_then(|r| r.sha256),
            };
            if let Some(sha) = event["source_sha256"].as_str() {
                if !sources.source_matches(source, expected, sha, event["source_stamp"].as_str()) {
                    return false;
                }
            } else {
                unverified = true;
                if expected
                    .zip(event["source_index_sha256"].as_str())
                    .is_some_and(|(a, b)| !a.eq_ignore_ascii_case(b))
                {
                    return false;
                }
                if indexed
                    && !row.is_some_and(|r| {
                        sources.legacy_source(
                            source,
                            r.size_bytes,
                            r.modified_unix,
                            r.modified_nanos,
                            event["created_unix"].as_u64(),
                        )
                    })
                {
                    return false;
                }
            }
            crate::media_receipt::matches(
                &directory.join(name),
                output,
                event["output_stamp"].as_str(),
            )
        });
        if unverified {
            eprintln!("warning: legacy proxy without source digest, identity unverified");
        }
    }
    names.sort_unstable_by(|a, b| {
        let older = |name: &str| !name.starts_with("proxy_");
        older(a).cmp(&older(b)).then_with(|| b.cmp(a))
    });
    names
}

/// Absolute paths of [`proxy_names`], in that order (the viewers take the
/// first that fits).
pub fn proxy_listing(case_dir: &Path) -> Vec<String> {
    let dir = case_dir.join("artifacts/proxies");
    proxy_paths(&dir, &proxy_names(case_dir))
}
pub(crate) fn proxy_paths(dir: &Path, names: &[String]) -> Vec<String> {
    names
        .iter()
        .map(|name| audit::path_string(&audit::canonical_or_original(&dir.join(name))))
        .collect()
}

/// D5: the cached proxy of `selector`, if one exists: the newest of
/// [`existing_proxies`].
pub fn find_existing_proxy(case_dir: &Path, selector: &str) -> Option<PathBuf> {
    existing_proxies(case_dir, selector).into_iter().next()
}

/// Every proxy of `selector`, in the order of [`proxy_names`]: a path-free
/// `proxy_<record id>_<hash8>[_NNN].mp4`, or — backward compatible — a
/// proxy written before D5 under `<sanitize(selector)>_proxy_*.mp4`.
pub fn existing_proxies(case_dir: &Path, selector: &str) -> Vec<PathBuf> {
    let selected = resolve_video_source(case_dir, selector).ok();
    let stem = selected.as_deref().map(|source_path| {
        let record_id = artifact_record_id(case_dir, selector, source_path);
        format!(
            "proxy_{}_{}",
            sanitize_filename(&record_id),
            source_hash8(source_path)
        )
    });
    let path_free = |name: &str| {
        stem.as_deref()
            .and_then(|stem| name.strip_prefix(stem)?.strip_suffix(".mp4"))
            .is_some_and(|rest| {
                rest.is_empty()
                    || rest
                        .strip_prefix('_')
                        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            })
    };
    let legacy = format!("{}_proxy_", sanitize_filename(selector));
    let dir = case_dir.join("artifacts/proxies");
    matching_proxy_names(
        case_dir,
        None,
        &mut Default::default(),
        selected.as_deref(),
        |name| path_free(name) || name.starts_with(&legacy),
    )
    .into_iter()
    .map(|name| dir.join(name))
    .collect()
}

fn proxy_ffmpeg_args(
    source_path: &Path,
    output_path: &Path,
    options: &ProxyOptions,
    codecs: &crate::ffmpeg_encoders::CodecChoice,
    timing: &[String],
) -> Vec<String> {
    let scale = format!("scale='min({},{})':-2", options.max_width, "iw");
    let mut args = vec![
        "-y".to_string(),
        "-hide_banner".to_string(),
        "-i".to_string(),
        audit::path_string(source_path),
        "-vf".to_string(),
        scale,
        "-map".to_string(),
        "0:v:0".to_string(),
        "-map".to_string(),
        "0:a?".to_string(),
    ];
    args.extend_from_slice(timing);
    args.extend(codecs.video_args(crate::ffmpeg_encoders::Purpose::Proxy));
    args.extend([
        "-c:a".to_string(),
        codecs.audio.to_string(),
        "-movflags".to_string(),
        "+faststart".to_string(),
        "-f".to_string(),
        "mp4".to_string(),
        audit::path_string(output_path),
    ]);
    args
}

fn thumbnail_ffmpeg_args(
    source_path: &Path,
    output_path: &Path,
    seek: String,
    input_seek: bool,
) -> Vec<String> {
    let mut args = vec!["-y".to_string(), "-hide_banner".to_string()];
    let input = ["-i".to_string(), audit::path_string(source_path)];
    let position = ["-ss".to_string(), seek];
    if input_seek {
        args.extend(position);
        args.extend(input);
    } else {
        args.extend(input);
        args.extend(position);
    }
    args.extend([
        "-map".to_string(),
        "0:v:0".to_string(),
        "-frames:v".to_string(),
        "1".to_string(),
        "-q:v".to_string(),
        "3".to_string(),
        // One picture, the name as given: `%d` in it is not a counter.
        "-update".to_string(),
        "1".to_string(),
        audit::path_string(output_path),
    ]);
    args
}

fn ensure_parent(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("failed to create output directory: {err}"))?;
    }
    Ok(())
}

fn append_artifact_log(
    case_dir: &Path,
    relative_log: &str,
    artifact: &DerivedArtifact,
    command_args: &[String],
    audit_fields: &str,
    ffmpeg_version: &str,
    measured: Option<&str>,
) -> Result<(), String> {
    let path = case_dir.join(relative_log);
    let source_sha256 = audit::indexed_source_hash(
        case_dir,
        &artifact.source_path.to_string_lossy(),
        &artifact.source_path,
    );
    let output_stamp = crate::media_receipt::stamp(&artifact.output_path);
    let input_stamp = crate::media_receipt::stamp(&artifact.source_path);
    if let Some(hash) = measured
        && !crate::media_receipt::matches(&artifact.source_path, hash, None)
    {
        return Err("source changed before logging".into());
    }
    let output_sha256 = audit::digest_file(&artifact.output_path)?;
    let line = format!(
        "{{\"schema_version\":2,\"event\":\"make-{}\",\"created_unix\":{},\"kind\":\"{}\",\"source_path\":\"{}\",\"source_sha256\":{},\"source_index_sha256\":{},\"source_stamp\":{},\"output_stamp\":{},\"output_path\":\"{}\",\"output_sha256\":\"{}\",\"ffmpeg_version\":\"{}\",\"command\":\"ffmpeg\",\"command_args\":{}{}}}",
        json_escape(&artifact.kind),
        artifact.created_unix,
        json_escape(&artifact.kind),
        json_escape(&artifact.source_path.to_string_lossy()),
        audit::optional_string(measured),
        audit::optional_string(source_sha256.as_deref()),
        audit::optional_string(input_stamp.as_deref()),
        audit::optional_string(output_stamp.as_deref()),
        json_escape(&artifact.output_path.to_string_lossy()),
        json_escape(&output_sha256),
        json_escape(ffmpeg_version),
        audit::json_string_array(command_args),
        audit_fields
    );
    audit::append_chained_jsonl(&path, &line)
}

#[cfg(test)]
mod tests {
    use super::{ProxyOptions, ThumbnailOptions, proxy_ffmpeg_args, thumbnail_ffmpeg_args};
    use std::path::Path;

    /// Fix round 12 L2: the proxy/thumbnail audit line records the version
    /// the caller asked before encoding, never a fresh bare-name query made
    /// after the artifact was written.
    #[test]
    fn artifact_log_records_the_version_asked_before_encoding() {
        let case = std::env::temp_dir().join(format!("ft-artifact-ver-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&case);
        let proxies = case.join("artifacts/proxies");
        std::fs::create_dir_all(&proxies).unwrap();
        let output = proxies.join("proxy.mp4");
        std::fs::write(&output, b"proxy").unwrap();
        let artifact = super::DerivedArtifact {
            source_path: case.join("in.mp4"),
            output_path: output,
            kind: "proxy".to_string(),
            created_unix: 1,
        };
        super::append_artifact_log(
            &case,
            "artifacts/proxies/proxy-log.jsonl",
            &artifact,
            &["-i".to_string()],
            "",
            "ffmpeg version OLD-BUILD-before-install",
            None,
        )
        .unwrap();
        let log = std::fs::read_to_string(proxies.join("proxy-log.jsonl")).unwrap();
        let line: serde_json::Value = serde_json::from_str(log.lines().next().unwrap()).unwrap();
        assert_eq!(
            line["ffmpeg_version"], "ffmpeg version OLD-BUILD-before-install",
            "{line}"
        );
        let _ = std::fs::remove_dir_all(&case);
    }

    /// The path of a video is still found when `db/videos.jsonl` has no row
    /// for it, and so is its hash: a replaced file is refused, whichever
    /// store is left.
    #[test]
    fn thumbnail_input_is_checked_against_any_store_that_has_its_hash() {
        let case = crate::util::unique_dir(&std::env::temp_dir().join("ft-thumb-stores"));
        let case = crate::util::canonicalize_display(&case).unwrap();
        let db = case.join("db");
        let media = case.join("media");
        for dir in [&db, &media] {
            std::fs::create_dir(dir).unwrap();
        }
        for name in ["a.mp4", "b.mp4"] {
            std::fs::write(media.join(name), name).unwrap();
        }
        crate::scan::scan_folder(
            &case,
            &media,
            &crate::model::ScanOptions {
                hash_files: true,
                use_ffprobe: false,
                ..Default::default()
            },
            crate::checkpoint::ResumeMode::Auto,
            None,
        )
        .unwrap();
        let other = std::fs::read_to_string(db.join("videos.jsonl")).unwrap();
        let other = other.lines().nth(1).unwrap();
        let hash = crate::sha256::digest_bytes(b"a.mp4");
        let paths = std::fs::read_to_string(db.join("video_paths.tsv")).unwrap();
        std::fs::write(media.join("a.mp4"), b"replaced").unwrap();
        let check = |store: &str| {
            for rows in ["", other] {
                std::fs::write(db.join("videos.jsonl"), rows).unwrap();
                let err =
                    super::generate_thumbnail(&case, "vid_000001", &ThumbnailOptions::default())
                        .unwrap_err();
                assert!(err.contains("differs from index"), "{store}: {err}");
            }
        };
        check("path index");
        std::fs::write(db.join("video_paths.tsv"), paths.replace(&hash, "")).unwrap();
        check("database");
        std::fs::remove_file(db.join("case.db")).unwrap();
        check("video_index.json");
        std::fs::remove_dir_all(case).unwrap();
    }

    /// A proxy that was never written (no ffmpeg, a timeout) must leave no
    /// file behind: the next click would play it as the finished proxy.
    #[test]
    fn failed_proxy_leaves_nothing_to_find() {
        let case_dir =
            std::env::temp_dir().join(format!("ft-artifact-failed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&case_dir);
        std::fs::create_dir_all(&case_dir).unwrap();
        let source = case_dir.join("src.avi");
        std::fs::write(&source, b"not a video").unwrap();
        let selector = crate::util::canonicalize_display(&source)
            .unwrap()
            .to_string_lossy()
            .to_string();
        let options = ProxyOptions {
            timeout_secs: Some(0),
            ..ProxyOptions::default()
        };
        super::generate_proxy(&case_dir, &selector, &options).unwrap_err();
        let left: Vec<_> = std::fs::read_dir(case_dir.join("artifacts/proxies"))
            .map(|entries| entries.flatten().map(|entry| entry.file_name()).collect())
            .unwrap_or_default();
        assert!(left.is_empty(), "{left:?}");
        assert_eq!(super::find_existing_proxy(&case_dir, &selector), None);
        let _ = std::fs::remove_dir_all(&case_dir);
    }

    /// Cases written by older builds can hold such an empty proxy.
    #[test]
    fn empty_proxy_file_is_not_an_existing_proxy() {
        let case_dir =
            std::env::temp_dir().join(format!("ft-artifact-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&case_dir);
        let proxies = case_dir.join("artifacts/proxies");
        std::fs::create_dir_all(&proxies).unwrap();
        let source = case_dir.join("src.avi");
        std::fs::write(&source, b"x").unwrap();
        let source = crate::util::canonicalize_display(&source).unwrap();
        let selector = source.to_string_lossy().to_string();
        let name = super::artifact_file_name("proxy", "file", &source, "mp4");
        std::fs::write(proxies.join(&name), b"").unwrap();
        assert_eq!(super::find_existing_proxy(&case_dir, &selector), None);
        let numbered = proxies.join(name.replace(".mp4", "_001.mp4"));
        std::fs::write(&numbered, b"p").unwrap();
        assert_eq!(
            super::find_existing_proxy(&case_dir, &selector),
            Some(numbered)
        );
        let _ = std::fs::remove_dir_all(&case_dir);
    }

    #[test]
    fn default_proxy_is_review_sized() {
        assert_eq!(ProxyOptions::default().max_width, 1280);
    }

    #[test]
    fn default_thumbnail_starts_at_zero() {
        assert_eq!(ThumbnailOptions::default().time_seconds, 0.0);
    }

    /// D5: derived-artifact names carry the record id and a short hash of
    /// the source path — never the path itself.
    #[test]
    fn artifact_names_are_path_free() {
        let source = Path::new(r"C:\Users\kim\Videos\cam1.mp4");
        let name = super::artifact_file_name("proxy", "vid_000001", source, "mp4");
        let hash8 = super::source_hash8(source);
        assert_eq!(name, format!("proxy_vid_000001_{hash8}.mp4"));
        assert_eq!(hash8.len(), 8);
        assert!(hash8.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(!name.contains("kim") && !name.contains("Users"), "{name}");
        assert_eq!(
            super::artifact_file_name("thumb", "join:abcdef0123456789", source, "jpg"),
            format!("thumb_join_abcdef0123456789_{hash8}.jpg")
        );
        // Another source behind the same id gets another name.
        assert_ne!(
            super::artifact_file_name("proxy", "vid_000001", Path::new("/e/other.mp4"), "mp4"),
            name
        );
    }

    /// D5: the cache lookup finds a path-free proxy, and still finds a proxy
    /// written before D5 under `<sanitize(selector)>_proxy_*`.
    #[test]
    fn find_existing_proxy_reads_new_and_legacy_names() {
        let case_dir =
            std::env::temp_dir().join(format!("frametrace-artifact-names-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&case_dir);
        std::fs::create_dir_all(case_dir.join("db")).unwrap();
        std::fs::create_dir_all(case_dir.join("artifacts/proxies")).unwrap();
        let source = case_dir.join("src.mp4");
        std::fs::write(&source, b"x").unwrap();
        let source = crate::util::canonicalize_display(&source).unwrap();
        let selector = source.to_string_lossy().to_string();
        assert_eq!(super::find_existing_proxy(&case_dir, &selector), None);

        let legacy = format!(
            "{}_proxy_1700000000.mp4",
            crate::video_export::sanitize_filename(&selector)
        );
        std::fs::write(case_dir.join("artifacts/proxies").join(&legacy), b"p").unwrap();
        assert_eq!(
            super::find_existing_proxy(&case_dir, &selector),
            Some(case_dir.join("artifacts/proxies").join(&legacy))
        );

        // A source FrameTrace has no record of is filed under `file`.
        let record_id = super::artifact_record_id(&case_dir, &selector, &source);
        assert_eq!(record_id, "file");
        let fresh = super::artifact_file_name("proxy", &record_id, &source, "mp4");
        let numbered = fresh.replace(".mp4", "_001.mp4");
        std::fs::write(case_dir.join("artifacts/proxies").join(&numbered), b"p").unwrap();
        assert_eq!(
            super::find_existing_proxy(&case_dir, &selector),
            Some(case_dir.join("artifacts/proxies").join(&numbered)),
            "a path-free name wins over a legacy one"
        );
        // Made again: the new one is used, not an unfinished one.
        let again = fresh.replace(".mp4", "_002.mp4");
        std::fs::write(case_dir.join("artifacts/proxies").join(&again), b"p").unwrap();
        std::fs::write(
            case_dir
                .join("artifacts/proxies")
                .join(fresh.replace(".mp4", "_003.mp4")),
            b"",
        )
        .unwrap();
        assert_eq!(
            super::find_existing_proxy(&case_dir, &selector),
            Some(case_dir.join("artifacts/proxies").join(&again))
        );
        // A carved output is filed under its carve id.
        std::fs::create_dir_all(case_dir.join("artifacts/carved")).unwrap();
        // R9 P3: a real (chained) lane — lane rows come through
        // `audit::read_lane_rows`, which trusts nothing past a chain break.
        crate::audit::append_chained_jsonl_keyed(
            &case_dir.join("artifacts/carved/carve-log.jsonl"),
            &serde_json::json!({"id": "carve_7", "output_path": selector}).to_string(),
            None,
        )
        .unwrap();
        assert_eq!(
            super::artifact_record_id(&case_dir, &selector, &source),
            "carve_7"
        );
        let _ = std::fs::remove_dir_all(&case_dir);
    }

    #[test]
    fn builds_artifact_command_args() {
        let proxy_args = proxy_ffmpeg_args(
            Path::new("in.mp4"),
            Path::new("proxy.mp4"),
            &ProxyOptions::default(),
            &crate::ffmpeg_encoders::CodecChoice::legacy_h264(),
            &[],
        );
        assert!(proxy_args.contains(&"libx264".to_string()));
        assert_eq!(proxy_args.last().map(String::as_str), Some("proxy.mp4"));

        let thumb_args = thumbnail_ffmpeg_args(
            Path::new("in.mp4"),
            Path::new("thumb.jpg"),
            "0.000".into(),
            false,
        );
        assert!(thumb_args.contains(&"-frames:v".to_string()));
        assert_eq!(thumb_args.last().map(String::as_str), Some("thumb.jpg"));
    }

    /// LGPL-like fake ffmpeg (no libx264, has h264_mf and aac) → h264_mf;
    /// a full build keeps libx264; a build with no H.264 → mpeg4.
    #[test]
    fn proxy_args_follow_detected_encoders() {
        use crate::ffmpeg_encoders::{self as enc, tests as fixtures};
        let dir = std::env::temp_dir().join(format!("ft-proxy-enc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let build = |name: &str, listing: &str| {
            let encoders = enc::for_binary(&fixtures::fake_ffmpeg(&dir.join(name), listing));
            assert!(encoders.probed());
            let codecs = encoders.choice(encoders.video(), encoders.aac());
            proxy_ffmpeg_args(
                Path::new("in.mp4"),
                Path::new("proxy.mp4"),
                &ProxyOptions::default(),
                &codecs,
                &[],
            )
        };
        let lgpl = build("lgpl", fixtures::LGPL);
        assert!(
            lgpl.windows(2).any(|w| w == ["-c:v", "h264_mf"]),
            "{lgpl:?}"
        );
        assert!(!lgpl.contains(&"libx264".to_string()));
        assert!(!lgpl.contains(&"-crf".to_string()));
        assert!(lgpl.windows(2).any(|w| w == ["-c:a", "aac"]));
        let full = build("full", fixtures::FULL);
        assert_eq!(
            full,
            proxy_ffmpeg_args(
                Path::new("in.mp4"),
                Path::new("proxy.mp4"),
                &ProxyOptions::default(),
                &enc::CodecChoice::legacy_h264(),
                &[]
            ),
            "a full build keeps the historical libx264 command"
        );
        let bare = build("bare", fixtures::BARE);
        assert!(bare.windows(2).any(|w| w == ["-c:v", "mpeg4"]), "{bare:?}");
        assert_eq!(bare.last().map(String::as_str), Some("proxy.mp4"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn redo_stale_proxy() {
    let dir = std::env::temp_dir().join(format!("ft-px-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("db")).unwrap();
    std::fs::create_dir_all(dir.join("artifacts/proxies")).unwrap();
    let src = dir.join("video.mp4");
    std::fs::write(&src, "new").unwrap();
    let row = serde_json::json!({"id":"vid_1","source_path":src,"sha256":audit::digest_file(&src).unwrap()});
    std::fs::write(dir.join("db/videos.jsonl"), row.to_string()).unwrap();
    std::fs::write(dir.join("artifacts/proxies/vid_1_proxy_01.mp4"), "old").unwrap();
    assert!(find_existing_proxy(&dir, "vid_1").is_none());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn redo_proxy_bytes() {
    let root = std::env::temp_dir().join(format!("ft-proxy-bytes-{}", std::process::id()));
    let dir = root.join("artifacts/proxies");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::create_dir_all(root.join("db")).unwrap();
    let mut rows = String::new();
    for n in 0..30 {
        let src = root.join(format!("v{n}.mp4"));
        std::fs::write(&src, n.to_string()).unwrap();
        let sha = audit::digest_file(&src).unwrap();
        rows.push_str(
            &serde_json::json!({"id":format!("vid_{n}"),"source_path":src,"sha256":sha})
                .to_string(),
        );
        rows.push('\n');
        let out = dir.join(artifact_file_name(
            "proxy",
            &format!("vid_{n}"),
            &src,
            "mp4",
        ));
        std::fs::write(&out, format!("proxy{n}")).unwrap();
        let artifact = DerivedArtifact {
            source_path: src,
            output_path: out,
            kind: "proxy".into(),
            created_unix: 1,
        };
        append_artifact_log(
            &root,
            "artifacts/proxies/proxy-log.jsonl",
            &artifact,
            &[],
            "",
            "synthetic",
            Some(&sha),
        )
        .unwrap();
    }
    std::fs::write(root.join("db/videos.jsonl"), rows).unwrap();
    assert_eq!(proxy_names(&root).len(), 30);
    std::fs::write(root.join("v0.mp4"), "x").unwrap();
    assert_eq!(proxy_names(&root).len(), 29);
    std::fs::rename(root.join("v1.mp4"), root.join("offline")).unwrap();
    assert_eq!(proxy_names(&root).len(), 29);
    let out = dir.join(&proxy_names(&root)[0]);
    std::fs::write(out, "corrupt proxy").unwrap();
    assert_eq!(proxy_names(&root).len(), 28);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn proxy_names_cannot_assign_a_logged_copy_to_another_recording() {
    let case = crate::util::unique_dir(&std::env::temp_dir().join("ft-proxy-owner"));
    let dir = case.join("artifacts/proxies");
    std::fs::create_dir_all(&dir).unwrap();
    let source = case.join("first.avi");
    let other = case.join("second.avi");
    std::fs::write(&source, "first").unwrap();
    std::fs::write(&other, "second").unwrap();
    let index = serde_json::json!({"videos":[
        {"id":"vid_000001","source_path":source},
        {"id":"vid_000002","source_path":other}
    ]});
    for name in [
        "vid_000002_proxy_1700000000.mp4".to_owned(),
        artifact_file_name("proxy", "vid_000002", &other, "mp4"),
        artifact_file_name("proxy", "file", &other, "mp4"),
        artifact_file_name("proxy", "vid_000001", &source, "mp4"),
    ] {
        let output = dir.join(name);
        std::fs::write(&output, "first proxy").unwrap();
        audit::append_chained_jsonl(&dir.join("proxy-log.jsonl"),
            &serde_json::json!({"source_path":source,"source_sha256":audit::digest_file(&source).unwrap(),
                "output_path":output,"output_sha256":audit::digest_file(&output).unwrap()}).to_string()).unwrap();
    }
    let found = indexed_proxies(&case, &index);
    assert!(found.contains_key("vid_000001"));
    assert!(!found.contains_key("vid_000002"));
    std::fs::create_dir(case.join("db")).unwrap();
    std::fs::write(
        case.join("db/video_paths.tsv"),
        format!(
            "id\tsource_path\trelative_path\nvid_000002\t{}\tsecond.avi\n",
            crate::scan::tsv_escape(&audit::path_string(&other))
        ),
    )
    .unwrap();
    assert!(resolve_video_source(&case, "vid_000002").is_ok());
    assert!(existing_proxies(&case, "vid_000002").is_empty());
    let name = artifact_file_name("proxy", "file", &other, "mp4").replace(".mp4", "_1000.mp4");
    let output = dir.join(name);
    std::fs::write(&output, "second proxy").unwrap();
    audit::append_chained_jsonl(&dir.join("proxy-log.jsonl"),
        &serde_json::json!({"source_path":other,"source_sha256":audit::digest_file(&other).unwrap(),
            "output_path":output,"output_sha256":audit::digest_file(&output).unwrap()}).to_string()).unwrap();
    assert_eq!(indexed_proxies(&case, &index)["vid_000002"], output);
    std::fs::remove_dir_all(case).unwrap();
}

#[test]
fn only_automatic_artifacts_retry_a_taken_name() {
    let dir = crate::util::unique_dir(&std::env::temp_dir().join("ft-photo-race"));
    let output = dir.join("frame.jpg");
    let part = dir.join("pending");
    std::fs::write(&part, "new").unwrap();
    std::fs::write(&output, "keep").unwrap();
    assert!(
        publish_artifact(&part, &output, false)
            .unwrap_err()
            .contains("already exists")
    );
    let saved = publish_artifact(&part, &output, true).unwrap();
    assert_eq!(saved, dir.join("frame_001.jpg"));
    assert_eq!(std::fs::read(&saved).unwrap(), b"new");
    assert_eq!(std::fs::read(&output).unwrap(), b"keep");
    assert!(!part.exists());
    std::fs::remove_dir_all(dir).unwrap();
}
