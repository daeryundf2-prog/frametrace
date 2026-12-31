//! Pipeline-driving API handlers: scan/E01/folder pipelines, verify-sources, recover, carve, sound.

use super::marks::{CASE_SWITCHED_ERROR, drain_pending_marks, marks_gate};
use super::*;

pub(crate) fn api_start(request: &Request, state: &SharedState) -> String {
    let e01_direct = body_value(&request.body, "e01_direct").as_deref() == Some("true");
    let input_kind = match body_value(&request.body, "input_kind").as_deref() {
        Some("e01") if e01_direct => InputKind::E01Direct,
        Some("e01") => InputKind::E01,
        _ => InputKind::Folder,
    };
    let source_text = match body_value(&request.body, "source_path") {
        Some(path) if !path.trim().is_empty() => path.trim().to_string(),
        _ => {
            return "{\"ok\":false,\"error\":\"증거 소스 경로를 입력하십시오.\"}".to_string();
        }
    };
    // Item 8 policy (see http::reject_remote_path): a typed UNC share is
    // honoured on this nonce-gated POST, device-namespace paths are not.
    // R20-S1/S3 (P34): both paths are normalized and checked again on the
    // normalized text (`bind_path`) — before `exists()` touches the
    // filesystem — so the bound case compares equal to the same folder
    // bound by /api/open-case, `--case` or the restored session.
    let source_path =
        match super::state::bind_path(Path::new(&source_text), super::http::reject_device_path) {
            Ok(path) => path,
            Err(reason) => return api_err(reason),
        };
    let typed_case_dir = match body_value(&request.body, "case_dir") {
        Some(dir) if !dir.trim().is_empty() => {
            match super::state::bind_path(Path::new(dir.trim()), super::http::reject_device_path) {
                Ok(dir) => Some(dir),
                Err(reason) => return api_err(reason),
            }
        }
        _ => None,
    };
    if let Err(err) = source_path.metadata() {
        if err.kind() != std::io::ErrorKind::NotFound {
            return api_err(&format!(
                "소스 경로를 확인할 수 없습니다 ({}): {err}",
                source_path.display()
            ));
        }
        return format!(
            "{{\"ok\":false,\"error\":{}}}",
            json_string(&format!(
                "소스 경로가 존재하지 않습니다: {}",
                source_path.display()
            ))
        );
    }
    // An image is read in place. Only the full export of an E01 to raw needs
    // libewf; without it the image is read in place, too, and the log says so.
    let image = input_kind != InputKind::Folder;
    let raw_image = image
        && !crate::ewf::is_ewf(&source_path)
        && !super::system::is_e01_first_segment(&source_text);
    let mut image_note = None;
    let input_kind = if raw_image {
        InputKind::E01Direct
    } else if input_kind == InputKind::E01 {
        match super::system::tool_probe("ewfinfo", "-V") {
            super::system::ToolProbe::Present => InputKind::E01,
            // R6: a slow first start is not "not installed".
            super::system::ToolProbe::TimedOut => {
                return api_err(&format!(
                    "ewfinfo 버전 확인이 {}초 안에 끝나지 않았습니다 — 도구가 없는 것이 아니라 응답이 늦습니다(백신 검사 등). 잠시 후 다시 시도하거나 FRAMETRACE_TOOL_PROBE_TIMEOUT(초)을 늘리십시오.",
                    crate::util::version_probe_timeout_secs()
                ));
            }
            _ => {
                image_note = Some(
                    "libewf 도구가 없어 raw로 추출하지 않고 E01을 바로 읽습니다 — 분석 결과는 같습니다.",
                );
                InputKind::E01Direct
            }
        }
    } else {
        input_kind
    };
    let with_hash = body_value(&request.body, "with_hash").as_deref() == Some("true");
    let with_ffprobe = body_value(&request.body, "with_ffprobe").as_deref() == Some("true");
    let with_deepfake = body_value(&request.body, "with_deepfake").as_deref() == Some("true");
    // Track S: a missing deepfake-lens is a distinct, actionable refusal
    // (`code: "tool_missing"`) instead of a pipeline that fails per file.
    if with_deepfake && let Some(refusal) = super::tools::deepfake_missing_refusal() {
        return refusal;
    }
    // Plan §2.2: measuring sound needs ffprobe to pick the targets, so the
    // option only takes effect together with with_ffprobe (default off).
    let with_audio = body_value(&request.body, "with_audio").as_deref() == Some("true");
    let skip_e01_verify = body_value(&request.body, "skip_e01_verify").as_deref() == Some("true");
    let (case_dir, case_dir_warning) = match typed_case_dir {
        Some(dir) => (dir, None),
        None => {
            let (dir, warning) = default_case_dir_checked(&source_path);
            match super::state::bind_path(&dir, super::http::reject_device_path) {
                Ok(dir) => (dir, warning),
                Err(reason) => return api_err(reason),
            }
        }
    };
    let job = PipelineJob {
        kind: input_kind,
        case_dir: case_dir.clone(),
        source_path: source_path.clone(),
        with_hash,
        with_ffprobe,
        with_deepfake,
        with_audio,
        skip_e01_verify,
        e01_direct: input_kind == InputKind::E01Direct,
    };
    // Stats the source (canonicalize): done before the state lock.
    let volume_root = input_kind == InputKind::Folder && source_is_volume_root(&source_path);
    let card_letter = volume_root
        .then(|| super::cards::removable_root(&source_path))
        .flatten();
    // Read now, while it is certainly the card the examiner started with.
    let card = card_letter.and_then(card_in);
    // P2: the pipeline's `busy` is a lease the worker thread owns, so a
    // panicking worker can never leave the workstation "busy" for good.
    let lease = {
        let mut guard = state_lock(state);
        if guard.busy {
            return api_err(&guard.busy_refusal("이미 분석이 진행 중입니다."));
        }
        // S4: a new analysis rebinds the case; a clip export / join or a
        // write op still writing into the current one must finish first.
        if let Some(refusal) = side_work_refusal(&guard, "새 분석을 시작하십시오") {
            return api_err(&refusal);
        }
        // S7 (shutdown requested) is refused inside the lease.
        let lease = match lease_busy_locked(&mut guard, state) {
            Ok(lease) => lease,
            Err(err) => return api_err(&err),
        };
        begin_pipeline_locked(
            &mut guard,
            &job,
            volume_root && card_letter.is_none(),
            case_dir_warning,
        );
        if let Some(note) = image_note {
            guard.logs.push(note.to_string());
        }
        if card_letter.is_some() {
            guard.logs.push(format!(
                "메모리카드 전체({})를 검토 범위로 엽니다.",
                source_path.display()
            ));
        }
        lease
    };
    let epoch = lease.epoch();
    save_session(
        &case_dir,
        (input_kind == InputKind::Folder).then_some(source_path.as_path()),
    );
    record_recent_case(&case_dir, Some(source_path.as_path()));
    let worker_state = Arc::clone(state);
    let case_of_card = case_dir.clone();
    let image_case =
        matches!(input_kind, InputKind::E01 | InputKind::E01Direct).then(|| case_dir.clone());
    // Direct triage reads the E01 in place, so its hash check (done by
    // import-e01 in the export pipeline) follows in the background. A raw
    // image stores no hash to compare with.
    let verify_e01 = (input_kind == InputKind::E01Direct && !raw_image && !skip_e01_verify)
        .then(|| source_path.clone());
    let spawned = thread::Builder::new()
        .name("ft-pipeline".into())
        .spawn(move || {
            {
                // Held for the whole run: the pipeline clears `busy` itself
                // in its final state update; if it unwinds instead, dropping
                // the lease frees `busy` and records the failure.
                let _lease = lease;
                run_pipeline(Arc::clone(&worker_state), job);
            }
            // The deleted-video scan follows once the pipeline's lease is
            // gone (it takes `busy` for itself).
            if let Some(case_dir) = image_case {
                start_deleted_scan_after_review(&worker_state, &case_dir, verify_e01.as_deref());
            }
            if let Some(card) = card {
                start_card_recovery_after_review(&worker_state, &case_of_card, &card);
            }
        });
    if spawned.is_err() {
        // The closure (and with it the lease) was dropped: `busy` is free.
        // Only reset the phase while no newer job took `busy` since.
        let mut guard = state_lock(state);
        if guard.busy_epoch == epoch {
            guard.phase = "idle";
        }
        return "{\"ok\":false,\"error\":\"작업 스레드 시작 실패\"}".to_string();
    }
    serde_json::json!({"ok": true, "case_dir": case_dir.display().to_string()}).to_string()
}

/// The state reset every pipeline run starts with (under the state lock,
/// `busy` already leased): shared by `/api/start` and `/api/reimport-raw`.
fn begin_pipeline_locked(
    guard: &mut JobState,
    job: &PipelineJob,
    volume_root: bool,
    case_dir_warning: Option<String>,
) {
    guard.phase = "running";
    guard.restored = false;
    guard.warnings = Vec::new();
    guard.enrichment = None;
    guard.steps = [StepStatus::Pending; 5];
    guard.step_names = job.kind.step_names().to_vec();
    guard.logs = Vec::new();
    guard.error = None;
    guard.package_dir = None;
    guard.raw_reimport = None;
    guard.card_needs_admin = false;
    if guard.case_dir.as_deref() != Some(job.case_dir.as_path()) {
        // R11-S5/S6: a finalize's leftovers belong to its own case (the
        // pipeline renders no report, so the same case keeps them).
        guard.report_stale = false;
        guard.finalize_incomplete = None;
        guard.finalize_recovered = None;
    }
    guard.case_epoch = guard.case_epoch.wrapping_add(1);
    guard.case_dir = Some(job.case_dir.clone());
    guard.case_job = None;
    guard.media_roots = start_media_roots(job.kind, &job.case_dir, &job.source_path);
    // SEC-06: /media serves anything under a media root. A folder
    // source at a volume root (E:\ of a dashcam card) is legitimate,
    // but then the whole volume is reviewable — say so, never silently.
    if volume_root {
        let message = format!(
            "소스가 볼륨 루트입니다 ({}) — 이 볼륨 전체가 검토 범위(/media)로 열립니다. 증거 폴더만 지정하는 것을 권장합니다.",
            job.source_path.display()
        );
        guard.logs.push(format!("경고: {message}"));
        guard.warnings.push((1, message));
    }
    // P1: the default case folder fell back to the temp directory
    // (no home directory found) — say so on screen.
    if let Some(message) = case_dir_warning {
        guard.logs.push(format!("경고: {message}"));
        guard.warnings.push((0, message));
    }
}

/// R5-S6: the job error of an E01 run stopped on an unconfirmed raw image.
pub(crate) fn raw_mismatch_error(reason: &str, raw_path: &Path) -> String {
    format!(
        "raw 불일치 — 재임포트 필요: {reason}. 기존 이미지({})는 지우지 않았습니다. 다시 임포트하려면 '재임포트'를 누르십시오 (기존 raw 이미지를 지우고 E01에서 다시 추출합니다).",
        raw_path.display()
    )
}

/// `POST /api/reimport-raw` (R5-S6): the examiner's decision after an E01
/// run stopped on a raw image it could not confirm. Records the discard
/// in the case's E01 audit lane, deletes the image (outside the state
/// lock, in the worker) and re-runs the same analysis. Optional body
/// `raw_path` must name the pending image (a stale button cannot discard
/// another one). Refused while busy, without a pending decision, or when
/// the bound case changed since.
pub(crate) fn api_reimport_raw(request: &Request, state: &SharedState) -> String {
    api_reimport_raw_with(request, state, None)
}

/// [`api_reimport_raw`] with the CLI executable injected (tests run a
/// fake; `None` = this executable).
pub(crate) fn api_reimport_raw_with(
    request: &Request,
    state: &SharedState,
    exe: Option<PathBuf>,
) -> String {
    let (lease, pending) = {
        let mut guard = state_lock(state);
        let Some(pending) = guard.raw_reimport.clone() else {
            return api_err("재임포트를 기다리는 raw 이미지가 없습니다.");
        };
        if let Some(named) = body_value(&request.body, "raw_path")
            && !named.trim().is_empty()
            && pending.raw_path != Path::new(named.trim())
        {
            return api_err("요청한 raw 이미지가 재임포트 대기 중인 이미지와 다릅니다.");
        }
        if guard.case_dir.as_deref() != Some(pending.job.case_dir.as_path()) {
            guard.raw_reimport = None;
            return api_err(CASE_SWITCHED_ERROR);
        }
        if guard.busy {
            return api_err(&guard.busy_refusal("이미 분석이 진행 중입니다."));
        }
        if let Some(refusal) = side_work_refusal(&guard, "재임포트하십시오") {
            return api_err(&refusal);
        }
        let lease = match lease_busy_locked(&mut guard, state) {
            Ok(lease) => lease,
            Err(err) => return api_err(&err),
        };
        begin_pipeline_locked(&mut guard, &pending.job, false, None);
        guard.logs.push(format!(
            "검사자 결정: 기존 raw 이미지를 지우고 다시 임포트합니다 ({})",
            pending.raw_path.display()
        ));
        (lease, pending)
    };
    let epoch = lease.epoch();
    let worker_state = Arc::clone(state);
    let spawned = thread::Builder::new()
        .name("ft-pipeline".into())
        .spawn(move || {
            let _lease = lease;
            if let Err(err) = discard_raw_recorded(&pending) {
                fail(&worker_state, &err);
                return;
            }
            match exe {
                Some(exe) => run_e01_pipeline_with(worker_state, pending.job, &exe),
                None => run_pipeline(worker_state, pending.job),
            }
        });
    if spawned.is_err() {
        let mut guard = state_lock(state);
        if guard.busy_epoch == epoch {
            guard.phase = "idle";
        }
        return api_err("작업 스레드 시작 실패");
    }
    "{\"ok\":true}".to_string()
}

/// Audits, then deletes, the raw image the examiner chose to re-import
/// (R5-S6). An audit failure keeps the image: a deletion is never
/// unrecorded.
fn discard_raw_recorded(pending: &super::state::RawReimport) -> Result<(), String> {
    let body = serde_json::json!({
        "schema_version": 1,
        "event": "discard-raw",
        "unix": crate::util::now_unix().unwrap_or(0),
        "raw_output_path": pending.raw_path.to_string_lossy(),
        "e01_path": pending.job.source_path.to_string_lossy(),
        "reason": pending.reason,
        "decided_by": "examiner (/api/reimport-raw)",
    });
    crate::audit::append_chained_jsonl(
        &pending.job.case_dir.join("evidence/logs/e01-audit.jsonl"),
        &body.to_string(),
    )
    .map_err(|err| format!("raw 이미지 삭제를 감사 기록에 남기지 못해 지우지 않았습니다: {err}"))?;
    crate::e01::discard_raw(&pending.raw_path)
        .map_err(|err| format!("이전 raw 이미지를 지우지 못해 재임포트할 수 없습니다: {err}"))
}

/// Media roots a new analysis approves for `/media`: the case plus, for
/// folder input, exactly the registered source — nothing above it.
pub(crate) fn start_media_roots(
    kind: InputKind,
    case_dir: &Path,
    source_path: &Path,
) -> Vec<PathBuf> {
    match kind {
        InputKind::Folder => vec![case_dir.to_path_buf(), source_path.to_path_buf()],
        InputKind::E01 | InputKind::E01Direct => vec![case_dir.to_path_buf()],
    }
}

/// True when `path` is a filesystem/volume root (`/`, `E:\`, `\\srv\share\`).
pub(crate) fn source_is_volume_root(path: &Path) -> bool {
    let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    resolved.parent().is_none()
}

/// Where new cases go when the examiner leaves the case folder empty (P1),
/// decided purely (environment and filesystem injected): Windows uses
/// `%USERPROFILE%`; elsewhere `$HOME/Documents` when that folder exists,
/// else `$HOME`. Only without any home directory does it fall back to the
/// temp directory — which reboots and cleaners empty — and then the second
/// value is `true` so the caller warns on screen.
pub(crate) fn default_case_root(
    windows: bool,
    env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
    is_dir: &dyn Fn(&Path) -> bool,
    temp_dir: &Path,
) -> (PathBuf, bool) {
    let var = |name: &str| env(name).filter(|value| !value.is_empty());
    if windows {
        if let Some(profile) = var("USERPROFILE") {
            return (PathBuf::from(profile), false);
        }
    } else if let Some(home) = var("HOME") {
        let home = PathBuf::from(home);
        let documents = home.join("Documents");
        return if is_dir(&documents) {
            (documents, false)
        } else {
            (home, false)
        };
    }
    (temp_dir.to_path_buf(), true)
}

/// Warning shown when the default case folder lives in the temp directory.
pub(crate) fn temp_case_dir_warning(dir: &Path) -> String {
    format!(
        "홈 폴더를 찾지 못해 케이스를 임시 폴더에 만듭니다 ({}) — 재부팅이나 정리 도구가 지울 수 있으니 케이스 폴더를 직접 지정하십시오.",
        dir.display()
    )
}

/// The folder new cases go into, and whether it is only the temp fallback.
pub(crate) fn default_case_home() -> (PathBuf, bool) {
    let (root, temp_fallback) = default_case_root(
        cfg!(windows),
        &|name| std::env::var_os(name),
        &|path| path.is_dir(),
        &std::env::temp_dir(),
    );
    (root.join("FrameTrace"), temp_fallback)
}

/// The default case folder of an analysis of `source` plus the
/// temp-fallback warning, if any (P1).
pub(crate) fn default_case_dir_checked(source: &Path) -> (PathBuf, Option<String>) {
    let (home, temp_fallback) = default_case_home();
    let name = case_folder_name(source, &crate::util::local_stamp());
    // Never an existing folder: that would resume another analysis.
    let dir = std::iter::once(home.join(&name))
        .chain((2..).map(|n| home.join(format!("{name}-{n}"))))
        .find(|dir| std::fs::symlink_metadata(dir).is_err())
        .unwrap_or_else(|| home.join(&name));
    let warning = temp_fallback.then(|| temp_case_dir_warning(&dir));
    (dir, warning)
}

/// `BLACKBOX 2026-12-22 201036`: what was analysed and when, so a case is
/// recognised in the list and in Explorer. Only characters that are plain
/// in a path, a command line and a URL are kept.
pub(crate) fn case_folder_name(source: &Path, stamp: &str) -> String {
    const MAX_CHARS: usize = 40;
    let named = if source.is_file() {
        source.file_stem()
    } else {
        source.file_name()
    };
    let raw = match named {
        Some(name) => name.to_string_lossy().into_owned(),
        // A drive root has no name: `E:\` → `E`.
        None => source.to_string_lossy().into_owned(),
    };
    let plain: String = raw
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || " -()".contains(c) {
                c
            } else {
                '_'
            }
        })
        .take(MAX_CHARS)
        .collect();
    match plain.trim_matches([' ', '_', '-']) {
        "" => format!("case {stamp}"),
        name if named.is_none() => format!("드라이브 {name} {stamp}"),
        name => format!("{name} {stamp}"),
    }
}

pub(crate) fn run_pipeline(state: SharedState, job: PipelineJob) {
    let (case_dir, source_path) = (job.case_dir.clone(), job.source_path.clone());
    match job.kind {
        InputKind::Folder => run_folder_pipeline(state, job),
        InputKind::E01 | InputKind::E01Direct => run_e01_pipeline(state, job),
    }
    // Finished (or failed/cancelled): bump the stage-1 recent list so the
    // case's new state shows at the top.
    record_recent_case(&case_dir, Some(source_path.as_path()));
}

pub(crate) fn run_e01_pipeline(state: SharedState, job: PipelineJob) {
    match std::env::current_exe() {
        Ok(exe) => run_e01_pipeline_with(state, job, &exe),
        Err(err) => fail(
            &state,
            &format!("실행 파일 경로를 확인할 수 없습니다: {err}"),
        ),
    }
}

/// R4-B16: runs a filesystem-inspection step whose CLI may report a
/// partial result (exit code 5). A partial run marks `step` as `partial`
/// and records a job warning; the pipeline continues with what it got.
fn run_inspection_step(
    exe: &Path,
    args: &[String],
    state: &SharedState,
    step: usize,
) -> Result<String, String> {
    let run = run_step_detailed(exe, args, &|| state_lock(state).cancel_requested, state)?;
    if run.partial {
        let message = partial_step_warning(args, &run.output);
        let mut guard = state_lock(state);
        guard.steps[step] = StepStatus::Partial;
        guard.logs.push(format!("경고: {message}"));
        guard.warnings.push((step, message));
    } else {
        state_lock(state).steps[step] = StepStatus::Done;
    }
    Ok(run.output)
}

/// [`run_e01_pipeline`] on an explicit CLI executable (tests run a fake).
pub(crate) fn run_e01_pipeline_with(state: SharedState, job: PipelineJob, exe: &Path) {
    let log = |state: &SharedState, line: String| state_lock(state).logs.push(line);
    let set_step = |state: &SharedState, index: usize, status: StepStatus| {
        state_lock(state).steps[index] = status;
    };
    let exe = exe.to_path_buf();
    let case_text = job.case_dir.to_string_lossy().to_string();
    let source_text = job.source_path.to_string_lossy().to_string();
    let raw_path = job.case_dir.join("evidence/images/evidence.raw");
    let raw_text = raw_path.to_string_lossy().to_string();

    // Step 1: case init (reuses an existing case folder).
    set_step(&state, 0, StepStatus::Running);
    if job.case_dir.join("case.json").exists() {
        log(&state, format!("기존 케이스 재사용: {case_text}"));
        set_step(&state, 0, StepStatus::Done);
    } else {
        match run_step(
            &exe,
            &[
                "init-case".into(),
                case_text.clone(),
                "--title".into(),
                "FrameTrace E01 검수 케이스".into(),
            ],
            &state,
        ) {
            Ok(output) => {
                log(&state, output);
                set_step(&state, 0, StepStatus::Done);
            }
            Err(err) => {
                set_step(&state, 0, StepStatus::Failed);
                fail(&state, &err);
                return;
            }
        }
    }

    if job.e01_direct {
        // Triage mode: one run reads the image's metadata and lists its
        // files straight off the image — no raw export, so even a ~1 TB image is reviewable in minutes.
        set_step(&state, 1, StepStatus::Running);
        let ewf = crate::ewf::is_ewf(&job.source_path)
            || super::system::is_e01_first_segment(&source_text);
        let args: &[String] = if ewf {
            &[
                "inspect-e01".into(),
                case_text.clone(),
                source_text.clone(),
                "--filesystem".into(),
            ]
        } else {
            &[
                "inspect-image".into(),
                case_text.clone(),
                source_text.clone(),
            ]
        };
        match run_inspection_step(&exe, args, &state, 2) {
            Ok(output) => {
                log(&state, output);
                set_step(&state, 1, StepStatus::Done);
            }
            Err(err) => {
                set_step(&state, 1, StepStatus::Failed);
                fail(&state, &err);
                return;
            }
        }
        run_e01_pipeline_tail(state, job, &exe);
        return;
    }

    // Step 2: import the E01 (ewfverify runs unless explicitly skipped).
    // A pre-existing raw image is reused ONLY when it was imported from
    // the same E01 path; otherwise the wizard would silently analyze the
    // previous evidence end-to-end (wrong-evidence results).
    set_step(&state, 1, StepStatus::Running);
    // C1: reuse only an image whose completion marker (written by
    // import-e01 after the export, hash and audit entry) matches the file
    // and names this E01; anything else — a killed import's torn image,
    // a pre-marker import, another E01 — is discarded and re-imported.
    // R5-S6: an image that does not match its marker (a moved or copied
    // case, a pre-marker case) is re-hashed against the recorded SHA-256
    // first; one that still cannot be confirmed is NOT deleted — the run
    // stops and the examiner decides (`/api/reimport-raw`).
    // R6-S4: the re-hash reports progress (`/api/status.progress`,
    // job_type `raw-rehash`) and stops on cancel.
    let rehash_hooks = crate::e01::RehashHooks {
        on_rehash: &|_| {
            log(
                &state,
                format!("기존 raw 이미지의 SHA-256을 임포트 기록과 다시 비교합니다: {raw_text}"),
            )
        },
        progress: &|done, total| state_lock(&state).rehash_progress = Some((done, total)),
        cancelled: &|| state_lock(&state).cancel_requested,
    };
    let reconciled =
        crate::e01::reconcile_raw(&job.case_dir, &raw_path, &job.source_path, &rehash_hooks);
    state_lock(&state).rehash_progress = None;
    let reuse_existing_raw = match reconciled {
        crate::e01::RawReuse::Reuse => true,
        crate::e01::RawReuse::Absent => false,
        crate::e01::RawReuse::Cancelled => {
            set_step(&state, 1, StepStatus::Failed);
            fail(&state, "사용자가 분석을 중단했습니다.");
            return;
        }
        crate::e01::RawReuse::NeedsReimport(reason) => {
            set_step(&state, 1, StepStatus::Failed);
            let message = raw_mismatch_error(&reason, &raw_path);
            state_lock(&state).raw_reimport = Some(super::state::RawReimport {
                raw_path: raw_path.clone(),
                reason,
                job: job.clone(),
            });
            fail(&state, &message);
            return;
        }
    };
    if reuse_existing_raw {
        log(&state, format!("기존 raw 이미지 재사용: {raw_text}"));
        set_step(&state, 1, StepStatus::Done);
    } else {
        let mut args: Vec<String> = vec![
            "import-e01".into(),
            case_text.clone(),
            source_text.clone(),
            "--output".into(),
            raw_text.clone(),
        ];
        if job.skip_e01_verify {
            args.push("--skip-verify".into());
        }
        // ewfexport runs inside the CLI child, so no in-process progress
        // callback exists — the UI instead reports the growing raw file
        // size as a byte-level progress signal. E01 is compressed, so the
        // source size is only a lower bound; pass None (indeterminate).
        state_lock(&state).byte_progress = Some((raw_path.clone(), None));
        let import_result = run_step(&exe, &args, &state);
        state_lock(&state).byte_progress = None;
        match import_result {
            Ok(output) => {
                log(&state, output);
                // C1: import-e01 itself bound the raw to this E01 (its
                // completion marker); a marker write failure failed the step.
                set_step(&state, 1, StepStatus::Done);
            }
            Err(err) => {
                set_step(&state, 1, StepStatus::Failed);
                fail(&state, &err);
                return;
            }
        }
    }

    // Step 3: partition table + file listing (auto-selects the partition).
    set_step(&state, 2, StepStatus::Running);
    match run_inspection_step(
        &exe,
        &["inspect-image".into(), case_text.clone(), raw_text.clone()],
        &state,
        2,
    ) {
        Ok(output) => log(&state, output),
        Err(err) => {
            set_step(&state, 2, StepStatus::Failed);
            fail(&state, &err);
            return;
        }
    }

    run_e01_pipeline_tail(state, job, &exe);
}

/// Shared E01 tail: refresh the logical index over the case evidence
/// tree, run the non-fatal anomaly scan, then emit the review bundle.
pub(crate) fn run_e01_pipeline_tail(state: SharedState, job: PipelineJob, exe: &Path) {
    let log = |state: &SharedState, line: String| state_lock(state).logs.push(line);
    let set_step = |state: &SharedState, index: usize, status: StepStatus| {
        state_lock(state).steps[index] = status;
    };
    let exe = exe.to_path_buf();
    let case_text = job.case_dir.to_string_lossy().to_string();
    set_step(&state, 3, StepStatus::Running);

    // E01 filesystem triage: the live videos are indexed straight from the
    // fls listing — nothing is extracted up front. The examiner reviews at
    // once; a clip is read out of the image when it is played or exported
    // (crate::lazy_extract), so only what is looked at or selected is read.
    let listed = crate::serve::records::newest_tsk_inspection(&job.case_dir).is_some();
    let index_args: Vec<String> = if listed {
        log(
            &state,
            "정상 영상 목록 색인 중 (일괄 추출 없음 — 영상은 재생·내보내기할 때 이미지에서 읽습니다)…"
                .into(),
        );
        vec!["index-image-files".into(), case_text.clone()]
    } else {
        let mut args: Vec<String> = vec![
            "scan-folder".into(),
            case_text.clone(),
            job.case_dir.join("evidence").to_string_lossy().to_string(),
            "--no-ffprobe".into(),
        ];
        if job.with_hash {
            args.push("--hash".into());
        }
        if job.with_deepfake {
            args.push("--deepfake".into());
        }
        args
    };
    match run_step(&exe, &index_args, &state) {
        Ok(output) => {
            log(&state, output);
            set_step(&state, 3, StepStatus::Done);
            if job.with_deepfake && listed {
                warn_step(&state, 3, "딥페이크 스크리닝은 실행되지 않았습니다 — 정상 영상은 아직 이미지에서 읽지 않았습니다. 필요한 영상을 고른 뒤 고급 도구의 '딥페이크 스크리닝'으로 실행하십시오.".into());
            } else if job.with_deepfake {
                log(&state, "딥페이크 스크리닝은 색인된 파일에 적용되었습니다 — 이후 카빙/inode 복구로 추가된 파일은 고급 도구의 '딥페이크 스크리닝'으로 보강하십시오.".into());
            }
        }
        Err(err) => {
            warn_step(&state, 3, format!("논리 색인 건너뜀: {err}"));
            set_step(&state, 3, StepStatus::Done);
        }
    }

    // Step 5: candidate anomaly scan (non-fatal) then review bundle.
    match run_step(
        &exe,
        &["qa".into(), "anomalies".into(), case_text.clone()],
        &state,
    ) {
        Ok(output) => log(&state, output),
        Err(err) => warn_step(&state, 4, format!("이상 징후 스캔 건너뜀: {err}")),
    }
    set_step(&state, 4, StepStatus::Running);
    match run_step(&exe, &["make-review".into(), case_text.clone()], &state) {
        Ok(output) => {
            log(&state, output);
            set_step(&state, 4, StepStatus::Done);
            let mut guard = state_lock(&state);
            guard.phase = "review-ready";
            guard.busy = false;
            guard.byte_progress = None;
            guard.logs.push(
                "검토 화면이 준비되었습니다. 정상 영상은 재생할 때 이미지에서 읽고, 필요한 영상만 골라 '선택 영상 추출'로 꺼냅니다. 삭제 영상 찾기가 이어서 자동으로 실행됩니다.".into(),
            );
        }
        Err(err) => {
            set_step(&state, 4, StepStatus::Failed);
            fail(&state, &err);
        }
    }
}

/// Folder pipeline, split in two stages (UX-02):
///
/// * Phase 1 — init-case → register-source → a fast `scan-folder` without
///   hashing, ffprobe or deepfake screening. As soon as it writes the
///   index the phase flips to `review-partial` and the examiner can start
///   reviewing.
/// * Phase 2 — [`run_folder_enrichment`]: an incremental `scan-folder`
///   that adds the requested hashes/probes (record_is_unchanged reprocesses
///   only records missing them), validate-batch, the anomaly pass and
///   make-review, ending in `review-ready`.
pub(crate) fn run_folder_pipeline(state: SharedState, job: PipelineJob) {
    let log = |state: &SharedState, line: String| state_lock(state).logs.push(line);
    let set_step = |state: &SharedState, index: usize, status: StepStatus| {
        state_lock(state).steps[index] = status;
    };
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(err) => {
            fail(
                &state,
                &format!("실행 파일 경로를 확인할 수 없습니다: {err}"),
            );
            return;
        }
    };
    let case_dir = job.case_dir.clone();
    let case_text = case_dir.to_string_lossy().to_string();
    let source_text = job.source_path.to_string_lossy().to_string();

    set_step(&state, 0, StepStatus::Running);
    if case_dir.join("case.json").exists() {
        log(&state, format!("기존 케이스 재사용: {case_text}"));
        set_step(&state, 0, StepStatus::Done);
    } else {
        match run_step(
            &exe,
            &[
                "init-case".into(),
                case_text.clone(),
                "--title".into(),
                "FrameTrace 검수 케이스".into(),
            ],
            &state,
        ) {
            Ok(output) => {
                log(&state, output);
                set_step(&state, 0, StepStatus::Done);
            }
            Err(err) => {
                set_step(&state, 0, StepStatus::Failed);
                fail(&state, &err);
                return;
            }
        }
    }

    set_step(&state, 1, StepStatus::Running);
    match run_step(
        &exe,
        &[
            "register-source".into(),
            case_text.clone(),
            source_text.clone(),
            "--kind".into(),
            "folder".into(),
        ],
        &state,
    ) {
        Ok(output) => {
            log(&state, output);
            set_step(&state, 1, StepStatus::Done);
        }
        Err(err) => {
            // register-source is an upsert, so re-registering an already
            // known source succeeds — any failure here is a real error the
            // examiner must see, not an "already registered" no-op (FOR-08).
            warn_step(&state, 1, format!("소스 등록 실패, 건너뜀: {err}"));
            set_step(&state, 1, StepStatus::Done);
        }
    }

    // Phase 1 scan: listing + container metadata only. Hashing and
    // ffprobe are the slow per-file passes; they move to phase 2.
    set_step(&state, 2, StepStatus::Running);
    let scan_args = phase1_scan_args(&case_text, &source_text);
    match run_step(&exe, &scan_args, &state) {
        Ok(output) => {
            log(&state, output);
            set_step(&state, 2, StepStatus::Done);
        }
        Err(err) => {
            set_step(&state, 2, StepStatus::Failed);
            fail(&state, &err);
            return;
        }
    }

    enter_review_partial(&state);
    run_folder_enrichment(&state, &job, |args| run_step(&exe, args, &state));
}

/// Phase-1 `scan-folder` arguments. `--incremental` makes a rerun on an
/// existing case reuse every unchanged record verbatim (hashes and ffprobe
/// metadata included) instead of rebuilding it hash-less; together with
/// scan-folder's carry rule (a pass never drops facts it did not compute)
/// and its salvage of a cancelled phase-2 checkpoint, re-analysing after a
/// cancel resumes hashing where it stopped (Blockers 1/2).
pub(crate) fn phase1_scan_args(case_text: &str, source_text: &str) -> Vec<String> {
    vec![
        "scan-folder".into(),
        case_text.into(),
        source_text.into(),
        "--no-ffprobe".into(),
        "--incremental".into(),
    ]
}

/// Phase 1 is done: the hash-less index is on disk and reviewable while
/// phase 2 keeps the job busy (UX-02).
pub(crate) fn enter_review_partial(state: &SharedState) {
    let mut guard = state_lock(state);
    guard.phase = "review-partial";
    guard.logs.push(
        "1단계 색인이 끝났습니다 — 지금부터 검토할 수 있습니다. 해시·검증·리뷰 생성은 백그라운드에서 이어서 진행됩니다."
            .into(),
    );
}

/// Ordered phase-2 steps for `job` as `(key, label)`.
pub(crate) fn enrichment_plan(job: &PipelineJob) -> Vec<(&'static str, &'static str)> {
    let mut plan = Vec::new();
    if job.with_hash || job.with_ffprobe || job.with_deepfake {
        plan.push(("hash", "해시 · 메타데이터 보강"));
    }
    if job.with_ffprobe {
        plan.push(("validate", "영상 열림 확인"));
    }
    if job.with_audio && job.with_ffprobe {
        plan.push(("audio", "소리 측정"));
    }
    plan.push(("anomalies", "이상 징후 스캔"));
    plan.push(("make-review", "리뷰 생성"));
    plan
}

/// Phase 2 of the folder pipeline. `runner` executes one CLI step (the
/// real pipeline passes `run_step`; tests inject a fake) and must honor
/// the cancel flag like `run_step` does.
///
/// A cancel or a fatal failure here never throws the examiner out of the
/// review that phase 1 already opened: the phase stays `review-partial`
/// (see [`stop_enrichment`]), with the reason visible in warnings/error.
pub(crate) fn run_folder_enrichment(
    state: &SharedState,
    job: &PipelineJob,
    mut runner: impl FnMut(&[String]) -> Result<String, String>,
) {
    let log = |line: String| state_lock(state).logs.push(line);
    let set_step = |index: usize, status: StepStatus| {
        state_lock(state).steps[index] = status;
    };
    let case_dir = &job.case_dir;
    let case_text = case_dir.to_string_lossy().to_string();
    let plan = enrichment_plan(job);
    let stages = plan.len();
    // Publishes the step and reports whether the run may proceed (false
    // once a cancel arrived between steps).
    let begin = |key: &'static str| -> bool {
        // The step flips under the marks gate so an import never sees a
        // stale step; entering a short-transaction step applies the marks
        // queued during the previous (long) one.
        let _gate = marks_gate();
        {
            let mut guard = state_lock(state);
            if guard.cancel_requested {
                return false;
            }
            if let Some(position) = plan.iter().position(|(step, _)| *step == key) {
                guard.enrichment = Some(Enrichment {
                    step: key,
                    label: plan[position].1,
                    stage: position + 1,
                    stages,
                });
            }
        }
        if matches!(key, "validate" | "audio" | "anomalies")
            && let Err(err) = drain_pending_marks(state, case_dir)
        {
            warn_step(state, 3, err);
        }
        true
    };
    let cancelled = || state_lock(state).cancel_requested;

    set_step(3, StepStatus::Running);
    if plan.iter().any(|(step, _)| *step == "hash") {
        if !begin("hash") {
            return stop_enrichment(state, 3, None);
        }
        let mut args: Vec<String> = vec![
            "scan-folder".into(),
            case_text.clone(),
            job.source_path.to_string_lossy().to_string(),
            "--incremental".into(),
        ];
        if job.with_hash {
            args.push("--hash".into());
        }
        if !job.with_ffprobe {
            args.push("--no-ffprobe".into());
        }
        if job.with_deepfake {
            args.push("--deepfake".into());
        }
        match runner(&args) {
            Ok(output) => log(output),
            Err(_) if cancelled() => return stop_enrichment(state, 3, None),
            Err(err) => warn_step(
                state,
                3,
                format!("해시·메타데이터 보강 실패 — 1단계 색인(해시 없음)을 유지합니다: {err}"),
            ),
        }
    }

    if job.with_ffprobe {
        if !begin("validate") {
            return stop_enrichment(state, 3, None);
        }
        let selection_path = case_dir.join("selection-all.json");
        match build_selection_file(case_dir, &selection_path) {
            Ok(count) => {
                log(format!("검증 대상 {count}건"));
                match runner(&[
                    "validate-batch".into(),
                    case_text.clone(),
                    selection_path.to_string_lossy().to_string(),
                ]) {
                    Ok(output) => log(output),
                    Err(_) if cancelled() => return stop_enrichment(state, 3, None),
                    Err(err) => warn_step(state, 3, format!("일괄 검증 실패, 건너뜀: {err}")),
                }
            }
            Err(err) => warn_step(state, 3, format!("선택 목록 생성 실패, 검증 건너뜀: {err}")),
        }
    } else {
        log("ffprobe 검증이 꺼져 있어 건너뜁니다.".to_string());
    }
    if plan.iter().any(|(step, _)| *step == "audio") {
        if !begin("audio") {
            return stop_enrichment(state, 3, None);
        }
        // measure-audio skips files that already carry a valid measurement
        // and chains one log entry per 200 files (plan §2.1).
        match runner(&["measure-audio".into(), case_text.clone()]) {
            Ok(output) => {
                if let Some(line) = crate::audio_level::summary_log_line(&output) {
                    log(line);
                }
                log(output)
            }
            Err(_) if cancelled() => return stop_enrichment(state, 3, None),
            // B15: exit 4 = completed and logged, some files unmeasurable.
            Err(err) => match crate::audio_level::partial_error_count(&err) {
                Some(errors) => warn_step(
                    state,
                    3,
                    format!(
                        "소리 측정 완료(오류 {errors}건) — 측정하지 못한 영상은 '미확인'으로 표시됩니다"
                    ),
                ),
                None => warn_step(state, 3, format!("소리 측정 실패, 건너뜀: {err}")),
            },
        }
    } else if job.with_audio {
        warn_step(
            state,
            3,
            "소리 측정은 ffprobe 메타데이터 보강이 켜져 있어야 합니다 — 건너뜁니다.".to_string(),
        );
    }
    set_step(3, StepStatus::Done);

    set_step(4, StepStatus::Running);
    if !begin("anomalies") {
        return stop_enrichment(state, 4, None);
    }
    match runner(&["qa".into(), "anomalies".into(), case_text.clone()]) {
        Ok(output) => log(output),
        Err(_) if cancelled() => return stop_enrichment(state, 4, None),
        Err(err) => warn_step(state, 4, format!("이상 징후 스캔 건너뜀: {err}")),
    }

    if !begin("make-review") {
        return stop_enrichment(state, 4, None);
    }
    // Marks saved during phase 2 must be in the review: queued ones are
    // applied under the gate, and make-review re-runs until no marks landed
    // since it last started. The flip to review-ready happens under the
    // same gate, so a late import either gets in before it or sees
    // review-ready and takes the normal path.
    let mut seen_epoch = {
        let _gate = marks_gate();
        if let Err(err) = drain_pending_marks(state, case_dir) {
            drop(_gate);
            return stop_enrichment(state, 4, Some(&err));
        }
        state_lock(state).marks_epoch
    };
    for _ in 0..8 {
        match runner(&["make-review".into(), case_text.clone()]) {
            Ok(output) => log(output),
            Err(_) if cancelled() => return stop_enrichment(state, 4, None),
            Err(err) => return stop_enrichment(state, 4, Some(&err)),
        }
        let _gate = marks_gate();
        if let Err(err) = drain_pending_marks(state, case_dir) {
            drop(_gate);
            return stop_enrichment(state, 4, Some(&err));
        }
        let mut guard = state_lock(state);
        if guard.marks_epoch == seen_epoch {
            guard.steps[4] = StepStatus::Done;
            guard.phase = "review-ready";
            guard.busy = false;
            guard.byte_progress = None;
            guard.enrichment = None;
            guard
                .logs
                .push("검토 화면이 준비되었습니다. 뷰어에서 증거를 확인하십시오.".into());
            return;
        }
        seen_epoch = guard.marks_epoch;
        guard
            .logs
            .push("리뷰 생성 중 저장된 판독 마크를 포함하도록 리뷰를 다시 생성합니다.".into());
    }
    stop_enrichment(
        state,
        4,
        Some("리뷰 생성 중 판독 마크가 계속 바뀌어 안정화하지 못했습니다 — 다시 분석하십시오."),
    );
}

/// Ends phase 2 early without losing phase 1 (UX-02): the phase stays
/// `review-partial` and the job is released. `failure = None` means the
/// examiner cancelled — recorded as a warning so the run never reads as a
/// clean pass; `Some(err)` is a real failure surfaced as `error`.
pub(crate) fn stop_enrichment(state: &SharedState, step: usize, failure: Option<&str>) {
    // Marks queued behind a long step are applied now so they are never
    // stranded; the gate keeps a racing import from queueing after this.
    let _gate = marks_gate();
    let case_dir = state_lock(state).case_dir.clone();
    let drain_failure = case_dir.and_then(|dir| drain_pending_marks(state, &dir).err());
    let mut guard = state_lock(state);
    // Reported once when it is also what stopped the enrichment.
    if let Some(err) = drain_failure
        && failure != Some(err.as_str())
    {
        guard.logs.push(format!("오류: {err}"));
        guard.warnings.push((step, err));
    }
    guard.phase = "review-partial";
    guard.busy = false;
    guard.byte_progress = None;
    let interrupted = guard.enrichment.take();
    let what = interrupted.map(|e| e.label).unwrap_or("보강");
    match failure {
        None => {
            guard.steps[step] = StepStatus::Pending;
            let message = format!(
                "{what} 단계에서 보강을 중단했습니다 — 해시·검증·리뷰 생성이 완료되지 않았습니다. 1단계 색인으로 검토는 계속할 수 있으며, 같은 소스로 다시 분석하면 이미 계산한 해시는 다시 계산하지 않고 남은 파일부터 이어서 진행합니다."
            );
            guard.logs.push(format!("경고: {message}"));
            guard.warnings.push((step, message));
        }
        Some(err) => {
            guard.steps[step] = StepStatus::Failed;
            guard.error = Some(err.to_string());
            guard.logs.push(format!(
                "오류: {what} 실패 — 1단계 색인으로 검토는 계속할 수 있습니다: {err}"
            ));
        }
    }
}

/// Records a non-fatal step failure (FOR-08): logged like before, but also
/// kept in `JobState::warnings` so /api/status reports the run as
/// "done with warnings" instead of a clean green pass.
pub(crate) fn warn_step(state: &SharedState, step: usize, message: String) {
    let mut guard = state_lock(state);
    guard.logs.push(format!("경고: {message}"));
    guard.warnings.push((step, message));
}

pub(crate) fn fail(state: &SharedState, message: &str) {
    let mut guard = state_lock(state);
    guard.phase = "error";
    guard.busy = false;
    guard.byte_progress = None;
    guard.error = Some(message.to_string());
    guard.logs.push(format!("오류: {message}"));
}

/// How much of a pipeline step's stdout/stderr the workstation keeps.
/// The full stream is drained (required to prevent the deadlock below) but
/// only this tail is retained for the log panel and error reporting.
pub(crate) const STEP_OUTPUT_TAIL_BYTES: usize = 256 * 1024;

pub(crate) fn run_step(exe: &Path, args: &[String], state: &SharedState) -> Result<String, String> {
    run_step_cancellable(exe, args, &|| state_lock(state).cancel_requested, state)
}

/// R4-B16 (contract with track C): a CLI child that exits with this code
/// completed but produced a PARTIAL result (e.g. an fls listing cut off by
/// its timeout). Never reported as a clean success.
pub(crate) const PARTIAL_EXIT_CODE: i32 = 5;

/// One finished CLI step: its retained output and whether the child
/// reported a partial result ([`PARTIAL_EXIT_CODE`]).
pub(crate) struct StepRun {
    pub(crate) output: String,
    pub(crate) partial: bool,
    /// What the child printed as step warnings (also raised on the job).
    pub(crate) warnings: Vec<String>,
}

/// Job warning for a step that ended with [`PARTIAL_EXIT_CODE`].
pub(crate) fn partial_step_warning(args: &[String], output: &str) -> String {
    let program = args.first().map(String::as_str).unwrap_or("command");
    let tail = output.lines().rev().find(|line| !line.trim().is_empty());
    format!(
        "{program}: 부분 결과로 끝났습니다 (종료 코드 {PARTIAL_EXIT_CODE}) — 일부 항목이 빠졌을 수 있으니 결과를 완전한 것으로 보지 마십시오.{}",
        tail.map(|line| format!(" ({})", line.trim()))
            .unwrap_or_default()
    )
}

/// R4-B15: the argument vector a CLI child really gets — the workstation's
/// `--key-source` (a global flag, so it may precede the subcommand) comes
/// first unless the step already names one.
pub(crate) fn child_command_args(key_source: Option<&str>, args: &[String]) -> Vec<String> {
    let names_one = args
        .iter()
        .any(|arg| arg == "--key-source" || arg.starts_with("--key-source="));
    match key_source.map(str::trim).filter(|spec| !spec.is_empty()) {
        Some(spec) if !names_one => ["--key-source".to_string(), spec.to_string()]
            .into_iter()
            .chain(args.iter().cloned())
            .collect(),
        _ => args.to_vec(),
    }
}

/// R4-B15: environment variable a CLI child compares its own resolved
/// audit key against (`<key id>:<fingerprint>` or `none`), see
/// [`crate::serve::key_source_mismatch_warning`].
pub(crate) const EXPECTED_AUDIT_KEY_ENV: &str = "FRAMETRACE_EXPECTED_AUDIT_KEY";

/// P6: a step whose process tree could not be put in a Job object is
/// reported as a job warning (log + `warnings` in /api/status), once per
/// distinct message — the windowed app has no console for `eprintln!`.
pub(crate) fn report_process_warning(state: &SharedState, message: String) {
    eprintln!("frametrace: {message}");
    let mut guard = state_lock(state);
    if guard.warnings.iter().any(|(_, known)| *known == message) {
        return;
    }
    let step = guard
        .steps
        .iter()
        .position(|step| *step == StepStatus::Running)
        .unwrap_or(0);
    guard.logs.push(format!("경고: {message}"));
    guard.warnings.push((step, message));
}

/// [`run_step`] with an explicit cancel predicate, for jobs that do not use
/// the global cancel flag (clip exports cancel per job, UX-09). A `true`
/// from `cancelled` kills the whole process tree. `state` receives the
/// process-tracking warning, if any (P6).
pub(crate) fn run_step_cancellable(
    exe: &Path,
    args: &[String],
    cancelled: &dyn Fn() -> bool,
    state: &SharedState,
) -> Result<String, String> {
    let run = run_step_detailed(exe, args, cancelled, state)?;
    if run.partial {
        // R4-B16: completed with a partial result — kept, never silent.
        report_process_warning(state, partial_step_warning(args, &run.output));
    }
    Ok(run.output)
}

/// [`run_step_cancellable`] that reports a partial result (exit code
/// [`PARTIAL_EXIT_CODE`]) to the caller instead of turning it into a
/// generic warning, so a pipeline can mark the step `partial`.
pub(crate) fn run_step_detailed(
    exe: &Path,
    args: &[String],
    cancelled: &dyn Fn() -> bool,
    state: &SharedState,
) -> Result<StepRun, String> {
    run_step_detailed_opts(exe, args, cancelled, false, state)
}

#[cfg(test)]
thread_local! {
    /// R12-S1 test hook: a cancel arrives right after the step exited —
    /// in the gap between the last poll and the post-exit cancel check
    /// (sets the global cancel flag and every running clip's there, once,
    /// for the step whose first argument is the one named).
    pub(crate) static CANCEL_AFTER_EXIT: std::cell::Cell<Option<&'static str>> =
        const { std::cell::Cell::new(None) };
}

/// [`run_step_detailed`]; with `success_wins` (R12-S1, P14) a step whose
/// own exit code was observed as success (or partial) is a success even
/// when a cancel arrived meanwhile — R11 turned a package-case that had
/// exited 0 into "cancelled" when the cancel came in the 150 ms polling
/// gap, leaving a published package the finalize then treated as failed.
pub(crate) fn run_step_detailed_opts(
    exe: &Path,
    args: &[String],
    cancelled: &dyn Fn() -> bool,
    success_wins: bool,
    state: &SharedState,
) -> Result<StepRun, String> {
    let (key_source, key_tag) = {
        let guard = state_lock(state);
        (guard.key_source.clone(), guard_key_tag(&guard))
    };
    let child_args = child_command_args(key_source.as_deref(), args);
    // R8-S7: a fresh random token per step; only marker lines carrying it
    // are promoted (text the step merely relays cannot forge one).
    let token = step_marker_token()?;
    let markers = [
        crate::util::tokened_marker(super::KEY_MISMATCH_MARKER, &token),
        crate::util::tokened_marker(crate::util::STEP_WARNING_MARKER, &token),
    ];
    let mut command = Command::new(exe);
    command
        .args(&child_args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // R7-S6: the child prints its warnings as STEP_WARNING_MARKER
        // lines, promoted to job warnings below.
        .env(crate::util::STEP_WARNING_ENV, &token);
    if let Some(tag) = key_tag {
        command.env(EXPECTED_AUDIT_KEY_ENV, tag);
    }
    // R10-I14: the audit key variables this process adopted (removed from
    // its environment at start) go to FrameTrace's own step child only.
    crate::audit_key::forward_adopted_key_env(&mut command);
    #[cfg(test)]
    super::finalize_journal::isolate_local_state(&mut command);
    // Spawned as a process tree (own group / Job object) so cancel reaches
    // the ffmpeg/ffprobe grandchildren, not just the direct child.
    let mut tracked = super::proc::spawn_tracked(&mut command)
        .map_err(|err| format!("{} 실행 실패: {err}", exe.display()))?;
    if let Some(err) = tracked.tracking_error.take() {
        let program = args.first().map(String::as_str).unwrap_or("command");
        report_process_warning(state, super::proc::tracking_warning(program, &err));
    }
    let child_pid = tracked.child.id();
    let child = &mut tracked.child;
    // Both pipes must be drained while the child runs: a child that fills
    // the OS pipe buffer blocks on write, and a parent that only polls
    // try_wait() then waits forever — the classic pipe deadlock. tsk.rs
    // uses the same reader-thread pattern for icat.
    let mut stdout_pipe = child.stdout.take().expect("stdout was piped");
    let mut stderr_pipe = child.stderr.take().expect("stderr was piped");
    let stdout_reader = thread::spawn(move || drain_capped(&mut stdout_pipe));
    let stderr_reader = thread::spawn(move || {
        let markers: Vec<&str> = markers.iter().map(String::as_str).collect();
        drain_capped_collecting(&mut stderr_pipe, &markers)
    });
    let mut killed = false;
    let status = loop {
        if !killed && cancelled() {
            killed = true;
            tracked.kill_tree();
        }
        match tracked.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(150)),
            Err(err) => return Err(format!("{} 실행 대기 실패: {err}", exe.display())),
        }
    };
    #[cfg(test)]
    if CANCEL_AFTER_EXIT.with(|hook| {
        let fire = hook.get().is_some() && hook.get() == args.first().map(String::as_str);
        if fire {
            hook.set(None);
        }
        fire
    }) {
        let mut guard = state_lock(state);
        guard.cancel_requested = true;
        super::cancel_all_clip_jobs(&mut guard);
    }
    // The child has exited, so both pipes are normally at EOF and these
    // joins return immediately with whatever tail was retained. C10: a
    // grandchild that escaped tree tracking can still hold them — the
    // joins are bounded and the abandoned output is reported, never
    // waited on forever.
    let cap = crate::join::READER_JOIN_CAP;
    let stdout_tail = crate::join::join_reader_bounded(stdout_reader, cap);
    let stderr_tail = crate::join::join_reader_bounded(stderr_reader, cap);
    if stdout_tail.is_none() || stderr_tail.is_none() {
        report_process_warning(state, super::media::reader_abandoned_warning(args, cap));
    }
    let stdout_tail = stdout_tail.unwrap_or_default();
    let (stderr_tail, key_warnings) = stderr_tail.unwrap_or_default();
    // R5-S9: the child said it signs with another audit key than this
    // workstation — a job warning (status `warnings`, log), not just a
    // stderr line nobody sees in the windowed app. R7-S6: so is any
    // warning the child printed as a step warning.
    for warning in &key_warnings {
        let program = args.first().map(String::as_str).unwrap_or("command");
        report_process_warning(state, format!("{program}: {warning}"));
    }
    if killed {
        // C1/C2/C4: the killed step's in-progress `.part` files go.
        for line in super::media::sweep_killed_step(args, child_pid) {
            match line {
                Ok(line) => state_lock(state).logs.push(line),
                Err(err) => report_process_warning(state, err),
            }
        }
    }
    let partial = status.code() == Some(PARTIAL_EXIT_CODE);
    // A tree kill ends the leader with exit code 1 (Windows job) or a
    // signal, so a success seen here is the step's own.
    let own_success = success_wins && (status.success() || partial);
    if !own_success && (killed || cancelled()) {
        return Err("사용자가 분석을 중단했습니다.".to_string());
    }
    let mut text = String::from_utf8_lossy(&stdout_tail).to_string();
    let stderr = String::from_utf8_lossy(&stderr_tail);
    if !stderr.trim().is_empty() {
        text.push_str(&stderr);
    }
    if !status.success() && !partial {
        let mut tail_lines: Vec<&str> = text.lines().rev().take(4).collect();
        tail_lines.reverse();
        let tail = tail_lines.join(" | ");
        return Err(format!(
            "{} 실패 {}: {}",
            args.first().map(String::as_str).unwrap_or("command"),
            crate::util::exit_code_text(status.code()),
            tail
        ));
    }
    Ok(StepRun {
        output: text.trim_end().to_string(),
        partial,
        warnings: key_warnings,
    })
}

/// `<id>:<fingerprint>` of the workstation's audit key (or `none`), set
/// once at startup; `None` when it was never resolved (unit tests).
fn guard_key_tag(guard: &JobState) -> Option<String> {
    guard.audit_key_tag.clone()
}

/// Drains `pipe` to EOF, retaining only the last `STEP_OUTPUT_TAIL_BYTES`.
/// Retention stays bounded even when a step emits unbounded progress
/// output, while the drain itself keeps the child's write end from ever
/// blocking on a full pipe.
pub(crate) fn drain_capped(pipe: &mut impl std::io::Read) -> Vec<u8> {
    drain_capped_collecting(pipe, &[]).0
}

/// R8-S7: a fresh random token (32 hex digits) binding one step's marker
/// lines to that step.
pub(crate) fn step_marker_token() -> Result<String, String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|err| format!("단계 경고 토큰을 만들지 못했습니다 (entropy): {err}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Most marker lines one step may raise PER MARKER (R5-S9; R8-S7: the cap
/// was shared, so a flood of step warnings hid an audit-key mismatch).
const MAX_MARKER_LINES: usize = 8;

/// [`drain_capped`] that also returns every complete line starting with
/// one of `markers` (marker stripped, at most [`MAX_MARKER_LINES`] per
/// marker, then one line saying how many more were left out) wherever it
/// appeared — R5-S9: a child's audit-key mismatch warning is printed first
/// and would otherwise fall out of the retained tail of a chatty step.
pub(crate) fn drain_capped_collecting(
    pipe: &mut impl std::io::Read,
    markers: &[&str],
) -> (Vec<u8>, Vec<String>) {
    let mut buffer = Vec::new();
    let mut found: Vec<String> = Vec::new();
    let mut per_marker = vec![0usize; markers.len()];
    // Bytes of the current, not yet terminated line (bounded).
    let mut line: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut take_line = |line: &mut Vec<u8>, found: &mut Vec<String>| {
        if !markers.is_empty() {
            let text = String::from_utf8_lossy(line);
            let text = text.trim_end_matches('\r');
            if let Some((which, rest)) = markers
                .iter()
                .enumerate()
                .find_map(|(which, marker)| text.strip_prefix(marker).map(|rest| (which, rest)))
            {
                per_marker[which] += 1;
                if per_marker[which] <= MAX_MARKER_LINES {
                    found.push(rest.trim().to_string());
                }
            }
        }
        line.clear();
    };
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                if !markers.is_empty() {
                    for &byte in &chunk[..read] {
                        if byte == b'\n' {
                            take_line(&mut line, &mut found);
                        } else if line.len() < 4096 {
                            line.push(byte);
                        }
                    }
                }
                buffer.extend_from_slice(&chunk[..read]);
                if buffer.len() > STEP_OUTPUT_TAIL_BYTES {
                    let excess = buffer.len() - STEP_OUTPUT_TAIL_BYTES;
                    buffer.drain(..excess);
                }
            }
        }
    }
    if !line.is_empty() {
        take_line(&mut line, &mut found);
    }
    for count in per_marker {
        if count > MAX_MARKER_LINES {
            found.push(format!(
                "같은 종류의 경고 {}건을 더 생략했습니다 / {} more warning(s) of this kind omitted",
                count - MAX_MARKER_LINES,
                count - MAX_MARKER_LINES
            ));
        }
    }
    (buffer, found)
}

/// Extract every top-level `videos[].id` from db/video_index.json and
/// write a validate-batch selection file covering all of them. The index
/// is one JSON document (see `scan_index_json`); parsing it properly keeps
/// `"id"` literals inside string values or nested ffprobe records from
/// being mistaken for video ids.
pub(crate) fn build_selection_file(case_dir: &Path, output: &Path) -> Result<usize, String> {
    let index_path = case_dir.join("db/video_index.json");
    let index = std::fs::read_to_string(&index_path)
        .map_err(|err| format!("failed to read {}: {err}", index_path.display()))?;
    let parsed =
        serde_json::from_str::<serde_json::Value>(&index).unwrap_or(serde_json::Value::Null);
    let ids: Vec<String> = parsed
        .get("videos")
        .and_then(|videos| videos.as_array())
        .map(|videos| {
            videos
                .iter()
                .filter_map(|video| video.get("id").and_then(|id| id.as_str()))
                .filter(|id| id.starts_with("vid_"))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    if ids.is_empty() {
        return Err("색인된 영상이 없습니다 (스캔 결과 확인 필요)".into());
    }
    let items = ids
        .iter()
        .map(|id| {
            format!(
                "{{\"selector\":{},\"kind\":\"video\",\"action\":\"validate\"}}",
                json_string(id)
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    let case_id = crate::selection::read_case_id(case_dir)?;
    let file = format!(
        "{{\"schema_version\":1,\"case_id\":{},\"items\":[{items}]}}",
        json_string(&case_id)
    );
    std::fs::write(output, file)
        .map_err(|err| format!("failed to write {}: {err}", output.display()))?;
    Ok(ids.len())
}

/// `POST /api/verify-sources` (FOR-03): live re-hash of every indexed
/// source against the recorded SHA-256 (`qa anomalies`, which writes
/// `evidence/logs/hash-verify.jsonl`), then refreshes the custody statement
/// so its recorded-vs-observed table reflects this run. Cancellable like any
/// other step.
pub(crate) fn api_verify_sources(state: &SharedState) -> String {
    match std::env::current_exe() {
        Ok(exe) => verify_sources_with_exe(state, &exe),
        Err(err) => api_err(&err.to_string()),
    }
}

/// [`api_verify_sources`] parameterised on the CLI executable (tests).
pub(crate) fn verify_sources_with_exe(state: &SharedState, exe: &Path) -> String {
    let case_dir = state_lock(state).case_dir.clone();
    let Some(case_dir) = case_dir else {
        return "{\"ok\":false,\"error\":\"먼저 INPUT 분석을 실행하십시오.\"}".to_string();
    };
    let _busy = match try_acquire_busy(state) {
        Ok(guard) => guard,
        Err(err) => return api_err(&err),
    };
    state_lock(state)
        .logs
        .push("원본 재검증: 색인된 모든 원본을 다시 해시하는 중…".into());
    let case_text = case_dir.to_string_lossy().to_string();
    // R12-I4: the run id the child wrote — the reported result must be
    // THIS run, never an older one the log happens to end on.
    let just_run = match run_step(
        exe,
        &["qa".into(), "anomalies".into(), case_text.clone()],
        state,
    ) {
        Ok(output) => crate::anomaly::printed_hash_verify_run_id(&output),
        Err(err) => return api_err(&err),
    };
    // Best effort: the custody statement is regenerated at package time too.
    // A cancel is not "best effort": the user stopped the run, so it is
    // reported as cancelled, never as a completed verification.
    if let Err(err) = run_step(exe, &["make-custody".into(), case_text], state) {
        if state_lock(state).cancel_requested {
            state_lock(state).logs.push(
                "경고: 원본 재검증을 중단했습니다 — 보관 이력서는 갱신되지 않았습니다.".into(),
            );
            return serde_json::json!({
                "ok": false,
                "cancelled": true,
                "error": "원본 재검증을 중단했습니다 — 보관 이력서가 갱신되지 않았습니다.",
            })
            .to_string();
        }
        warn_step(state, 4, format!("보관 이력서 갱신 건너뜀: {err}"));
    }
    match crate::anomaly::latest_hash_verify_summary(&case_dir) {
        Some(mut summary) => {
            // R12-I4: the result is not the run just made (the child did
            // not say which run it wrote, or the log's result is another
            // run): no current result — never an older run's counts.
            if summary.is_result && (just_run.is_none() || summary.run_id != just_run) {
                let reason = match &just_run {
                    None => {
                        "방금 실행한 재검증이 실행 id를 알리지 않아 결과를 이 실행과 대조할 수 없음"
                            .to_string()
                    }
                    Some(id) => format!(
                        "방금 실행한 재검증({id})이 아닌 실행({})이 현재 결과로 읽힘 — 이 실행의 결과를 확인할 수 없음",
                        summary.run_id.as_deref().unwrap_or("?")
                    ),
                };
                summary = crate::anomaly::HashVerifySummary {
                    unauthenticated: summary.unauthenticated,
                    withheld_reason: Some(reason.clone()),
                    not_verified_reason: Some(reason),
                    lane_status: summary.lane_status,
                    head_status: summary.head_status,
                    head_reason: summary.head_reason,
                    clock_note: summary.clock_note.clone(),
                    ..Default::default()
                };
            }
            // R11 P9/I2: a summary that is not verified (rows this PC
            // cannot authenticate, a withheld result) is said so in the
            // log and the response — never "모두 일치".
            let tail = match (&summary.not_verified_reason, summary.is_result) {
                (_, false) => format!(
                    " — 현재 결과 없음(결과 아님): {}",
                    summary.not_verified_reason.as_deref().unwrap_or_default()
                ),
                (Some(reason), true) => format!(" — 확인 불가(NOT VERIFIED): {reason}"),
                (None, true) => String::new(),
            };
            state_lock(state).logs.push(format!(
                "원본 재검증 완료: 일치 {} · 불일치 {} · 비교 불가 {} · 인증 안 됨 {}{tail}",
                summary.matched,
                summary.mismatched,
                summary.not_comparable,
                summary.unauthenticated
            ));
            serde_json::json!({
                "ok": true,
                "run_unix": summary.run_unix,
                "run_id": summary.run_id,
                "expected_run_id": just_run,
                "matched": summary.matched,
                "mismatched": summary.mismatched,
                "not_comparable": summary.not_comparable,
                "unauthenticated": summary.unauthenticated,
                "verified": summary.verified,
                "is_result": summary.is_result,
                "not_verified_reason": summary.not_verified_reason,
                // R13 P16 (track U contract): why there is no current
                // result, and the runs without a completion marker after
                // the last completed run — their mismatches are shown.
                "withheld_reason": summary.withheld_reason,
                "newer_runs": summary.newer_runs,
                "newer_records": summary.newer_records,
                "newer_mismatched": summary.newer_mismatched,
                "newer_mismatches": summary
                    .newer_mismatches
                    .iter()
                    .map(crate::anomaly::NewerMismatch::to_json)
                    .collect::<Vec<_>>(),
                "lane_status": summary.lane_status,
                // R14 I3 (track U contract): the sign-off lane's
                // `hash-verify-head` against the lane.
                "head_status": summary.head_status,
                // R15 I4/I5 (track U contract): why the head is unknown
                // (`other-pc` = "다른 PC 머리일 수 있음"), and "시계 이상".
                "head_reason": summary.head_reason,
                "clock_note": summary.clock_note,
                "log": crate::anomaly::HASH_VERIFY_REL_PATH,
                "custody_url": "case/reports/custody-statement.html",
            })
            .to_string()
        }
        None => api_err("재검증 결과 기록(hash-verify.jsonl)을 읽지 못했습니다."),
    }
}

/// `POST /api/recover-deleted`: find the deleted videos of the image from
/// the latest filesystem inspection (`scan-deleted`: graded deleted entries
/// plus unallocated-space carving, nothing read out), then regenerate the
/// review bundle so the candidates appear in the viewer. Each one is read
/// out of the image when the examiner plays or exports it.
///
/// UX-06: runs as a background job. The response is immediate —
/// `{ok:true, job:{kind, started_unix}}` — and progress, cancel and the
/// final outcome travel through `/api/status` (`job_kind`, `job`).
/// For a case made from a memory card, `?admin=1` lets Windows ask for the
/// rights to read the card; without it a refusal answers `needs_admin`.
pub(crate) fn api_recover_deleted(request: &Request, state: &SharedState) -> String {
    let admin = query_value(&request.query, "admin").as_deref() == Some("1");
    match std::env::current_exe() {
        Ok(exe) => recover_deleted_then_verify(state, &exe, None, admin),
        Err(err) => api_err(&err.to_string()),
    }
}

/// [`api_recover_deleted`] parameterised on the CLI executable (tests run
/// a fake step binary).
#[cfg(test)]
pub(crate) fn recover_deleted_with_exe(state: &SharedState, exe: &Path) -> String {
    recover_deleted_then_verify(state, exe, None, false)
}

/// [`recover_deleted_with_exe`]; with `verify_e01`, the E01 analysed in
/// place is hash-verified (ewfverify) after the scan, inside the same job —
/// the review is open meanwhile instead of waiting for a full-image read.
pub(crate) fn recover_deleted_then_verify(
    state: &SharedState,
    exe: &Path,
    verify_e01: Option<&Path>,
    admin: bool,
) -> String {
    let case_dir = state_lock(state).case_dir.clone();
    let Some(case_dir) = case_dir else {
        return "{\"ok\":false,\"error\":\"먼저 INPUT 분석을 실행하십시오.\"}".to_string();
    };
    let inspected = newest_tsk_inspection(&case_dir);
    if inspected.is_none()
        && let Some(card) = crate::card_recovery::source_of(&case_dir)
    {
        return recover_card(state, exe, case_dir, &card, admin);
    }
    let Some((image_path, partition_offset)) = inspected else {
        return "{\"ok\":false,\"error\":\"파일시스템 조사 결과가 없습니다 — 먼저 E01/이미지 분석을 실행하십시오.\"}"
            .to_string();
    };
    let case_text = case_dir.to_string_lossy().to_string();
    let args = vec!["scan-deleted".into(), case_text.clone()];
    let then = verify_e01.map(|e01| CaseJobStep {
        label: "E01 해시 검증",
        args: vec![
            "verify-e01".into(),
            case_text,
            e01.to_string_lossy().to_string(),
        ],
        start_log: "E01 해시 검증 중 — 이미지 전체를 읽어 수집 당시 해시와 비교합니다. 그동안 뷰어를 계속 쓸 수 있습니다.",
        failed_warning: "E01 해시 검증 실패 — 이미지가 수집 당시와 다를 수 있습니다. 검증 로그(evidence/logs/e01-verify-*.txt)를 확인하십시오",
    });
    start_case_job(
        state,
        exe,
        CaseJobSpec {
            kind: "recover-deleted",
            stage_label: "삭제 영상 찾기",
            case_dir,
            main_args: args,
            start_log: format!(
                "삭제 영상 찾는 중… 삭제 엔트리 확인 + 빈 영역 스캔 ({} @ 오프셋 {partition_offset}) — 그동안 뷰어를 계속 쓸 수 있습니다",
                image_path.display()
            ),
            done_log: "삭제 영상 찾기 완료 — 뷰어를 새로 고치면 삭제 영상 후보가 보입니다. 재생하면 그 영상만 이미지에서 읽습니다.",
            then,
        },
    )
}

/// `POST /api/client-summary` `{at, clock_offset, minutes}`: writes the
/// one-page summary for the client ([`crate::client_summary`]) and answers
/// `{ok, url}` with its place under `/case/`.
pub(crate) fn api_client_summary(request: &Request, state: &SharedState) -> String {
    let Some(case_dir) = state_lock(state).case_dir.clone() else {
        return api_err("먼저 케이스를 열거나 분석을 실행하십시오.");
    };
    let number = |name: &str, default: i64| match body_value(&request.body, name) {
        None => Ok(default),
        Some(text) => text
            .trim()
            .parse::<i64>()
            .map_err(|_| "숫자를 확인하십시오".to_string()),
    };
    let written = number("clock_offset", 0)
        .and_then(|offset| Ok((offset, number("minutes", 30)?)))
        .and_then(|(offset, minutes)| {
            let at = body_value(&request.body, "at").unwrap_or_default();
            crate::client_summary::Moment::parse(&at, offset, minutes)
        })
        .and_then(|moment| crate::client_summary::write(&case_dir, &moment));
    match written {
        Ok(path) => {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            serde_json::json!({"ok": true, "url": format!("exports/{name}")}).to_string()
        }
        Err(err) => api_err(&err),
    }
}

/// The card in drive `letter`, as the case remembers it.
#[cfg(windows)]
fn card_in(letter: char) -> Option<crate::card_recovery::CardSource> {
    crate::card_recovery::CardSource::volume(letter).ok()
}

#[cfg(not(windows))]
fn card_in(_letter: char) -> Option<crate::card_recovery::CardSource> {
    None
}

/// Whether the card can be read below its file system without administrator
/// rights (tried now: Windows decides per device).
#[cfg(windows)]
fn card_needs_admin(card: &crate::card_recovery::CardSource) -> bool {
    crate::volume::open_volume(card.letter)
        .is_err_and(|err| err.kind() == std::io::ErrorKind::PermissionDenied)
}

#[cfg(not(windows))]
fn card_needs_admin(_card: &crate::card_recovery::CardSource) -> bool {
    false
}

/// Finds the deleted videos of the case's memory card and reads them out.
fn recover_card(
    state: &SharedState,
    exe: &Path,
    case_dir: PathBuf,
    card: &crate::card_recovery::CardSource,
    admin: bool,
) -> String {
    let present = match card.find(false) {
        Ok(present) => present,
        Err(err) => return api_err(&err),
    };
    if !admin && card_needs_admin(&present) {
        state_lock(state).card_needs_admin = true;
        return serde_json::json!({
            "ok": false,
            "needs_admin": true,
            "error": crate::card_recovery::NEEDS_ADMIN,
        })
        .to_string();
    }
    let mut args = vec![
        "recover-card".to_string(),
        case_dir.to_string_lossy().to_string(),
    ];
    if admin {
        args.push("--admin".into());
    }
    let response = start_case_job(
        state,
        exe,
        CaseJobSpec {
            kind: "recover-deleted",
            stage_label: "삭제 영상 찾기",
            case_dir,
            main_args: args,
            start_log: format!(
                "삭제 영상 찾는 중… {} — 찾은 영상은 케이스로 꺼냅니다. 끝날 때까지 카드를 빼지 마십시오. 그동안 뷰어를 계속 쓸 수 있습니다",
                present.describe()
            ),
            done_log: "삭제 영상 찾기 완료 — 꺼낸 영상은 카드를 뺀 뒤에도 볼 수 있습니다. 뷰어를 새로 고치면 삭제 영상 후보가 보입니다.",
            then: None,
        },
    );
    if response.contains("\"ok\":true") {
        state_lock(state).card_needs_admin = false;
    }
    response
}

/// After a memory card was analysed: remember which card it was and look
/// for its deleted videos. Where Windows wants an administrator the
/// examiner is asked first (`card_needs_admin` in the status).
fn start_card_recovery_after_review(
    state: &SharedState,
    case_dir: &Path,
    card: &crate::card_recovery::CardSource,
) {
    // Also after an incomplete analysis: the jobs menu can go on from there.
    let recorded = crate::card_recovery::record_source(case_dir, &card.clone().with_recordings());
    {
        let guard = state_lock(state);
        if guard.phase != "review-ready" || guard.case_dir.as_deref() != Some(case_dir) {
            return;
        }
    }
    let started = recorded
        .and_then(|()| std::env::current_exe().map_err(|err| err.to_string()))
        .map(|exe| recover_card(state, &exe, case_dir.to_path_buf(), card, false));
    let failure = match started {
        Err(err) => err,
        Ok(answer) if answer.contains("\"ok\":true") || answer.contains("\"needs_admin\":true") => {
            return;
        }
        Ok(answer) => answer,
    };
    state_lock(state).logs.push(format!(
        "카드에서 삭제 영상 찾기를 시작하지 못했습니다 — 작업 메뉴의 '삭제 영상 찾기'로 다시 시도하십시오: {failure}"
    ));
}

/// After an E01/image analysis reached the review: start the deleted-video
/// scan in the background, so deleted candidates join the review while the
/// examiner already works on the live videos. A refusal (another job holds
/// the case) is logged; the examiner can start it from the jobs menu.
pub(crate) fn start_deleted_scan_after_review(
    state: &SharedState,
    case_dir: &Path,
    verify_e01: Option<&Path>,
) {
    {
        let guard = state_lock(state);
        if guard.phase != "review-ready" || guard.case_dir.as_deref() != Some(case_dir) {
            return;
        }
    }
    if newest_tsk_inspection(case_dir).is_none() {
        return;
    }
    let response = match std::env::current_exe() {
        Ok(exe) => recover_deleted_then_verify(state, &exe, verify_e01, false),
        Err(err) => api_err(&err.to_string()),
    };
    if !response.contains("\"ok\":true") {
        state_lock(state).logs.push(format!(
            "삭제 영상 찾기를 자동으로 시작하지 못했습니다 — 작업 메뉴의 '삭제 영상 찾기'로 다시 시도하십시오: {response}"
        ));
    }
}

/// `POST /api/carve`: run bounded signature carving over the case's
/// exported raw image (evidence/images/evidence.raw), then regenerate the
/// review bundle so carved candidates show up in the viewer. Requires the
/// full E01 pipeline (direct triage never exports a raw image).
///
/// UX-06: a background job with the same contract as recover-deleted.
pub(crate) fn api_carve(request: &Request, state: &SharedState) -> String {
    match std::env::current_exe() {
        Ok(exe) => carve_with_exe(request, state, &exe),
        Err(err) => api_err(&err.to_string()),
    }
}

/// [`api_carve`] parameterised on the CLI executable.
pub(crate) fn carve_with_exe(request: &Request, state: &SharedState, exe: &Path) -> String {
    let case_dir = state_lock(state).case_dir.clone();
    let Some(case_dir) = case_dir else {
        return "{\"ok\":false,\"error\":\"먼저 INPUT 분석을 실행하십시오.\"}".to_string();
    };
    let raw = case_dir.join("evidence/images/evidence.raw");
    if !raw.is_file() {
        return "{\"ok\":false,\"error\":\"카빙할 raw 이미지가 없습니다 — E01을 '빠른 검토' 없이 분석(전체 export)하면 사용할 수 있습니다.\"}".to_string();
    }
    let case_text = case_dir.to_string_lossy().to_string();
    let mut args = vec![
        "carve-file".into(),
        case_text,
        raw.to_string_lossy().to_string(),
    ];
    if query_value(&request.query, "reassemble").as_deref() == Some("1") {
        args.push("--reassemble".into());
    }
    for (param, flag) in [
        ("scan_offset", "--scan-offset"),
        ("scan_length", "--scan-length"),
    ] {
        if let Some(value) = query_value(&request.query, param)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            && value.parse::<u64>().is_ok()
        {
            args.push(flag.into());
            args.push(value);
        }
    }
    start_case_job(
        state,
        exe,
        CaseJobSpec {
            kind: "carve",
            stage_label: "시그니처 카빙",
            case_dir,
            main_args: args,
            start_log: format!("시그니처 카빙 실행 중… ({})", raw.display()),
            done_log: "카빙 완료 — 뷰어를 새로 열면 카빙 후보가 보입니다.",
            then: None,
        },
    )
}

/// `POST /api/audio-measure {all?}`: measure the real sound level of the
/// case's indexed videos that have an audio track (plan §2.2 "나중에 따로
/// 실행"), then regenerate the review so the viewer sees `audioLevels`.
/// Already-valid measurements are skipped unless `all` is true.
///
/// A background case job (`kind: "audio-measure"`) with the same contract
/// as recover-deleted / carve: busy lease, marks queue meanwhile, progress
/// and outcome through `/api/status` (`job_kind`, `job`).
pub(crate) fn api_audio_measure(request: &Request, state: &SharedState) -> String {
    match std::env::current_exe() {
        Ok(exe) => audio_measure_with_exe(request, state, &exe),
        Err(err) => api_err(&err.to_string()),
    }
}

/// [`api_audio_measure`] parameterised on the CLI executable.
pub(crate) fn audio_measure_with_exe(request: &Request, state: &SharedState, exe: &Path) -> String {
    let case_dir = state_lock(state).case_dir.clone();
    let Some(case_dir) = case_dir else {
        return "{\"ok\":false,\"error\":\"먼저 케이스를 열거나 분석을 실행하십시오.\"}"
            .to_string();
    };
    let mut args = vec![
        "measure-audio".into(),
        case_dir.to_string_lossy().to_string(),
    ];
    let all = body_value(&request.body, "all").as_deref() == Some("true");
    if all {
        args.push("--all".into());
    }
    start_case_job(
        state,
        exe,
        CaseJobSpec {
            kind: "audio-measure",
            stage_label: "소리 측정",
            case_dir,
            main_args: args,
            start_log: if all {
                "소리 측정 중… (전체 다시 측정)".to_string()
            } else {
                "소리 측정 중… (미측정 항목)".to_string()
            },
            done_log: "소리 측정 완료 — 뷰어를 새로 열면 측정 결과가 보입니다.",
            then: None,
        },
    )
}

/// `POST /api/confirm-read-outs`: compares every video read out of an image
/// that is not confirmed with the image, all at once. `?reindex=1` indexes
/// the images again first that changed since they were indexed.
pub(crate) fn api_confirm_read_outs(request: &Request, state: &SharedState) -> String {
    let reindex = query_value(&request.query, "reindex").as_deref() == Some("1");
    match std::env::current_exe() {
        Ok(exe) => confirm_read_outs_with_exe(state, &exe, reindex),
        Err(err) => api_err(&err.to_string()),
    }
}

pub(crate) fn confirm_read_outs_with_exe(state: &SharedState, exe: &Path, reindex: bool) -> String {
    let Some(case_dir) = state_lock(state).case_dir.clone() else {
        return api_err("먼저 케이스를 열거나 분석을 실행하십시오.");
    };
    let mut main_args = vec![
        "confirm-read-outs".into(),
        case_dir.to_string_lossy().to_string(),
    ];
    if reindex {
        main_args.push("--reindex".into());
    }
    start_case_job(
        state,
        exe,
        CaseJobSpec {
            kind: "confirm-read-outs",
            stage_label: "이미지와 다시 확인",
            main_args,
            case_dir,
            start_log: if reindex {
                "바뀐 이미지를 다시 검사·색인하고 꺼낸 영상을 견주는 중… 그동안 뷰어를 계속 쓸 수 있습니다"
            } else {
                "꺼낸 영상을 이미지와 견주는 중… 그동안 뷰어를 계속 쓸 수 있습니다"
            }
            .to_string(),
            done_log: "이미지와 견주기를 마쳤습니다",
            then: None,
        },
    )
}

/// What a background case job runs: one main CLI step, an optional
/// follow-up step, then make-review.
pub(crate) struct CaseJobSpec {
    pub(crate) kind: &'static str,
    pub(crate) stage_label: &'static str,
    pub(crate) case_dir: PathBuf,
    pub(crate) main_args: Vec<String>,
    pub(crate) start_log: String,
    pub(crate) done_log: &'static str,
    pub(crate) then: Option<CaseJobStep>,
}

/// A follow-up step of a case job. Its failure does not undo the main
/// step's result: it is reported as a warning (never silently) and the
/// review is still regenerated.
pub(crate) struct CaseJobStep {
    pub(crate) label: &'static str,
    pub(crate) args: Vec<String>,
    pub(crate) start_log: &'static str,
    pub(crate) failed_warning: &'static str,
}

/// Takes the busy lease, publishes the job in [`JobState::case_job`] and
/// runs it on a worker thread. Returns the immediate API response.
pub(crate) fn start_case_job(state: &SharedState, exe: &Path, spec: CaseJobSpec) -> String {
    // Fast refusal without touching `busy`; re-checked (with export-selected
    // and frame captures) under the lock below.
    if running_clip_job_count(state) > 0 {
        return api_err("내보내기·이어붙이기 작업이 진행 중입니다 — 끝난 뒤 다시 시도하십시오.");
    }
    let started_unix = crate::util::now_unix().unwrap_or(0);
    // R4-B17: busy, the side-work check and the case re-check share one
    // critical section — the caller read `spec.case_dir` before busy.
    let (lease, prior_phase) = {
        let mut guard = state_lock(state);
        // A clip export, join, export-selected or frame capture writes into
        // the case while make-review/recovery would rewrite it; case jobs
        // wait for all of them like finalize does.
        if let Some(refusal) = side_work_refusal(&guard, "다시 시도하십시오") {
            return api_err(&refusal);
        }
        let lease = match lease_busy_locked(&mut guard, state) {
            Ok(lease) => lease,
            Err(err) => return api_err(&err),
        };
        if guard.case_dir.as_deref() != Some(spec.case_dir.as_path()) {
            drop(guard);
            drop(lease);
            return api_err(CASE_SWITCHED_ERROR);
        }
        // The phase stays what it was (finding 9): marks queue during a
        // case job, so a shell reloaded mid-job must still open the review
        // stage. The job itself is reported via `job` / `job_kind`, and
        // `busy` (held by the lease) still blocks finalize and other jobs.
        let prior = guard.phase;
        guard.error = None;
        guard.case_job = Some(CaseJob {
            kind: spec.kind,
            started_unix,
            finished_unix: None,
            stage: 1,
            stages: if spec.then.is_some() { 3 } else { 2 },
            stage_label: spec.stage_label,
            state: "running",
            error: None,
        });
        guard.logs.push(spec.start_log.clone());
        (lease, prior)
    };
    let kind = spec.kind;
    let worker_state = Arc::clone(state);
    let exe = exe.to_path_buf();
    let spawned = thread::Builder::new()
        .name(format!("ft-{kind}"))
        .spawn(move || run_case_job(&worker_state, lease, &exe, spec, prior_phase));
    if spawned.is_err() {
        // The closure (and with it the lease) was dropped: busy is free.
        let mut guard = state_lock(state);
        guard.phase = prior_phase;
        guard.case_job = None;
        return api_err("작업 스레드 시작 실패");
    }
    serde_json::json!({
        "ok": true,
        "job": {"kind": kind, "started_unix": started_unix},
    })
    .to_string()
}

/// How a case job ended.
enum CaseJobEnd {
    Done,
    Cancelled,
    Failed(String),
}

/// Worker body: main step → make-review (re-run until it has seen every
/// mark queued meanwhile, like phase 2) → final state, released together
/// with `busy` under the marks gate.
fn run_case_job(
    state: &SharedState,
    lease: BusyLease,
    exe: &Path,
    spec: CaseJobSpec,
    prior_phase: &'static str,
) {
    let cancelled = || state_lock(state).cancel_requested;
    let end_with = |lease: BusyLease, end: CaseJobEnd| {
        let _gate = marks_gate();
        finish_case_job(state, lease, &spec, end, prior_phase);
    };
    match run_step(exe, &spec.main_args, state) {
        Ok(output) => {
            let mut guard = state_lock(state);
            if spec.kind == "audio-measure"
                && let Some(line) = crate::audio_level::summary_log_line(&output)
            {
                guard.logs.push(line);
            }
            guard.logs.push(output)
        }
        Err(_) if cancelled() => return end_with(lease, CaseJobEnd::Cancelled),
        // B15: measure-audio exit 4 completed (everything logged) with some
        // files unmeasurable — report the count and still regenerate the
        // review so the measured ones show.
        Err(err)
            if spec.kind == "audio-measure"
                && crate::audio_level::partial_error_count(&err).is_some() =>
        {
            let errors = crate::audio_level::partial_error_count(&err).unwrap_or(0);
            state_lock(state).logs.push(format!(
                "소리 측정 완료(오류 {errors}건) — 측정하지 못한 영상은 '미확인'으로 표시됩니다"
            ));
        }
        Err(err) => return end_with(lease, CaseJobEnd::Failed(err)),
    }
    if cancelled() {
        return end_with(lease, CaseJobEnd::Cancelled);
    }
    if let Some(step) = &spec.then {
        {
            let mut guard = state_lock(state);
            if let Some(job) = guard.case_job.as_mut() {
                job.stage = 2;
                job.stage_label = step.label;
            }
            guard.logs.push(step.start_log.to_string());
        }
        match run_step(exe, &step.args, state) {
            Ok(output) => state_lock(state).logs.push(output),
            Err(_) if cancelled() => return end_with(lease, CaseJobEnd::Cancelled),
            Err(err) => {
                let message = format!("{}: {err}", step.failed_warning);
                let mut guard = state_lock(state);
                guard.logs.push(format!("경고: {message}"));
                guard.warnings.push((4, message));
            }
        }
    }
    let mut seen_epoch = {
        let _gate = marks_gate();
        let drained = drain_pending_marks(state, &spec.case_dir);
        let mut guard = state_lock(state);
        if let Some(job) = guard.case_job.as_mut() {
            job.stage = job.stages;
            job.stage_label = "리뷰 생성";
        }
        if let Err(err) = drained {
            drop(guard);
            finish_case_job(state, lease, &spec, CaseJobEnd::Failed(err), prior_phase);
            return;
        }
        guard.marks_epoch
    };
    let case_text = spec.case_dir.to_string_lossy().to_string();
    for _ in 0..8 {
        match run_step(exe, &["make-review".into(), case_text.clone()], state) {
            Ok(output) => state_lock(state).logs.push(output),
            Err(_) if cancelled() => return end_with(lease, CaseJobEnd::Cancelled),
            Err(err) => return end_with(lease, CaseJobEnd::Failed(err)),
        }
        let _gate = marks_gate();
        if let Err(err) = drain_pending_marks(state, &spec.case_dir) {
            finish_case_job(state, lease, &spec, CaseJobEnd::Failed(err), prior_phase);
            return;
        }
        let epoch = state_lock(state).marks_epoch;
        if epoch == seen_epoch {
            finish_case_job(state, lease, &spec, CaseJobEnd::Done, prior_phase);
            return;
        }
        seen_epoch = epoch;
        state_lock(state)
            .logs
            .push("리뷰 생성 중 저장된 판독 마크를 포함하도록 리뷰를 다시 생성합니다.".into());
    }
    end_with(
        lease,
        CaseJobEnd::Failed(
            "리뷰 생성 중 판독 마크가 계속 바뀌어 안정화하지 못했습니다 — 다시 시도하십시오."
                .into(),
        ),
    );
}

/// Publishes the outcome and frees `busy` atomically. The caller holds the
/// marks gate; queued marks are applied first so none is stranded behind
/// a cancelled/failed job (a failure to apply them is a visible warning
/// and they stay queued — the finalize checklist then blocks on them).
fn finish_case_job(
    state: &SharedState,
    lease: BusyLease,
    spec: &CaseJobSpec,
    end: CaseJobEnd,
    prior_phase: &'static str,
) {
    let drain_failure = match end {
        CaseJobEnd::Done => None,
        _ => drain_pending_marks(state, &spec.case_dir).err(),
    };
    let finished = crate::util::now_unix().ok();
    lease.release_with(|guard| {
        if let Some(err) = drain_failure {
            guard.logs.push(format!("오류: {err}"));
            guard.warnings.push((4, err));
        }
        // make-review ran only on success; otherwise the phase the case
        // had before stays (an index-only case is not "review-ready").
        guard.phase = match (&end, prior_phase) {
            (CaseJobEnd::Done, _) => "review-ready",
            (_, "review-partial") => "review-partial",
            (_, "idle") => "idle",
            _ => "review-ready",
        };
        guard.byte_progress = None;
        let (job_state, error) = match &end {
            CaseJobEnd::Done => {
                guard.logs.push(spec.done_log.to_string());
                ("done", None)
            }
            CaseJobEnd::Cancelled => {
                let message = format!(
                    "{} 작업을 중단했습니다 — 결과가 리뷰에 반영되지 않았을 수 있습니다.",
                    spec.stage_label
                );
                guard.logs.push(format!("경고: {message}"));
                ("cancelled", Some(message))
            }
            CaseJobEnd::Failed(err) => {
                guard.logs.push(format!("오류: {err}"));
                guard.error = Some(err.clone());
                ("failed", Some(err.clone()))
            }
        };
        if let Some(job) = guard.case_job.as_mut() {
            job.state = job_state;
            job.error = error;
            job.finished_unix = finished;
        }
    });
}

/// `/api/status` view of the current/last case job (UX-06).
pub(crate) fn case_job_json(job: &CaseJob) -> serde_json::Value {
    let end = job
        .finished_unix
        .or_else(|| crate::util::now_unix().ok())
        .unwrap_or(job.started_unix);
    serde_json::json!({
        "kind": job.kind,
        "state": job.state,
        "started_unix": job.started_unix,
        "finished_unix": job.finished_unix,
        "elapsed_secs": end.saturating_sub(job.started_unix),
        "stage": job.stage,
        "stages": job.stages,
        "stage_label": job.stage_label,
        "error": job.error,
    })
}

#[cfg(test)]
#[path = "tests_r12_verify_sources.rs"]
mod tests_r12_verify_sources;
