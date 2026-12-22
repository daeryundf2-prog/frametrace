//! Finalize: the reviewer sign-off, the report rendered from it and the
//! sealed package, with the journal that undoes an interrupted run.

use super::jobs::{
    partial_step_warning, report_process_warning, run_step, run_step_cancellable,
    run_step_detailed_opts,
};
use super::marks::{
    CASE_SWITCHED_ERROR, drain_pending_marks, marks_gate, unresolved_queue_conflict_count,
};
use super::*;

/// Reviewer name as typed in the finalize dialog: trimmed, control
/// characters dropped, capped. It is recorded, never authenticated.
pub(crate) fn sanitize_examiner(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(120)
        .collect()
}

/// Where an in-progress finalize keeps its sign-off until the report
/// rendered from it succeeded; only then is it promoted to
/// `review/signoff.json` (SHOULD-FIX 6), and taken back again when the
/// package then fails (R11-S3).
pub(crate) const SIGNOFF_PENDING_REL_PATH: &str = "review/signoff.pending.json";

/// Writes a schema-v4 sign-off record (`report::Signoff::build_v4`)
/// atomically to `rel_path`. It binds the examiner to the current review
/// marks, their IN-OUT ranges and the tag map (`annotations_sha256`), the
/// SHA-256 of every annotated record's target file and the head of every
/// audit lane (`content_sha256`), so a later make-report / verify-package
/// can say whether anything it covers changed after the sign-off.
pub(crate) fn write_signoff(
    case_dir: &Path,
    rel_path: &str,
    examiner: &str,
) -> Result<crate::report::Signoff, String> {
    let signed_unix = crate::util::now_unix()? as i64;
    // A read failure refuses the sign-off (finding 8): binding it to an
    // empty mark list would misstate what the examiner signed.
    let signoff =
        crate::report::Signoff::build_v4(case_dir, examiner, signed_unix).map_err(|err| {
            format!("최종화 차단: 검토자 기록에 묶을 판독 내용을 읽지 못했습니다 — {err}")
        })?;
    let path = case_dir.join(rel_path);
    crate::util::write_text_atomic(&path, &signoff.text)
        .map_err(|err| format!("검토자 기록 저장 실패 {}: {err}", path.display()))?;
    Ok(signoff)
}

#[cfg(test)]
thread_local! {
    /// Sign-offs handed to the audit hook on this thread (tests, R4-B18).
    pub(crate) static SIGNOFF_AUDIT_CALLS: std::cell::RefCell<Vec<(PathBuf, String)>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// Test override: the error the audit hook returns on this thread.
    pub(crate) static SIGNOFF_AUDIT_FAIL: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

/// R8-I9: records that a finalize abandoned the sign-off entry it had
/// already chained (the finalize is already failing; the sign-off is
/// simply never promoted).
///
/// R9-S5: a failure to record it was only a job log line, and the error
/// the finalize returned did not say that the audit trail now shows an
/// unfinished finalize's sign-off as the latest one. It returns that
/// explanation (also logged) for the caller to append to its error.
fn abandon_signoff(
    case_dir: &Path,
    signoff_text: &str,
    reason: &str,
    state: &SharedState,
) -> Option<String> {
    let err = crate::report::record_signoff_abandoned(case_dir, signoff_text, reason).err()?;
    let note = abandon_failure_note(&err);
    state_lock(state).logs.push(format!("경고: {note}"));
    Some(note)
}

/// R9-S5: what a failed abandon record means for the examiner.
fn abandon_failure_note(err: &str) -> String {
    format!(
        "또한 이 검토자 기록을 감사 로그에 '완료되지 않음'으로 남기지 못했습니다 ({err}). 감사 로그(evidence/logs/signoff-log.jsonl)에는 끝나지 않은 이 최종화의 검토자 기록이 마지막 기록으로 남아 있어, 이후 보고서·검증이 그것을 최신 검토자 기록으로 볼 수 있습니다. 감사 로그 폴더를 쓸 수 있는지 확인한 뒤 최종화를 다시 실행하면 새 검토자 기록이 그 뒤에 남습니다."
    )
}

#[cfg(test)]
thread_local! {
    /// R10-S1 test hook: how many sign-off promotion renames fail (as an
    /// antivirus / indexer handle would) before one is attempted for real.
    pub(crate) static FAIL_SIGNOFF_PROMOTIONS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

/// R10-S1: promotes the pending sign-off to `review/signoff.json`,
/// retried for the rename budget. R9 tried once: a handle an antivirus or
/// indexer held on the fresh file for a moment failed the finalize.
/// R11-S7: a missing pending file fails at once, and the wait is logged.
///
/// R11-S3: this runs BEFORE package-case (R10 promoted after publishing,
/// so a failed promotion left a published package with an unpromoted
/// sign-off: the `…_INCOMPLETE` packages, which finalize no longer makes).
fn promote_signoff(pending: &Path, target: &Path, state: &SharedState) -> std::io::Result<()> {
    retry_logged(state, "검토자 기록 확정", &mut || {
        #[cfg(test)]
        if FAIL_SIGNOFF_PROMOTIONS.with(|left| {
            let n = left.get();
            left.set(n.saturating_sub(1));
            n > 0
        }) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "injected: file in use",
            ));
        }
        std::fs::rename(pending, target)
    })
}

/// R4-B18 call site for track D's `record_signoff_audit(case_dir,
/// &Signoff)` (D13: chains the sign-off into `signoff-log.jsonl`, keyed
/// when an audit key is configured).
///
/// Parses `signoff_json` (the exact pending `signoff.json` text) into
/// `report::Signoff` and appends it with `report::record_signoff_audit`.
pub(crate) fn record_signoff_audit(case_dir: &Path, signoff_json: &str) -> Result<(), String> {
    #[cfg(test)]
    {
        SIGNOFF_AUDIT_CALLS.with(|calls| {
            calls
                .borrow_mut()
                .push((case_dir.to_path_buf(), signoff_json.to_string()))
        });
        if let Some(err) = SIGNOFF_AUDIT_FAIL.with(|fail| fail.borrow().clone()) {
            return Err(err);
        }
    }
    // D13: chain the exact record bytes (any schema) into
    // `evidence/logs/signoff-log.jsonl` via track D's public function.
    let signoff = crate::report::Signoff::parse(signoff_json)
        .ok_or_else(|| "검토자 기록이 올바르지 않습니다 (검토자 이름 없음)".to_string())?;
    crate::report::record_signoff_audit(case_dir, &signoff)
}

/// SHA-256 of the package's `manifest.sha256`: one value an examiner can
/// write down to pin the whole packaged file list.
pub(crate) fn package_manifest_sha256(package_dir: &Path) -> Option<String> {
    audit::digest_file(&package_dir.join("manifest.sha256")).ok()
}

pub(crate) fn api_finalize(request: &Request, state: &SharedState) -> String {
    finalize_with_hooks(request, state, &|| {})
}

/// [`api_finalize`] with a hook between the first read of the bound case
/// and taking `busy` (tests switch the case there, R4-B11).
pub(crate) fn finalize_with_hooks(
    request: &Request,
    state: &SharedState,
    before_busy: &dyn Fn(),
) -> String {
    let case_dir = state_lock(state).case_dir.clone();
    let Some(case_dir) = case_dir else {
        return "{\"ok\":false,\"error\":\"먼저 INPUT 분석을 실행하십시오.\"}".to_string();
    };
    let examiner = sanitize_examiner(&body_value(&request.body, "examiner").unwrap_or_default());
    if examiner.is_empty() {
        return api_err("검토자 이름을 입력하십시오 (보고서에 입력값 그대로 기록됩니다).");
    }
    before_busy();
    let _busy = match try_acquire_busy(state) {
        Ok(guard) => guard,
        Err(err) => return api_err(&err),
    };
    // R4-B11: the case the examiner confirmed must still be the bound one
    // now that `busy` (which open-case respects) is held.
    if state_lock(state).case_dir.as_deref() != Some(case_dir.as_path()) {
        return api_err(CASE_SWITCHED_ERROR);
    }
    // UX-09 / S1: clip exports, export-selected and frame captures run
    // without `busy`; sealing while one is still writing into the case
    // would package a torn or missing artifact. The check and the seal
    // flag (which refuses new write ops) share one lock.
    let _seal = match try_begin_seal(state) {
        Ok(seal) => seal,
        Err(err) => return api_err(&err),
    };
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(err) => {
            return format!(
                "{{\"ok\":false,\"error\":{}}}",
                json_string(&err.to_string())
            );
        }
    };
    finalize_with_exe(&exe, &case_dir, &examiner, state)
}

/// Finalize body, parameterised on the `frametrace` executable so tests can
/// drive the real CLI (the test binary itself is not a frametrace CLI).
/// The caller holds the busy guard.
pub(crate) fn finalize_with_exe(
    exe: &Path,
    case_dir: &Path,
    examiner: &str,
    state: &SharedState,
) -> String {
    // R16 (track I, I5): make-report --rehash refuses to start when a lane
    // its scan appends to (sign-off, anomaly, re-verification) cannot take
    // an append (a torn last line). R17-S5: checked FIRST, read-only, so
    // such a case is refused before anything at all is written — no
    // recovery of an earlier journal, no superseded entry (R16 ran the
    // check after them), no begin entry, journal or local record.
    // R18-S6: in the finalize's own words (R17 said "이상 징후 검사를
    // 시작하지 않았습니다" here).
    if let Err((rel, err)) = crate::anomaly::scan_lanes_appendable(case_dir, true) {
        return finalize_refused(
            state,
            format!(
                "최종화 차단: {rel}에 이어 쓸 수 없음: {err} — 최종화는 아무것도 쓰지 않았습니다 (그 감사 로그 파일이 읽기 전용이거나 다른 프로그램이 잡고 있지 않은지, 마지막 줄이 찢기지 않았는지 확인하십시오)."
            ),
        );
    }
    // R12-S2: an earlier finalize of this case that was interrupted (its
    // journal is still on disk) is cleaned up first — the caller holds
    // `busy`, so it is not this workstation's live finalize.
    if super::finalize_journal::journal_path(case_dir).exists()
        && let Some(recovery) =
            super::finalize_journal::recover(case_dir, state, crate::package::rename_retry_budget())
    {
        let blocking = recovery.blocking;
        let set_aside = recovery.set_aside;
        let detail = recovery.detail.clone();
        apply_recovery(state, recovery);
        // Only a stale report is left for this finalize to cure; anything
        // else (a sign-off not taken back, no abandon record, R13: an
        // unpaired journal, another PC's recent one) would be overwritten
        // by a new journal — refused.
        if blocking {
            return api_err(&format!(
                "최종화 차단: 이전에 중단된 최종화를 정리하지 못했습니다 — {detail}"
            ));
        }
        // R13-S5: another PC's journal older than 24 h is moved aside
        // (never recovered here, never deleted). R14-S8: the package that
        // finalize reserved is marked beside it (never renamed).
        if set_aside {
            let marked = match super::finalize_journal::read_journal(case_dir) {
                Ok(Some(journal)) => {
                    super::finalize_journal::mark_other_host_package(case_dir, &journal)
                }
                _ => None,
            };
            match super::finalize_journal::set_aside(case_dir, "other-host") {
                Ok(path) => {
                    let mut guard = state_lock(state);
                    guard.logs.push(format!(
                        "다른 PC의 오래된 최종화 저널을 {}(으)로 옮겼습니다 (복구하지 않음).",
                        path.display()
                    ));
                    if let Some(note) = marked {
                        guard.logs.push(format!("경고: {note}"));
                    }
                }
                Err(err) => {
                    return api_err(&format!(
                        "최종화 차단: 다른 PC의 최종화 저널을 옮기지 못했습니다 — {err}"
                    ));
                }
            }
        }
        // A journal of this PC kept only for its stale report: this
        // finalize re-renders the report, so its begin entry is closed.
        match super::finalize_journal::assess(case_dir) {
            None => {}
            Some(super::finalize_journal::Assessment::Open(journal, _)) => {
                // R15 (P21): `resolved` before the journal goes, then removed.
                // R17-S4 (P28): a record that cannot advance loses its
                // `open` file; when that fails too the journal stays.
                let resolved = match crate::report::record_finalize_resolved(
                    case_dir,
                    &journal.finalize_id,
                    Some(&journal.signoff_sha256),
                    "superseded",
                ) {
                    Ok(()) => {
                        match super::finalize_journal::advance_or_drop(
                            &journal,
                            case_dir,
                            super::finalize_journal::LOCAL_RESOLVED,
                            None,
                        ) {
                            Ok(super::finalize_journal::Settled::Advanced) => {}
                            Ok(super::finalize_journal::Settled::Dropped) => {
                                state_lock(state).logs.push(format!(
                                    "경고: {}",
                                    super::finalize_journal::dropped_note(&journal.finalize_id)
                                ));
                            }
                            Err(err) => {
                                return api_err(&format!(
                                    "최종화 차단: 이전 최종화를 이 PC의 로컬 기록에 '정리됨'으로 남기지 못했고 열린 기록도 지우지 못했습니다 — {err} (로컬 설정 폴더에 쓸 수 있는지 확인한 뒤 다시 시도하십시오)"
                                ));
                            }
                        }
                        true
                    }
                    Err(err) => {
                        state_lock(state).logs.push(format!("경고: {err}"));
                        false
                    }
                };
                if let Err(err) =
                    super::finalize_journal::remove_journal(case_dir, &journal.finalize_id)
                {
                    return api_err(&format!(
                        "최종화 차단: 이전 최종화 저널을 지우지 못했습니다 — {err}"
                    ));
                }
                if resolved {
                    let _ = super::finalize_journal::remove_local_record(&journal.finalize_id);
                }
            }
            // R14: anything else still there (a finished finalize whose
            // complete entry could not be written, a journal whose removal
            // failed) would make this finalize's exclusive journal fail.
            Some(_) => {
                return api_err(&format!(
                    "최종화 차단: 이전 최종화 저널이 남아 있습니다 — {detail}"
                ));
            }
        }
    }
    // Never seal without the latest marks (SHOULD-FIX 5): marks queued on
    // disk by an earlier enrichment run are applied first, and a failure
    // blocks the finalize instead of packaging a stale review.
    {
        let _gate = marks_gate();
        if let Err(err) = drain_pending_marks(state, case_dir) {
            return api_err(&format!(
                "최종화 차단: 저장 대기 중인 판독 마크를 케이스에 반영하지 못했습니다 — {err}"
            ));
        }
    }
    // §10.2: a queued save that met another window's change is an open
    // decision — sealing now would sign one side of it unseen.
    let open_conflicts = match unresolved_queue_conflict_count(case_dir) {
        Ok(count) => count,
        Err(err) => {
            return api_err(&format!(
                "최종화 차단: 해결하지 않은 저장 충돌이 있는지 확인할 수 없습니다 — {err}"
            ));
        }
    };
    if open_conflicts > 0 {
        return api_err(&format!(
            "최종화 차단: 저장 충돌 {open_conflicts}건을 먼저 해결하십시오 (뷰어의 충돌 목록에서 서버 값 또는 내 값을 선택해 저장)."
        ));
    }
    let case_text = case_dir.to_string_lossy().to_string();
    {
        // `busy` belongs to the caller's guard: setting or clearing it here
        // would release it while that guard is still alive.
        let mut guard = state_lock(state);
        guard.phase = "finalizing";
        guard.error = None;
        guard.logs.push("리뷰 데이터 갱신 중…".into());
    }
    // §10.2: re-render the review bundle from the database being signed,
    // so the packaged review/data-bundle.js carries every mark saved since
    // the last analysis (it is otherwise only rebuilt by a pipeline run).
    if let Err(err) = run_step(exe, &["make-review".into(), case_text.clone()], state) {
        let message = format!(
            "최종화 차단: 리뷰 데이터(review/data-bundle.js)를 갱신하지 못했습니다 — {err}"
        );
        let mut guard = state_lock(state);
        guard.phase = "review-ready";
        guard.error = Some(message.clone());
        return api_err(&message);
    }
    // The sign-off is written to a pending file that make-report reads
    // (--signoff) so the report names the reviewer, and is promoted to
    // review/signoff.json after the report succeeded and BEFORE the package
    // is written (R11-S3); a package failure restores the previous record,
    // so a failed finalize never leaves a sign-off behind (SHOULD-FIX 6).
    let pending_signoff = case_dir.join(SIGNOFF_PENDING_REL_PATH);
    let signoff_target = case_dir.join(crate::report::SIGNOFF_REL_PATH);
    let signoff = match write_signoff(case_dir, SIGNOFF_PENDING_REL_PATH, examiner) {
        Ok(signoff) => signoff,
        Err(err) => return finalize_refused(state, err),
    };
    // R11-S3 / R12-S3: the record the promotion will replace is read
    // BEFORE anything durable happens (it goes into the journal, fsync'd —
    // R11 kept it in memory only); one that cannot be kept refuses here.
    let previous = match read_previous_signoff(&signoff_target) {
        Ok(previous) => previous,
        Err(err) => {
            let _ = std::fs::remove_file(&pending_signoff);
            return finalize_refused(
                state,
                format!(
                    "검토자 기록 확정 실패: {err} — 최종화는 끝나지 않았고 패키지는 만들지 않았습니다. 원인(파일을 잡고 있는 프로그램 등)을 해결한 뒤 최종화를 다시 실행하십시오."
                ),
            );
        }
    };
    // R12-S6: a "previous" record that was itself an abandoned finalize's
    // (its restore failed earlier) is never restored as if confirmed.
    // R13 I2 (P16): one whose lane entry a lane-repair follows is
    // "unknown" — never restored as current either (`previous_repaired`).
    let previous_lane = previous
        .as_deref()
        .map(crate::sha256::digest_bytes)
        .and_then(|sha| crate::report::signoff_lane_state_sha(case_dir, &sha).ok());
    let previous_abandoned = previous_lane.is_some_and(|lane| lane.abandoned);
    let previous_repaired = previous_lane.is_some_and(|lane| lane.repaired_after);
    // R13-S1/S2 (P15): the ONE reports/ name this finalize's package-case
    // may publish, recorded with the rest in the lane's begin entry.
    let finalize_id = match new_finalize_id() {
        Ok(id) => id,
        Err(err) => {
            let _ = std::fs::remove_file(&pending_signoff);
            return finalize_refused(state, err);
        }
    };
    let journal = super::finalize_journal::FinalizeJournal {
        finalize_id,
        host_id: crate::util::host_id(),
        writer: crate::util::current_writer(),
        writer_image_sha256: super::finalize_journal::own_exe_sha256(),
        started_unix: crate::util::now_unix().unwrap_or(0),
        examiner: examiner.to_string(),
        signoff_sha256: signoff.record_sha256(),
        previous_signoff_sha256: previous.as_deref().map(crate::sha256::digest_bytes),
        package_name: choose_package_name(case_dir),
        state: super::finalize_journal::STATE_IN_PROGRESS.to_string(),
    };
    let refuse_unjournaled = |err: String, state: &SharedState| {
        let _ = std::fs::remove_file(&pending_signoff);
        finalize_refused(
            state,
            format!(
                "최종화 차단: {err} — 중단되면 되돌릴 기록이 없어 최종화하지 않았습니다 (review 폴더와 감사 로그 폴더를 쓸 수 있는지 확인하십시오)."
            ),
        )
    };
    // (R16-I5 / R17-S5: the scan-lane preflight ran first of all, above.)
    // R14 (P18): this PC's local open-finalize record first — outside the
    // case folder, so a copy or share of the case never carries it; a
    // recovery acts only where it agrees with the journal and the lane.
    if let Err(err) = journal
        .local_record(case_dir, super::finalize_journal::LOCAL_OPEN)
        .write()
    {
        return refuse_unjournaled(err, state);
    }
    // Undoes what was written so far when a later preparation step fails
    // (nothing of the sign-off has been chained, rendered or promoted).
    let unwind = |journal_created: bool| {
        if journal_created {
            let _ = super::finalize_journal::remove_journal(case_dir, &journal.finalize_id);
        }
        let _ = super::finalize_journal::remove_local_record(&journal.finalize_id);
    };
    // R13 (P15): the keyed begin entry — a journal is acted on only when
    // it pairs with it — then (R12-S2, P13) the journal, both before the
    // sign-off is chained, rendered or promoted, so an interruption
    // anywhere after this point is found and cleaned up on the next start
    // / open-case.
    if let Err(err) = crate::report::record_finalize_begin(case_dir, &journal.begin_entry()) {
        unwind(false);
        return refuse_unjournaled(err, state);
    }
    let refuse_begun = |err: String, journal_created: bool, state: &SharedState| {
        let _ = crate::report::record_finalize_resolved(
            case_dir,
            &journal.finalize_id,
            Some(&journal.signoff_sha256),
            "refused",
        );
        unwind(journal_created);
        refuse_unjournaled(err, state)
    };
    // R14-S4: created exclusively — another finalize's journal (another
    // PC on a shared case) is never overwritten.
    if let Err(err) = journal.create_exclusive(case_dir) {
        return refuse_begun(err, false, state);
    }
    // R13-S11: the previous record's bytes beside the journal (fsync'd) —
    // R14-S4: only once the journal is this finalize's, so a concurrent
    // finalize's copy is never overwritten.
    if let Err(err) = super::finalize_journal::write_previous_signoff(case_dir, previous.as_deref())
    {
        return refuse_begun(err, true, state);
    }
    // R4-B18 / D13: the sign-off is chained into the audit trail right
    // after it is written and BEFORE make-report and package-case, so the
    // packaged report and verify-package find it in `signoff-log.jsonl`.
    // A failed append fails the finalize (a seal whose sign-off is not in
    // the chain would claim more than it can prove). If report or package
    // fails later, the chained entry stays (append-only) but the sign-off
    // is never left promoted (abandoned in the chain, R8-I9).
    if let Err(err) = record_signoff_audit(case_dir, &signoff.text) {
        let _ = std::fs::remove_file(&pending_signoff);
        let _ = crate::report::record_finalize_resolved(
            case_dir,
            &journal.finalize_id,
            Some(&journal.signoff_sha256),
            "refused",
        );
        unwind(true);
        return finalize_refused(
            state,
            format!("검토자 기록을 감사 로그에 남기지 못했습니다: {err}"),
        );
    }
    #[cfg(test)]
    if STOP_FINALIZE_AT.with(|stop| stop.get()) == Some(FinalizeStop::Chain) {
        return "{\"ok\":false,\"error\":\"test: stopped after the chain append\"}".to_string();
    }
    state_lock(state).logs.push("결과 보고서 생성 중…".into());
    // --rehash makes the packaged report re-digest every indexed source file
    // and flag hash-revalidation mismatches — the integrity claim behind a
    // finalized package should rest on live digests, not stored scan hashes.
    let report = run_step(
        exe,
        &[
            "make-report".into(),
            case_text.clone(),
            "--rehash".into(),
            "--signoff".into(),
            pending_signoff.to_string_lossy().to_string(),
        ],
        state,
    );
    // R11-S3: the sign-off is promoted BEFORE the package is written, so
    // the package carries the promoted record and a published package is
    // a completed finalize. Now a failure at any point leaves no package
    // that reads as final (R12-S1: one already published is marked).
    let mut promoted = false;
    let promotion: Result<(), String> = match &report {
        Ok(_) => match promote_signoff(&pending_signoff, &signoff_target, state) {
            Ok(()) => {
                promoted = true;
                Ok(())
            }
            Err(err) => Err(format!(
                "검토자 기록 확정 실패: {}: {err} — 최종화는 끝나지 않았고 패키지는 만들지 않았습니다. 원인(파일을 잡고 있는 프로그램 등)을 해결한 뒤 최종화를 다시 실행하십시오.",
                signoff_target.display()
            )),
        },
        Err(err) => Err(err.clone()),
    };
    #[cfg(test)]
    if promoted && STOP_FINALIZE_AT.with(|stop| stop.get()) == Some(FinalizeStop::Promotion) {
        return "{\"ok\":false,\"error\":\"test: stopped after the promotion\"}".to_string();
    }
    let packaging = match &promotion {
        Ok(()) => run_package_step(exe, case_dir, &case_text, &journal.package_name, state),
        Err(err) => Err(err.clone()),
    };
    #[cfg(test)]
    if STOP_FINALIZE_AT.with(|stop| stop.get()) == Some(FinalizeStop::Package) {
        return "{\"ok\":false,\"error\":\"test: stopped after package-case\"}".to_string();
    }
    // R15 (P21): package-case succeeded — this PC's local record says so
    // right away, with the SHA-256 of the manifest it left (the only proof
    // a later recovery accepts that the finalize got past its package; the
    // case folder's own contents can be forged). A record that cannot be
    // advanced stays `open`: a crash before the complete entry then rolls
    // the finalize back (safe side).
    // R16 (P24): the `packaged` state is its own file (created, never a
    // rewrite — a program holding `<id>.json` cannot stop it); R16-S7: the
    // manifest is hashed streaming (any size).
    if packaging.is_ok() {
        let manifest = super::finalize_journal::published_reserved(case_dir, &journal.package_name)
            .and_then(|dir| package_manifest_sha256(&dir));
        if let Err(err) =
            journal.advance_local(case_dir, super::finalize_journal::LOCAL_PACKAGED, manifest)
        {
            state_lock(state).logs.push(format!(
                "경고: 열린 최종화 로컬 기록을 갱신하지 못했습니다: {err}"
            ));
        }
    }
    #[cfg(test)]
    if STOP_FINALIZE_AT.with(|stop| stop.get()) == Some(FinalizeStop::Packaged) {
        return "{\"ok\":false,\"error\":\"test: stopped after the packaged record\"}".to_string();
    }
    // R10-S3: the package this finalize's package-case published, from
    // its own `output:` line (R9 marked the folder with the newest mtime).
    let published = packaging
        .as_ref()
        .ok()
        .and_then(|out| super::media::published_package_dir(case_dir, out));
    // R9-S5: why the abandon record could not be written, if it failed.
    let mut abandon_note: Option<String> = None;
    // R11-S5/S6: what a failed finalize left that must not read as final.
    let mut leftover: Vec<String> = Vec::new();
    // R12-S2: something the journal must keep for a later recovery.
    let mut unresolved = false;
    // ... and something other than the stale report.
    let mut blocking_leftover = false;
    // R12-S6: `Some(stale)` once the re-render ran (R11 never cleared it).
    let mut rerendered_stale: Option<bool> = None;
    let mut incomplete_dirs: Vec<PathBuf> = Vec::new();
    if let Err(reason) = &packaging {
        // R12-S1 (P14): a package this finalize's package-case published
        // (killed or failing after its publish rename) or kept under its
        // work-folder name is renamed `…_INCOMPLETE` / marked beside —
        // R11 left it plainly named, and it verified as a final package.
        // R13-S2: only this finalize's reserved name (and the folder its
        // own `output:` line names). R13-S8: a folder that could not be
        // marked (kept work folder included) keeps the journal, blocking.
        let marked = super::finalize_journal::mark_unfinished_packages(
            case_dir,
            &journal.package_name,
            reason,
            "finalize failed after package-case published it",
            crate::package::rename_retry_budget(),
            None,
        );
        leftover.extend(marked.notes);
        incomplete_dirs = marked.dirs;
        if marked.failed
            || super::finalize_journal::published_reserved(case_dir, &journal.package_name)
                .is_some()
        {
            unresolved = true;
            blocking_leftover = true;
        }
        // R8-I9: the sign-off entry is already in the chain; mark it
        // abandoned so it never reads as the case's latest sign-off.
        abandon_note = abandon_signoff(case_dir, &signoff.text, reason, state);
        if abandon_note.is_some() {
            unresolved = true;
            blocking_leftover = true;
        }
        let _ = std::fs::remove_file(&pending_signoff);
        // R11-S3: a promoted sign-off of a finalize whose package failed
        // is taken back (the previous record restored, or none). R12-S4:
        // never cancellable; R12-S6: an abandoned previous record is not
        // restored; R12-S7: written back durably.
        if promoted {
            if previous_repaired {
                // R13 I2: kept for the examiner beside the kept journal.
                unresolved = true;
                blocking_leftover = true;
                leftover.push(format!(
                    "이전 검토자 기록은 서명 감사 레인이 그 항목 뒤에서 수리되어(lane-repair) 확정 여부를 알 수 없어 되돌리지 않았습니다 — 보관본 {}을 확인하십시오.",
                    super::finalize_journal::PREVIOUS_SIGNOFF_REL_PATH
                ));
            }
            match super::finalize_journal::restore_previous(
                &signoff_target,
                previous.as_deref().filter(|_| !previous_repaired),
                previous_abandoned,
                state,
                crate::package::rename_retry_budget(),
            ) {
                Ok(None) => {}
                Ok(Some(note)) => leftover.push(note),
                Err(err) => {
                    unresolved = true;
                    blocking_leftover = true;
                    leftover.push(format!(
                        "{}에 끝나지 않은 이번 최종화의 검토자 기록이 남아 있습니다 (이전 상태로 되돌리지 못함: {err}) — 감사 로그에는 '완료되지 않음'으로 기록되어 최신 검토자 기록으로 쓰이지 않지만, 최종화를 다시 실행해 새 기록으로 바꾸십시오.",
                        signoff_target.display()
                    ));
                }
            }
        }
        // The report on disk was rendered with the abandoned sign-off;
        // re-render it from the restored state so it does not name a
        // reviewer for a finalize that never completed. R11-S5: a failed
        // re-render is part of the error (and `report_stale`). R12-S4: a
        // cleanup step — a cancel that stopped the package does not kill it.
        if report.is_ok() {
            match run_step_cancellable(
                exe,
                &["make-report".into(), case_text.clone()],
                &|| false,
                state,
            ) {
                Ok(_) => rerendered_stale = Some(false),
                Err(rerender) => {
                    rerendered_stale = Some(true);
                    unresolved = true;
                    leftover.push(format!(
                        "보고서를 다시 만들지 못했습니다 — reports/case-report.html이 확정되지 않은 이번 검토자 기록으로 만들어진 채 남아 있습니다 (최종 결과로 쓰지 마십시오): {rerender}"
                    ));
                }
            }
        }
        // R12-S2: the journal stays only while something is left for a
        // later recovery to redo.
        // Kept, its state says whether only the stale report is left.
        let journal_result = if unresolved {
            let only_report = rerendered_stale == Some(true) && !blocking_leftover;
            journal.rewrite_as(
                if only_report {
                    super::finalize_journal::STATE_RECOVERED
                } else {
                    super::finalize_journal::STATE_INTERRUPTED
                },
                case_dir,
            )
        } else {
            // R13 (P15): cleaned up — the begin entry is closed first.
            // R14 (P18): the local record goes once the lane says so;
            // R15 (P21): rewritten `resolved` before the journal goes.
            // R17-S4 (P28): a record that cannot advance loses its `open`
            // file; when that fails too the journal is KEPT (R16 removed it
            // with the record still `open`).
            let mut settled = Ok(());
            let resolved = match crate::report::record_finalize_resolved(
                case_dir,
                &journal.finalize_id,
                Some(&journal.signoff_sha256),
                "failed",
            ) {
                Ok(()) => {
                    match super::finalize_journal::advance_or_drop(
                        &journal,
                        case_dir,
                        super::finalize_journal::LOCAL_RESOLVED,
                        None,
                    ) {
                        Ok(super::finalize_journal::Settled::Advanced) => {}
                        Ok(super::finalize_journal::Settled::Dropped) => {
                            state_lock(state).logs.push(format!(
                                "경고: {}",
                                super::finalize_journal::dropped_note(&journal.finalize_id)
                            ));
                        }
                        Err(err) => settled = Err(err),
                    }
                    true
                }
                Err(err) => {
                    state_lock(state).logs.push(format!("경고: {err}"));
                    false
                }
            };
            match settled {
                Err(err) => {
                    let detail = format!(
                        "이 PC의 최종화 로컬 기록에 '정리됨'을 남기지 못했고 열린 기록도 지우지 못해({err}) 최종화 저널을 남겼습니다 — 로컬 설정 폴더에 쓸 수 있는지 확인한 뒤 케이스를 다시 여십시오."
                    );
                    super::finalize_journal::remember_complete_failure(
                        &journal.finalize_id,
                        &detail,
                    );
                    leftover.push(detail);
                    Ok(())
                }
                Ok(()) => {
                    let removed =
                        super::finalize_journal::remove_journal(case_dir, &journal.finalize_id);
                    if removed.is_ok() && resolved {
                        let _ = super::finalize_journal::remove_local_record(&journal.finalize_id);
                    }
                    removed
                }
            }
        };
        if let Err(err) = journal_result {
            state_lock(state).logs.push(format!(
                "경고: 최종화 저널을 쓰거나 지우지 못했습니다: {err}"
            ));
        }
    }
    // Every disk read happens before the state lock is taken.
    let finished = match &packaging {
        Ok(_) => {
            let manifest_sha256 = published.as_deref().and_then(package_manifest_sha256);
            // R10-S2: packages earlier finalizes left incomplete are named
            // (never deleted: the examiner decides what to keep).
            let leftovers = super::media::incomplete_package_dirs(case_dir);
            // R13-S3 (P15): the lane records the completion BEFORE the
            // journal goes, so a journal whose removal fails is only
            // deleted by the next recovery (R12 then treated the completed
            // finalize as interrupted and marked its package incomplete).
            #[cfg(test)]
            let injected = FAIL_FINALIZE_COMPLETE.with(|cell| cell.get());
            #[cfg(not(test))]
            let injected = false;
            let complete_error = if injected {
                Some("test: injected finalize-complete failure".to_string())
            } else {
                crate::report::record_finalize_complete(
                    case_dir,
                    &journal.finalize_id,
                    &journal.signoff_sha256,
                    &journal.package_name,
                    manifest_sha256.as_deref(),
                )
                .err()
            };
            // R12-S2: the finalize completed — its journal goes, and (R14
            // P18) its local record. R14-S2: when the lane did not take the
            // complete entry both are kept as `completed-unrecorded` (R13
            // removed the journal anyway, leaving the begin entry open for
            // good) and the next recovery writes the entry.
            let journal_left = match &complete_error {
                None => {
                    // R15 (P21): `completed` BEFORE the journal goes — R14
                    // left the record `open` when its removal (the last
                    // step) failed, and a cut complete entry plus a rebuilt
                    // journal then rolled the good finalize back (R14
                    // reviewer PoC A). R16 (P24): `completed` is its own
                    // file, created beside the others (R15 rewrote
                    // `<id>.json`, which a program holding it without
                    // delete sharing stopped — R15 reviewer PoC). When it
                    // cannot be created the journal is KEPT as
                    // `completed-unrecorded` (the next recovery records it
                    // here; the lane already holds the complete entry).
                    // R17-S1 (P28): when neither `packaged` nor `completed`
                    // could be created (a full disk) the `open` file is
                    // deleted on the spot — the record is then gone (a
                    // rebuilt journal is "로컬 기록 없음", never rolled
                    // back) and the journal goes; R16 left the record
                    // `open` beside a `completed-unrecorded` journal, and a
                    // cut lane tail rolled the good finalize back. Only when
                    // that deletion fails too is the journal kept.
                    match super::finalize_journal::advance_or_drop(
                        &journal,
                        case_dir,
                        super::finalize_journal::LOCAL_COMPLETED,
                        manifest_sha256.clone(),
                    )
                    .map(|settled| {
                        if settled == super::finalize_journal::Settled::Dropped {
                            state_lock(state).logs.push(format!(
                                "경고: 최종화는 끝났습니다. {}",
                                super::finalize_journal::dropped_note(&journal.finalize_id)
                            ));
                        }
                    }) {
                        Err(err) => {
                            state_lock(state).logs.push(format!(
                                "경고: 최종화는 끝났지만 이 PC의 최종화 로컬 기록에 'completed'를 남기지 못했습니다 ({err}) — 최종화 저널을 'completed-unrecorded'로 남겼고, 다음에 케이스를 열 때 다시 남깁니다."
                            ));
                            journal
                                .rewrite_as(
                                    super::finalize_journal::STATE_COMPLETED_UNRECORDED,
                                    case_dir,
                                )
                                .err()
                        }
                        Ok(()) => {
                            let left = super::finalize_journal::remove_journal(
                                case_dir,
                                &journal.finalize_id,
                            )
                            .err();
                            if left.is_none()
                                && let Err(err) = super::finalize_journal::remove_local_record(
                                    &journal.finalize_id,
                                )
                            {
                                state_lock(state).logs.push(format!(
                                    "경고: 최종화는 끝났지만 이 PC의 최종화 로컬 기록을 다 지우지 못했습니다 ({err}) — 'completed'로 남아 있어 복구 대상이 아니며, 서버를 다시 시작하면 30일 뒤 정리됩니다."
                                ));
                            }
                            left
                        }
                    }
                }
                Some(lane) => {
                    // R17-S1 (P28): `completed-unrecorded` not creatable
                    // with the record still `open` → the `open` file goes
                    // (the kept journal then reads "로컬 기록 없음": never
                    // rolled back, never recorded complete — dismiss it).
                    if let Ok(super::finalize_journal::Settled::Dropped) =
                        super::finalize_journal::advance_or_drop(
                            &journal,
                            case_dir,
                            super::finalize_journal::STATE_COMPLETED_UNRECORDED,
                            None,
                        )
                    {
                        state_lock(state).logs.push(format!(
                            "경고: {} 남은 최종화 저널은 '짝 없음(로컬 기록 없음)'으로 보이며, 이 PC는 그 완료를 다시 기록하지 않습니다 — review/signoff.json과 이번 패키지를 확인한 뒤 저널을 옮기십시오.",
                            super::finalize_journal::dropped_note(&journal.finalize_id)
                        ));
                    }
                    journal
                        .rewrite_as(
                            super::finalize_journal::STATE_COMPLETED_UNRECORDED,
                            case_dir,
                        )
                        .err()
                        .map(|err| format!("{err}; {lane}"))
                }
            };
            if let Some(err) = &complete_error {
                state_lock(state).logs.push(format!(
                    "경고: 최종화는 끝났지만 그 완료를 서명 감사 레인에 남기지 못했습니다 ({err}) — 최종화 저널을 'completed-unrecorded'로 남겼고, 다음에 케이스를 열 때 완료 기록을 다시 남깁니다."
                ));
            }
            Some((manifest_sha256, leftovers, journal_left))
        }
        Err(_) => None,
    };
    let mut guard = state_lock(state);
    match (packaging, finished) {
        (Ok(_), Some((manifest_sha256, leftovers, journal_left))) => {
            let package_dir = published;
            let package_url = package_dir
                .as_ref()
                .and_then(|path| path.strip_prefix(case_dir).ok())
                .map(|relative| relative.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default();
            guard.phase = "done";
            guard.byte_progress = None;
            guard.package_dir = package_dir.clone();
            // R11-S5/S6: this finalize rendered the report and completed.
            guard.report_stale = false;
            guard.finalize_incomplete = None;
            // R12-S2: so did whatever an interrupted one left.
            guard.finalize_recovered = None;
            if let Some(err) = journal_left {
                guard.logs.push(format!(
                    "경고: 최종화는 끝났지만 최종화 저널을 지우지 못했습니다 ({err}) — 서명 감사 레인에 완료가 기록되어 있으면 다음에 이 케이스를 열 때 저널만 지워집니다."
                ));
            }
            if package_dir.is_none() {
                guard.logs.push(
                    "경고: package-case 출력에서 패키지 위치(output: 줄)를 찾지 못했습니다 — reports 폴더에서 이번 패키지를 직접 확인하십시오.".to_string(),
                );
            }
            guard.logs.push(format!(
                "보고서·패키지 생성 완료. 검토자(입력값 기록): {examiner}{}",
                manifest_sha256
                    .as_deref()
                    .map(|hash| format!(" · manifest.sha256 SHA-256 {hash}"))
                    .unwrap_or_default()
            ));
            if !leftovers.is_empty() {
                guard.logs.push(format!(
                    "참고: 이전 최종화가 끝나지 않아 남은 미완료 패키지 {}개가 reports 폴더에 있습니다 (자동으로 지우지 않음 — 최종 결과로 쓰지 마십시오): {}",
                    leftovers.len(),
                    leftovers
                        .iter()
                        .map(|dir| dir.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            serde_json::json!({
                "ok": true,
                "package_url": package_url,
                "package_dir": package_dir.as_ref().map(|dir| dir.to_string_lossy().to_string()),
                "examiner": examiner,
                "manifest_sha256": manifest_sha256,
                "incomplete_packages": leftovers
                    .iter()
                    .map(|dir| dir.to_string_lossy().to_string())
                    .collect::<Vec<_>>(),
                "report_stale": false,
            })
            .to_string()
        }
        (packaging, _) => {
            if let Some(note) = abandon_note {
                leftover.insert(0, note);
            }
            let error = std::iter::once(packaging.err().unwrap_or_default())
                .chain(leftover.iter().cloned())
                .collect::<Vec<_>>()
                .join(" ");
            guard.phase = "review-ready";
            guard.error = Some(error.clone());
            // R12-S6: a re-render that succeeded clears it (R11 only ever
            // set it).
            if let Some(stale) = rerendered_stale {
                guard.report_stale = stale;
            }
            // R11-S6: kept in the job state (and /api/status) until a
            // finalize completes, so a reload still shows it.
            guard.finalize_incomplete = (!leftover.is_empty()).then(|| leftover.join(" "));
            serde_json::json!({
                "ok": false,
                "error": error,
                "report_stale": guard.report_stale,
                "finalize_incomplete": guard.finalize_incomplete.is_some(),
                // R12-S1: packages this finalize published / kept, now
                // `…_INCOMPLETE` or marked beside.
                "incomplete_package_dirs": incomplete_dirs
                    .iter()
                    .map(|dir| dir.to_string_lossy().to_string())
                    .collect::<Vec<_>>(),
            })
            .to_string()
        }
    }
}

/// A finalize refused before anything was promoted: back to review-ready
/// with the error shown.
fn finalize_refused(state: &SharedState, message: String) -> String {
    let mut guard = state_lock(state);
    guard.phase = "review-ready";
    guard.error = Some(message.clone());
    api_err(&message)
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FinalizeStop {
    Chain,
    Promotion,
    Package,
    /// R15: after the `packaged` local record was written.
    Packaged,
}

#[cfg(test)]
thread_local! {
    /// R12-S2 test hook: the finalize returns at this point as if the
    /// process had died there (nothing after it runs — no cleanup, the
    /// journal stays).
    pub(crate) static STOP_FINALIZE_AT: std::cell::Cell<Option<FinalizeStop>> =
        const { std::cell::Cell::new(None) };
    /// R12-S1 test hook: the package step's cancel ignores a package that
    /// is already published (the kill lands after the publish rename —
    /// the race the published check cannot close).
    pub(crate) static CANCEL_IGNORES_PUBLISH: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
    /// R13 test hook: the base of the package name a finalize reserves
    /// on this thread (fake CLIs publish a fixed `package_1`).
    pub(crate) static PACKAGE_BASE_FOR_TEST: std::cell::Cell<Option<&'static str>> =
        const { std::cell::Cell::new(None) };
    /// R14-S2 test hook: the `finalize-complete` lane append fails.
    pub(crate) static FAIL_FINALIZE_COMPLETE: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// R12-S1 (P14): package-case for a finalize. A cancel (`/api/cancel`, the
/// shutdown dialog's "작업 중단 후 서버 종료") stops it only until it has
/// published its package: once a new `reports/package_*` holding a
/// manifest exists, the cancel is deferred and the step runs to its end;
/// and an exit code observed as success is a success whatever arrived
/// meanwhile. A cancel that still lands after the publish rename (the
/// check and the kill are not atomic) is caught by the failure path,
/// which marks the published package incomplete.
fn run_package_step(
    exe: &Path,
    case_dir: &Path,
    case_text: &str,
    package_name: &str,
    state: &SharedState,
) -> Result<String, String> {
    let deferred = std::cell::Cell::new(false);
    let cancelled = || {
        if !state_lock(state).cancel_requested || deferred.get() {
            return false;
        }
        #[cfg(test)]
        if CANCEL_IGNORES_PUBLISH.with(|hook| hook.get()) {
            return true;
        }
        // Disk check outside the state lock (R13-S2: its reserved name).
        if super::finalize_journal::published_reserved(case_dir, package_name).is_none() {
            return true;
        }
        deferred.set(true);
        state_lock(state).logs.push(
            "중단 요청을 받았지만 패키지가 이미 게시되어 패키지 단계를 끝까지 진행합니다 (게시된 뒤 끊으면 이름만 평범한 미완료 패키지가 남습니다)."
                .to_string(),
        );
        false
    };
    let args = [
        "package-case".to_string(),
        case_text.to_string(),
        "--package-name".to_string(),
        package_name.to_string(),
    ];
    let run = run_step_detailed_opts(exe, &args, &cancelled, true, state)?;
    if run.partial {
        report_process_warning(state, partial_step_warning(&args, &run.output));
    }
    Ok(run.output)
}

/// R13 (P15): a random id naming one finalize in its journal and lane
/// entries.
fn new_finalize_id() -> Result<String, String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|err| format!("최종화 ID를 만들지 못했습니다 (entropy: {err})"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// R13-S2 (P15): the `reports/` name this finalize's package-case is told
/// to publish under — `package_<unix>` (`_001`, … when taken), free of a
/// folder, of a finalize-incomplete marker naming it and of a kept work
/// folder meant for it. package-case fails rather than pick another.
fn choose_package_name(case_dir: &Path) -> String {
    let reports = case_dir.join("reports");
    let reserved: std::collections::BTreeSet<String> = std::fs::read_dir(&reports)
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|entry| {
                    crate::join::package_reservation_of(&entry.file_name().to_string_lossy())
                })
                .collect()
        })
        .unwrap_or_default();
    #[allow(unused_mut)]
    let mut base = format!("package_{}", crate::util::now_unix().unwrap_or(0));
    #[cfg(test)]
    if let Some(fixed) = PACKAGE_BASE_FOR_TEST.with(|cell| cell.get()) {
        base = fixed.to_string();
    }
    (0..10_000u32)
        .map(|n| {
            if n == 0 {
                base.clone()
            } else {
                format!("{base}_{n:03}")
            }
        })
        .find(|name| {
            let candidate = reports.join(name);
            std::fs::symlink_metadata(&candidate).is_err()
                && !crate::package::finalize_incomplete_marker(&candidate).exists()
                && !reserved.contains(name)
        })
        .unwrap_or(base)
}

/// R11-S3: what `target` holds now — kept (in the journal) so a finalize
/// whose package then fails can take its sign-off back. A previous record
/// that cannot be read is an error BEFORE anything is promoted (it could
/// not be put back).
fn read_previous_signoff(target: &Path) -> Result<Option<Vec<u8>>, String> {
    match std::fs::symlink_metadata(target) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("{}: {err}", target.display())),
        Ok(meta) if !meta.is_file() => Err(format!(
            "{}: 파일이 아닙니다 (기존 검토자 기록을 보관할 수 없음)",
            target.display()
        )),
        Ok(_) => std::fs::read(target)
            .map(Some)
            .map_err(|err| format!("{}: {err}", target.display())),
    }
}

/// R12-S2: puts what [`super::finalize_journal::recover`] did into the job
/// state (shown by /api/status until a finalize completes or another case
/// is bound).
pub(crate) fn apply_recovery(state: &SharedState, recovery: super::finalize_journal::Recovery) {
    apply_recovery_locked(&mut state_lock(state), recovery);
}

/// [`apply_recovery`] inside a lock the caller holds. R13: only a recovery
/// that cleaned something up is `finalize_recovered` ("복구됨"); a journal
/// left alone (unpaired, another PC's, a live writer, unreadable) is shown
/// by `finalize_journal` and the job log only.
pub(crate) fn apply_recovery_locked(
    guard: &mut JobState,
    recovery: super::finalize_journal::Recovery,
) {
    if recovery.report_stale {
        guard.report_stale = true;
    }
    if recovery.recovered {
        guard.finalize_recovered = Some(recovery.detail);
    }
}

/// R11-S7: [`crate::package::retry_within`] for the rename budget with
/// NotFound final (a missing file never appears by waiting — R10 retried
/// it for 12 s) and a job-log line while a busy file is waited out.
pub(crate) fn retry_logged(
    state: &SharedState,
    what: &str,
    op: &mut dyn FnMut() -> std::io::Result<()>,
) -> std::io::Result<()> {
    retry_logged_within(state, what, crate::package::rename_retry_budget(), op)
}

/// [`retry_logged`] with an explicit budget (R13-S7: the start-up
/// recovery's is shorter).
pub(crate) fn retry_logged_within(
    state: &SharedState,
    what: &str,
    budget: Duration,
    op: &mut dyn FnMut() -> std::io::Result<()>,
) -> std::io::Result<()> {
    let mut reported = 0u64;
    crate::package::retry_within_notify(
        budget,
        op,
        &crate::package::is_final_rename_error,
        &mut |waited| {
            let secs = waited.as_secs();
            if secs > reported {
                reported = secs;
                state_lock(state)
                    .logs
                    .push(format!("{what}: 파일 사용 중, 재시도 {secs}초"));
            }
        },
    )
}
