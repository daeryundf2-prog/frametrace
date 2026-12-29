use super::*;

/// Fingerprint of everything that decides carve output: canonical source
/// path, size+mtime, and the option set.
pub(super) fn carve_fingerprint(
    source_path: &Path,
    metadata: &std::fs::Metadata,
    options: &CarveOptions,
) -> String {
    fingerprint_for_time(source_path, metadata, options, false)
}

pub(super) fn fingerprint_for_time(
    source_path: &Path,
    metadata: &std::fs::Metadata,
    options: &CarveOptions,
    legacy: bool,
) -> String {
    let modified_unix = metadata
        .modified()
        .ok()
        .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| {
            if legacy {
                duration.as_secs() as u128
            } else {
                duration.as_nanos()
            }
        });
    checkpoint::fingerprint(&[
        "carve-file",
        &source_path.to_string_lossy(),
        &metadata.len().to_string(),
        &modified_unix
            .map(|value| value.to_string())
            .unwrap_or_else(|| "unknown".to_string()),
        &options.max_bytes.to_string(),
        &options.max_candidates.to_string(),
        &options.max_image_candidates.to_string(),
        &options.max_total_bytes.to_string(),
        &options.reassemble.to_string(),
        &options
            .scan_offset
            .map(|value| value.to_string())
            .unwrap_or_default(),
        &options
            .scan_length
            .map(|value| value.to_string())
            .unwrap_or_default(),
    ])
}

pub(super) fn replay_matches(path: &Path, prior: &CarveCheckpointState) -> Result<bool, String> {
    if prior.carved.is_empty() {
        return Ok(true);
    }
    let mut source = File::open(path).map_err(|e| e.to_string())?;
    for artifact in prior.carved.values() {
        source
            .seek(SeekFrom::Start(artifact.offset))
            .map_err(|e| e.to_string())?;
        let actual = crate::sha256::digest_reader((&mut source).take(artifact.size_bytes))
            .map_err(|e| e.to_string())?;
        if !actual.eq_ignore_ascii_case(&artifact.sha256) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Decoded prior-run carve progress: the latest signature-scan position
/// plus every completed artifact keyed by hit offset.
#[derive(Debug, Default)]
pub(super) struct CarveCheckpointState {
    /// Byte offset the signature scan had reached (0 = not started).
    pub(super) scan_offset: u64,
    /// Hits found up to that offset: the union of every line's `new_hits`
    /// (incremental format), or the last line's `hits` (older runs wrote
    /// the whole set each time).
    pub(super) hits: Vec<CarveHit>,
    /// Artifacts already carved, keyed by their hit's offset.
    pub(super) carved: HashMap<u64, CarvedArtifact>,
    /// Scan suppression state at the checkpoint: without these a resume
    /// inside a RIFF-declared span forgets the container boundary and
    /// re-floods `hits` with embedded Annex-B/JPEG anchors.
    pub(super) embedded_until: u64,
    pub(super) annexb_next_emit: u64,
    /// RIFF-declared suppression spans recorded so far (E3).
    pub(super) suppressed_spans: Vec<(u64, u64)>,
    /// Frame/pack chain state at the checkpoint (see `ScanSuppress`).
    pub(super) chain_until: u64,
    pub(super) ps_expect: u64,
    pub(super) ps_seen_until: u64,
    pub(super) segment_start: u64,
    /// Image-budget state at the checkpoint.
    pub(super) image_hits: usize,
    pub(super) image_limit_reached: bool,
    /// MP4 box-chain state at the checkpoint.
    pub(super) mp4_expect: u64,
    pub(super) mp4_seen_until: u64,
    pub(super) mp4_seen: u8,
}

/// Decodes a prior run's carve checkpoint lines into `CarveCheckpointState`.
pub(super) fn load_carve_checkpoint(
    checkpoint: &RunCheckpoint,
) -> Result<CarveCheckpointState, String> {
    let corrupt = |detail: String| {
        format!(
            "checkpoint {} is corrupt ({detail}); delete it or rerun with --no-resume",
            checkpoint.path().display()
        )
    };
    let mut state = CarveCheckpointState::default();
    for line in checkpoint.data_lines() {
        let value: serde_json::Value = serde_json::from_str(line)
            .map_err(|err| corrupt(format!("record line does not parse: {err}")))?;
        if let Some(scan) = value.get("scan") {
            state.scan_offset = scan
                .get("offset")
                .and_then(serde_json::Value::as_u64)
                .ok_or_else(|| corrupt("scan record is missing offset".to_string()))?;
            // Absent in checkpoints from before suppression persisted —
            // resuming without it only risks hit flooding, not corruption.
            state.embedded_until = scan
                .get("embedded_until")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            state.annexb_next_emit = scan
                .get("annexb_next_emit")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            // Absent before chain following: a resume inside a DHAV/PS/TS
            // stream then emits one extra chain-start hit at the boundary,
            // which only splits that candidate in two.
            let field = |key: &str| {
                scan.get(key)
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0)
            };
            state.chain_until = field("chain_until");
            state.ps_expect = field("ps_expect");
            state.ps_seen_until = field("ps_seen_until");
            state.segment_start = field("segment_start");
            state.image_hits = field("image_hits") as usize;
            state.mp4_expect = field("mp4_expect");
            state.mp4_seen_until = field("mp4_seen_until");
            state.mp4_seen = field("mp4_seen") as u8;
            state.image_limit_reached = scan
                .get("image_limit_reached")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            // Two line shapes: `hits`/`suppressed_spans` carry the whole
            // set so far (older runs; the last line wins), `new_hits`/
            // `new_spans` carry only the increment (appended). A run that
            // resumed an old checkpoint appends new-shape lines after the
            // old ones, which this order of operations handles. Absent
            // before E3: an older checkpoint resumes with no recorded
            // spans (its suppressed bytes go unreported, as they did when
            // that checkpoint was written).
            if let Some(spans) = scan.get("suppressed_spans") {
                state.suppressed_spans = serde_json::from_value(spans.clone()).map_err(|err| {
                    corrupt(format!("scan record suppressed_spans do not parse: {err}"))
                })?;
            }
            if let Some(spans) = scan.get("new_spans") {
                let new_spans: Vec<(u64, u64)> = serde_json::from_value(spans.clone())
                    .map_err(|err| corrupt(format!("scan record new_spans do not parse: {err}")))?;
                state.suppressed_spans.extend(new_spans);
            }
            if let Some(hits) = scan.get("hits") {
                state.hits = serde_json::from_value(hits.clone())
                    .map_err(|err| corrupt(format!("scan record hits do not parse: {err}")))?;
            }
            if let Some(hits) = scan.get("new_hits") {
                let new_hits: Vec<CarveHit> = serde_json::from_value(hits.clone())
                    .map_err(|err| corrupt(format!("scan record new_hits do not parse: {err}")))?;
                state.hits.extend(new_hits);
            }
        } else if let Some(carved_value) = value.get("carved") {
            let artifact: CarvedArtifact = serde_json::from_value(carved_value.clone())
                .map_err(|err| corrupt(format!("carved record does not parse: {err}")))?;
            state.carved.insert(artifact.offset, artifact);
        }
    }
    Ok(state)
}
