//! The reviewer sign-off (`review/signoff.json`): the record and its digests,
//! the evidence hashes and audit lanes it binds, its entries in the sign-off
//! lane, and the check of a recorded sign-off against the case as it is now.

/// Relative path of the finalize sign-off record inside a case.
pub const SIGNOFF_REL_PATH: &str = "review/signoff.json";

/// Parses `review/signoff.json` into `(examiner, signed_unix)`.
pub fn parse_signoff(text: &str) -> Option<(String, i64)> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let examiner = value.get("examiner")?.as_str()?.trim().to_string();
    if examiner.is_empty() {
        return None;
    }
    let signed = value
        .get("signed_unix")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    Some((examiner, signed))
}

/// Digest of the content a finalize sign-off covers: since sign-off
/// schema v3 the review marks with their IN-OUT ranges plus the tag map
/// (`signoff_content_json`); v2 records digested the report's marks JSON
/// (`review_marks_json`: status / time / examiner / note only).
pub fn signoff_content_sha256(content_json: &str) -> String {
    crate::sha256::digest_bytes(content_json.as_bytes())
}

/// Sign-off schema version whose `content_sha256` covers ranges and tags.
pub const SIGNOFF_SCHEMA_VERSION: u64 = 3;

/// The current content digests a sign-off record is compared with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignoffDigests {
    /// v3 binding: marks (with IN-OUT ranges) and tags.
    pub content: String,
    /// v2 binding: the report's marks JSON (status / time / examiner / note).
    pub legacy: String,
}

/// Whether the content a sign-off was given for is still what the report
/// shows (SHOULD-FIX 6): an old sign-off must never read as current.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignoffCurrency {
    /// Marks (incl. ranges) and tags are unchanged since the sign-off.
    Current,
    /// The review marks changed after the sign-off.
    Changed,
    /// An older (schema < 3) record whose status/note binding still
    /// matches, but which never covered ranges or tags: whether those
    /// changed cannot be checked.
    LegacyBinding,
    /// The record predates content binding; currency cannot be checked.
    Unbound,
    /// R6-I1: a v4 record whose every CHECKED binding matches, but with at
    /// least one item that could not be checked — never "current".
    PartiallyVerified,
}

impl SignoffCurrency {
    pub fn label(self) -> &'static str {
        match self {
            Self::Current => "sign-off 이후 판독 마크(구간·태그 포함) 변경 없음",
            Self::Changed => "sign-off 이후 판독 마크가 변경됨 — 현재 내용에 대한 sign-off가 아님",
            Self::LegacyBinding => {
                "이전 형식 sign-off — 마크 상태·메모는 일치하나 IN-OUT 구간·태그 변경 여부는 확인 불가"
            }
            Self::Unbound => "sign-off 대상 내용 해시 없음 — 이후 변경 여부 확인 불가",
            Self::PartiallyVerified => {
                "확인한 항목은 일치하나 일부 항목 확인 불가 — 서명 일치를 단정할 수 없음"
            }
        }
    }
}

/// Compares the sign-off's recorded `content_sha256` with the current
/// content. A record below [`SIGNOFF_SCHEMA_VERSION`] is compared with the
/// legacy digest: a mismatch is a real change, a match only says status and
/// notes are unchanged (ranges/tags were never bound).
pub fn signoff_currency(signoff_text: &str, current: &SignoffDigests) -> SignoffCurrency {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(signoff_text) else {
        return SignoffCurrency::Unbound;
    };
    let Some(recorded) = value.get("content_sha256").and_then(|v| v.as_str()) else {
        return SignoffCurrency::Unbound;
    };
    let schema = value
        .get("schema_version")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    if schema > SIGNOFF_SCHEMA_V4 {
        // R7-I2: a schema this build never writes is never "current".
        return SignoffCurrency::Unbound;
    }
    if schema == SIGNOFF_SCHEMA_V4 {
        // D13: a v4 record's content_sha256 also covers the evidence and
        // lane anchors, which only `check_signoff` can recompute; the
        // marks/tags/ranges part is its `annotations_sha256` (the v3
        // digest). Callers holding only the digests get that part.
        return match value.get("annotations_sha256").and_then(|v| v.as_str()) {
            Some(annotations) if annotations == current.content => SignoffCurrency::Current,
            Some(_) => SignoffCurrency::Changed,
            None => SignoffCurrency::Unbound,
        };
    }
    if schema >= SIGNOFF_SCHEMA_VERSION {
        if recorded == current.content {
            SignoffCurrency::Current
        } else {
            SignoffCurrency::Changed
        }
    } else if recorded == current.legacy {
        SignoffCurrency::LegacyBinding
    } else {
        SignoffCurrency::Changed
    }
}

/// Banner naming the reviewer recorded at finalize time. The wording is
/// deliberately "recorded as entered": the workstation has no login, so the
/// name is the examiner's own typed statement, not an authenticated identity.
/// It also states whether the review marks changed after that sign-off.
pub fn signoff_banner_html(examiner: &str, signed_unix: i64, currency: SignoffCurrency) -> String {
    let (background, border, tail) = match currency {
        SignoffCurrency::Current => (
            "#eef4f8",
            "#b9d0e0",
            " — 이 기록 이후 판독 마크는 변경되지 않았습니다 (상태·메모·IN-OUT 구간·태그 모두 일치). (아래 '판독' 열에 구간·태그 표시)".to_string(),
        ),
        SignoffCurrency::Changed => (
            "#fce8e6",
            "#e6a49c",
            " — <strong>주의: 이 기록 이후 판독 마크가 변경되었습니다. 아래 내용은 검토자가 최종화한 시점과 다르며, 이 기록은 현재 내용에 대한 sign-off가 아닙니다. 다시 최종화하십시오.</strong>".to_string(),
        ),
        SignoffCurrency::LegacyBinding => (
            "#fff4e0",
            "#f4c790",
            " — 이 기록은 이전 형식이라 판독 마크의 상태·메모만 대상으로 합니다(이후 변경 없음). IN-OUT 구간·태그가 이후 바뀌었는지는 확인할 수 없습니다 — 다시 최종화하면 함께 기록됩니다.".to_string(),
        ),
        SignoffCurrency::Unbound => (
            "#fff4e0",
            "#f4c790",
            " — 이 기록에는 대상 내용의 해시가 없어 이후 판독 마크 변경 여부를 확인할 수 없습니다.".to_string(),
        ),
        // R6-I1: amber, never the "unchanged" wording.
        SignoffCurrency::PartiallyVerified => (
            "#fff4e0",
            "#f4c790",
            " — <strong>일부 항목 확인 불가 — 서명 일치를 단정할 수 없습니다.</strong> 확인한 항목은 서명 시와 일치합니다(아래 목록).".to_string(),
        ),
    };
    format!(
        "<div style=\"padding:8px 16px;background:{background};border-bottom:1px solid {border};font-size:13px\">검토자: <strong>{}</strong> (최종화 시 입력·기록된 이름이며 신원 인증은 아닙니다; 기록 시각 {} UTC, unix {}){tail}</div>",
        crate::util::html_escape(examiner),
        crate::custody::utc_timestamp(signed_unix),
        signed_unix
    )
}

/// HTML comment naming the exact sign-off record a report was rendered
/// with (SHA-256 of the record file's bytes), so `package-case` packages
/// that record and not a leftover one (I10).
pub fn signoff_source_marker(signoff_text: &str) -> String {
    format!(
        "<!-- frametrace:signoff-sha256={} -->",
        crate::sha256::digest_bytes(signoff_text.as_bytes())
    )
}

/// The sign-off record digest a rendered report names (see
/// [`signoff_source_marker`]); `None` for a report without a sign-off or
/// one rendered before the marker existed.
pub fn report_signoff_sha256(html: &str) -> Option<&str> {
    let start =
        html.find("<!-- frametrace:signoff-sha256=")? + "<!-- frametrace:signoff-sha256=".len();
    let hex = html.get(start..start + 64)?;
    (hex.bytes().all(|b| b.is_ascii_hexdigit()) && html[start + 64..].starts_with(" -->"))
        .then_some(hex)
}

/// D10 helper for `verify-package` check 5: whether a rendered report was
/// rendered from exactly this sign-off record — the report's
/// `frametrace:signoff-sha256` marker must equal the SHA-256 of the
/// record's bytes (an examiner-name comparison alone accepts a swapped
/// record). `Err` names what differs.
pub fn report_matches_signoff(report_html: &str, signoff_text: &str) -> Result<(), String> {
    let actual = crate::sha256::digest_bytes(signoff_text.as_bytes());
    match report_signoff_sha256(report_html) {
        Some(marker) if marker == actual => Ok(()),
        Some(marker) => Err(format!(
            "the report was rendered from sign-off record {marker}, not from this record ({actual})"
        )),
        None => Err(
            "the report carries no sign-off record marker (rendered without a sign-off, or before markers existed)"
                .to_string(),
        ),
    }
}

/// Sign-off content schema v4 (D13, contract §8 / plan "§D4 as
/// implemented"): the v3 binding (marks with IN-OUT ranges, tags) plus the
/// SHA-256 of each annotated record's target file and the head of every
/// audit lane at sign-off time (truncation anchors).
pub const SIGNOFF_SCHEMA_V4: u64 = 4;

/// The chained audit lane every sign-off is recorded in (D13).
pub const SIGNOFF_LOG_REL_PATH: &str = "evidence/logs/signoff-log.jsonl";

/// What a v4 sign-off binds besides the marks: record id → target file
/// SHA-256 (`None` when the case had no hash for it), and lane → head.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SignoffBindings {
    pub evidence: std::collections::BTreeMap<String, Option<String>>,
    pub lanes: std::collections::BTreeMap<String, crate::audit::LaneHead>,
}

/// The parseable rows of the case index `db/videos.jsonl` (plain data, not
/// a chained lane). Missing = empty; unreadable = error.
fn index_rows(root: &std::path::Path) -> Result<Vec<serde_json::Value>, String> {
    match crate::case_move::read_index(root, "db/videos.jsonl") {
        Ok(text) => Ok(text
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .collect()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(format!("db/videos.jsonl을(를) 읽지 못했습니다: {err}")),
    }
}

/// The non-empty string `key` of a log row.
fn field(row: &serde_json::Value, key: &str) -> Option<String> {
    row.get(key)
        .and_then(|v| v.as_str())
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

/// Every record id → SHA-256 the case (or package) at `root` knows:
/// indexed videos (`db/videos.jsonl`), carve candidates, recovered inodes
/// (`inode:<offset>:<inode>`, the report's id) and joined outputs
/// (`join:<hash16>`). Later log entries win. A missing source is empty; an
/// unreadable one is an error.
pub fn evidence_hashes(
    root: &std::path::Path,
) -> Result<std::collections::BTreeMap<String, String>, String> {
    // R9 P3/I3: a hash a sign-off binds or is compared with comes only from
    // a lane entry usable here — the LAST such entry per id. An id whose
    // only entries are not authenticated (keys held) has no hash here
    // ("확인 불가"), never the unauthenticated value.
    let lane_rows = |rel: &str| -> Result<Vec<serde_json::Value>, String> {
        crate::audit::read_lane_rows(&root.join(rel))
            .map(|lane| lane.usable_values())
            .map_err(|err| format!("{rel}을(를) 읽지 못했습니다: {err}"))
    };
    let mut out = std::collections::BTreeMap::new();
    let read_outs = crate::read_out::ReadOuts::load(root);
    for row in index_rows(root)? {
        let sha = field(&row, "id").and_then(|id| read_outs.hash_of(&id, field(&row, "sha256")));
        if let (Some(id), Some(sha)) = (field(&row, "id"), sha) {
            out.insert(id, sha.to_ascii_lowercase());
        }
    }
    for row in lane_rows("artifacts/carved/carve-log.jsonl")? {
        if let (Some(id), Some(sha)) = (field(&row, "id"), field(&row, "sha256")) {
            out.insert(id, sha.to_ascii_lowercase());
        }
    }
    for row in lane_rows("evidence/logs/tsk-audit.jsonl")? {
        if field(&row, "event").as_deref() != Some("recover-inode") {
            continue;
        }
        let id = crate::tsk::recovered_record_id(&row);
        match read_outs.hash_of(&id, field(&row, "sha256")) {
            Some(sha) => out.insert(id, sha.to_ascii_lowercase()),
            None => out.remove(&id),
        };
    }
    for row in lane_rows("artifacts/joined/join-log.jsonl")? {
        let row = crate::join::with_record_id(row);
        if let (Some(id), Some(sha)) = (field(&row, "record_id"), field(&row, "output_sha256")) {
            out.insert(id, sha.to_ascii_lowercase());
        }
    }
    Ok(out)
}

/// The bindings of `ids` at `root` now: each id's target SHA-256 and the
/// head of every chained lane present ([`crate::audit::collect_chain_lanes`]).
pub fn signoff_bindings<'a>(
    root: &std::path::Path,
    ids: impl IntoIterator<Item = &'a str>,
) -> Result<SignoffBindings, String> {
    let hashes = evidence_hashes(root)?;
    let evidence = ids
        .into_iter()
        .map(|id| (id.to_string(), hashes.get(id).cloned()))
        .collect();
    let mut lanes = std::collections::BTreeMap::new();
    for rel in crate::audit::collect_chain_lanes(root) {
        if let Some(head) = crate::audit::lane_head(&root.join(&rel))
            .map_err(|err| format!("감사 레인 {rel}의 앵커를 읽지 못했습니다: {err}"))?
        {
            lanes.insert(rel, head);
        }
    }
    Ok(SignoffBindings { evidence, lanes })
}

fn json_str(text: &str) -> String {
    format!("\"{}\"", crate::util::json_escape(text))
}

pub(super) fn bindings_json(bindings: &SignoffBindings) -> (String, String) {
    let evidence = bindings
        .evidence
        .iter()
        .map(|(id, sha)| {
            format!(
                "{}:{}",
                json_str(id),
                sha.as_deref()
                    .map(json_str)
                    .unwrap_or_else(|| "null".to_string())
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    let lanes = bindings
        .lanes
        .iter()
        .map(|(rel, head)| {
            format!(
                "{}:{{\"entries\":{},\"last_entry_sha256\":{}}}",
                json_str(rel),
                head.entries,
                json_str(&head.last_entry_sha256)
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    (format!("{{{evidence}}}"), format!("{{{lanes}}}"))
}

/// The canonical v4 content a sign-off's `content_sha256` covers:
/// `{"schema":4,"annotations_sha256":"<v3 digest>","evidence":{…},"lanes":{…}}`
/// with ids and lanes in byte order — the same inputs always give the same
/// bytes.
pub fn signoff_v4_content_json(annotations_sha256: &str, bindings: &SignoffBindings) -> String {
    let (evidence, lanes) = bindings_json(bindings);
    format!(
        "{{\"schema\":{SIGNOFF_SCHEMA_V4},\"annotations_sha256\":{},\"evidence\":{evidence},\"lanes\":{lanes}}}",
        json_str(annotations_sha256)
    )
}

/// A finalize sign-off record (`review/signoff.json`), as written and as
/// recorded in the sign-off audit lane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signoff {
    pub schema_version: u64,
    pub examiner: String,
    pub signed_unix: i64,
    pub content_sha256: Option<String>,
    /// The record's exact bytes (newline-terminated JSON object).
    pub text: String,
}

impl Signoff {
    /// Parses a record (any schema). `None` without an examiner.
    pub fn parse(text: &str) -> Option<Self> {
        let value: serde_json::Value = serde_json::from_str(text).ok()?;
        let (examiner, signed_unix) = parse_signoff(text)?;
        Some(Self {
            schema_version: value
                .get("schema_version")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            examiner,
            signed_unix,
            content_sha256: value
                .get("content_sha256")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            text: text.to_string(),
        })
    }

    /// Builds a schema-v4 record for the case's current marks, tags,
    /// evidence hashes and lane heads. Deterministic: the same case state,
    /// examiner and time give the same bytes. A mark/tag read failure is
    /// an error (finding 8: never sign an empty list by accident).
    pub fn build_v4(
        case_dir: &std::path::Path,
        examiner: &str,
        signed_unix: i64,
    ) -> Result<Self, String> {
        let marks = crate::case_db::load_review_marks(case_dir)
            .map_err(|err| format!("판독 마크를 읽지 못했습니다: {err}"))?;
        let tags = crate::case_db::load_review_tags(case_dir)
            .map_err(|err| format!("판독 태그를 읽지 못했습니다: {err}"))?;
        let annotations_sha256 = signoff_content_sha256(
            &crate::cli::handlers::signoff_content_json_from(&marks, &tags),
        );
        let mut ids: std::collections::BTreeSet<&str> =
            marks.iter().map(|mark| mark.record_id.as_str()).collect();
        ids.extend(
            tags.iter()
                .filter(|entry| !entry.tags.is_empty())
                .map(|entry| entry.id.as_str()),
        );
        let bindings = signoff_bindings(case_dir, ids)?;
        let content_sha256 =
            signoff_content_sha256(&signoff_v4_content_json(&annotations_sha256, &bindings));
        let (evidence, lanes) = bindings_json(&bindings);
        // R7-I7: the sign-off lane's entry count now — this record's own
        // entry will be the next one (checked by `signoff_audit_record`).
        let signoff_log_entries = crate::audit::lane_head(&case_dir.join(SIGNOFF_LOG_REL_PATH))
            .map_err(|err| format!("서명 감사 레인을 읽지 못했습니다: {err}"))?
            .map_or(0, |head| head.entries);
        let text = format!(
            "{{\"schema_version\":{SIGNOFF_SCHEMA_V4},\"examiner\":{},\"signed_unix\":{signed_unix},\"content\":\"review marks (status, note, IN-OUT range), tags, the SHA-256 of each annotated record's target file, and the head of every audit lane\",\"annotations_sha256\":{},\"evidence\":{evidence},\"lanes\":{lanes},\"content_sha256\":{},\"signoff_log_entries\":{signoff_log_entries},\"note\":\"examiner name recorded as typed at finalize; not an authenticated identity\"}}\n",
            json_str(examiner),
            json_str(&annotations_sha256),
            json_str(&content_sha256),
        );
        Ok(Self {
            schema_version: SIGNOFF_SCHEMA_V4,
            examiner: examiner.to_string(),
            signed_unix,
            content_sha256: Some(content_sha256),
            text,
        })
    }

    /// SHA-256 of the record's bytes — the identity the report marker and
    /// the sign-off audit entry name.
    pub fn record_sha256(&self) -> String {
        crate::sha256::digest_bytes(self.text.as_bytes())
    }
}

/// D13 (contract §8, called by finalize — B18): appends the sign-off to the
/// chained audit lane [`SIGNOFF_LOG_REL_PATH`] (HMAC-keyed when an audit
/// key is configured), naming the record by the SHA-256 of its bytes. A
/// failure is an error: a sign-off that is not in the chain must not be
/// presented as recorded.
pub fn record_signoff_audit(case_dir: &std::path::Path, signoff: &Signoff) -> Result<(), String> {
    crate::audit::append_chained_jsonl(
        &case_dir.join(SIGNOFF_LOG_REL_PATH),
        &signoff_audit_body(signoff),
    )
    .map_err(|err| format!("최종화 서명을 감사 체인에 기록하지 못했습니다: {err}"))
}

/// The sign-off lane entry body [`record_signoff_audit`] appends.
pub(super) fn signoff_audit_body(signoff: &Signoff) -> String {
    format!(
        "{{\"schema_version\":1,\"event\":\"signoff\",\"signed_unix\":{},\"examiner\":{},\"signoff_schema_version\":{},\"content_sha256\":{},\"signoff_record_sha256\":{}}}",
        signoff.signed_unix,
        json_str(&signoff.examiner),
        signoff.schema_version,
        signoff
            .content_sha256
            .as_deref()
            .map(json_str)
            .unwrap_or_else(|| "null".to_string()),
        json_str(&signoff.record_sha256()),
    )
}

/// R5-P1: what the sign-off audit lane says about one sign-off record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignoffAuditRecord {
    /// The lane verifies and holds an entry naming exactly this record
    /// (record SHA-256 and `content_sha256`) as its LATEST sign-off (R6-I7),
    /// authenticated by HMAC when an audit key is configured. `integrity`
    /// is the lane's grade label. R6-I6: `authenticated` is false when the
    /// entry's HMAC was not checked here (no key on this PC, or no HMAC in
    /// a keyless case) — then the match proves self-consistency only.
    Verified {
        integrity: &'static str,
        authenticated: bool,
        /// R7-I5: the entry IS HMAC-signed (under this key id) but this PC
        /// holds no audit key to check it — the remedy is checking it on a
        /// PC that holds that key, not re-finalizing.
        unchecked_key_id: Option<String>,
    },
    /// Nothing to check against (no sign-off lane, or a package that does
    /// not carry it, or a keyed check that cannot be made): the record
    /// cannot be confirmed — never presented as current.
    NotVerifiable(String),
    /// The lane contradicts the record: its chain does not verify, or it
    /// records sign-offs but none naming this record (a swapped or
    /// re-computed record), or the entry for it names another content
    /// digest.
    Contradicted(String),
}

impl SignoffAuditRecord {
    /// The one line the report banner and `verify-package` show.
    pub fn note(&self) -> String {
        match self {
            Self::Verified {
                integrity,
                authenticated: true,
                ..
            } => {
                format!("서명 기록이 감사 체인(signoff-log, {integrity})에 있음 — HMAC으로 인증됨")
            }
            Self::Verified {
                integrity,
                authenticated: false,
                unchecked_key_id: Some(key_id),
            } => {
                // R19 I3: a forgeable id is quoted only when quotable.
                let phrase = crate::audit::key_id_phrase(key_id);
                format!(
                    "서명 기록이 감사 체인(signoff-log, {integrity})에 있음 — {SELF_CONSISTENT_ONLY} 이 항목은 감사 {phrase}로 HMAC 서명되어 있으나 이 PC에는 감사 키가 없습니다 — {phrase}를 가진 PC에서 확인하십시오"
                )
            }
            Self::Verified {
                integrity,
                authenticated: false,
                unchecked_key_id: None,
            } => format!(
                "서명 기록이 감사 체인(signoff-log, {integrity})에 있음 — {SELF_CONSISTENT_ONLY} {REFINALIZE_TO_AUTHENTICATE}"
            ),
            Self::NotVerifiable(why) => format!("서명 확인 불가 — {why}"),
            Self::Contradicted(why) => format!("서명 기록 불일치 — {why}"),
        }
    }
}

/// R6-I6: what a match in a keyless (or key-less-here) sign-off lane
/// proves — anyone with the case folder can recompute such an entry.
pub const SELF_CONSISTENT_ONLY: &str = "자기 일관성만 확인(인증 아님): 감사 키 HMAC으로 확인되지 않은 항목이라 케이스 폴더를 가진 누구나 다시 계산할 수 있습니다.";

/// R7-I5: the remedy for a keyless sign-off — only when the entry carries
/// no HMAC at all. An HMAC-signed entry on a PC without the key is checked
/// on the key's PC instead (see [`SignoffAuditRecord::note`]).
pub const REFINALIZE_TO_AUTHENTICATE: &str = "인증하려면 감사 키를 설정한 뒤 다시 최종화하십시오";

/// R6-I8: the remedy for a sign-off finalized without a key in a case
/// that is now keyed.
pub const REFINALIZE_WITH_KEY: &str = "키 없이 최종화한 뒤 감사 키를 설정했다면, 키 설정 후 다시 최종화해야 서명을 확인할 수 있습니다";

/// R5-P1: checks `signoff_text` against the sign-off audit lane under
/// `root`. `lane_listed` is `false` when a package does not carry the lane.
pub fn signoff_audit_record(
    root: &std::path::Path,
    signoff_text: &str,
    lane_listed: bool,
) -> SignoffAuditRecord {
    let keys = match crate::audit_key::verification_keys() {
        Ok(keys) => keys,
        Err(err) => {
            return SignoffAuditRecord::NotVerifiable(format!(
                "감사 키를 읽지 못해 서명 감사 기록을 확인할 수 없습니다: {err}"
            ));
        }
    };
    signoff_audit_record_with_keys(root, signoff_text, lane_listed, &keys)
}

/// [`signoff_audit_record`] with an explicit verification key set.
pub fn signoff_audit_record_with_keys(
    root: &std::path::Path,
    signoff_text: &str,
    lane_listed: bool,
    keys: &[crate::audit_key::AuditKey],
) -> SignoffAuditRecord {
    let path = root.join(SIGNOFF_LOG_REL_PATH);
    if !lane_listed {
        return SignoffAuditRecord::NotVerifiable(
            "패키지에 서명 감사 레인(signoff-log)이 없어 이 서명이 기록된 것인지 확인할 수 없습니다"
                .to_string(),
        );
    }
    // R9 P3: the lane's rows through the one lane reader.
    let lane = match crate::audit::read_lane_rows_with_keys(&path, keys) {
        Ok(lane) if !lane.present => {
            return SignoffAuditRecord::NotVerifiable(
                "감사 체인(signoff-log)에 서명 기록이 없습니다 — 이 서명이 최종화로 기록된 것인지 확인할 수 없습니다"
                    .to_string(),
            );
        }
        Ok(lane) => lane,
        Err(err) => {
            return SignoffAuditRecord::NotVerifiable(format!(
                "서명 감사 레인을 읽지 못했습니다: {err}"
            ));
        }
    };
    if let Some(err) = &lane.failure {
        return SignoffAuditRecord::Contradicted(format!("서명 감사 레인 검증 실패: {err}"));
    }
    let Some(verification) = lane.verification.as_ref() else {
        return SignoffAuditRecord::NotVerifiable(
            "서명 감사 레인을 확인하지 못했습니다".to_string(),
        );
    };
    let record = crate::sha256::digest_bytes(signoff_text.as_bytes());
    let parsed = Signoff::parse(signoff_text);
    let schema = parsed.as_ref().map_or(0, |signoff| signoff.schema_version);
    if schema > SIGNOFF_SCHEMA_V4 {
        // R7-I2: a schema this build never writes is never confirmed.
        return SignoffAuditRecord::NotVerifiable(format!(
            "지원하지 않는 서명 형식(schema_version {schema})이라 감사 체인으로 확인할 수 없습니다"
        ));
    }
    // R7-I7: how many entries the sign-off lane held when this record was
    // signed (v4 records written from R7 on).
    let signed_lane_entries = serde_json::from_str::<serde_json::Value>(signoff_text)
        .ok()
        .and_then(|value| value.get("signoff_log_entries").and_then(|v| v.as_u64()));
    let content = parsed.and_then(|signoff| signoff.content_sha256);
    // R8-I9: sign-off entries of finalize attempts that FAILED after
    // recording (a trusted `signoff-abandoned` entry names them) are shown,
    // never counted as newer sign-offs.
    let abandoned = abandoned_signoff_records(&lane.rows);
    let mut signoff_entries = 0usize;
    let mut abandoned_entries = 0usize;
    // Line index of the LAST entry naming this record, and the live
    // sign-off entries recorded after it.
    let mut matching: Option<usize> = None;
    let mut later_signoffs = 0usize;
    // R8-I9: line index of the first live sign-off entry at or after the
    // position the record names (other events — rotation markers,
    // abandonment notes — are ignored for the position check).
    let mut first_signoff_from_expected: Option<usize> = None;
    // Row indices are the verifier's (`LaneRow::index`).
    for row in &lane.rows {
        let (index, value) = (row.index, &row.value);
        if value.get("event").and_then(|v| v.as_str()) != Some("signoff") {
            continue;
        }
        let entry_record = value.get("signoff_record_sha256").and_then(|v| v.as_str());
        // R10-I12 (P8): only an entry usable here can CONTRADICT the
        // record (content mismatch = "changed"). An unusable entry naming
        // this record with other content (e.g. an unkeyed line someone
        // appended where keys are held) is not this record's entry — it
        // counts as another sign-off entry ("not the latest": NOT
        // VERIFIED), never as a refutation.
        let entry_content = value.get("content_sha256").and_then(|v| v.as_str());
        let is_this = entry_record == Some(record.as_str())
            && (row.trust.is_usable() || entry_content == content.as_deref());
        if !is_this && entry_record.is_some_and(|sha| abandoned.contains(sha)) {
            abandoned_entries += 1;
            continue;
        }
        signoff_entries += 1;
        if signed_lane_entries.is_some_and(|expected| index as u64 >= expected) {
            first_signoff_from_expected.get_or_insert(index);
        }
        if is_this {
            if entry_content != content.as_deref() {
                return SignoffAuditRecord::Contradicted(format!(
                    "감사 체인의 이 서명 항목은 다른 결합 내용(content_sha256 {})을 기록합니다",
                    entry_content.unwrap_or("null")
                ));
            }
            matching = Some(index);
            later_signoffs = 0;
        } else if matching.is_some() {
            later_signoffs += 1;
        }
    }
    let abandoned_note = if abandoned_entries > 0 {
        format!(
            " (완료되지 않은 최종화 시도의 서명 항목 {abandoned_entries}건은 표시만 하고 판정에 쓰지 않음)"
        )
    } else {
        String::new()
    };
    let Some(index) = matching else {
        return if signoff_entries == 0 {
            SignoffAuditRecord::NotVerifiable(format!(
                "감사 체인(signoff-log)에 서명 항목이 없습니다 — 이 서명이 최종화로 기록된 것인지 확인할 수 없습니다{abandoned_note}"
            ))
        } else if schema < SIGNOFF_SCHEMA_V4 {
            // R6-I5: only a v4 finalize records its sign-off in this lane.
            // An older record is never in it — the lane's entries are later
            // finalize attempts (e.g. one that failed after recording), not
            // evidence against this record.
            SignoffAuditRecord::NotVerifiable(format!(
                "이전 형식(v{schema}) 서명 기록은 감사 체인(signoff-log)에 기록되지 않는 형식이라 확인할 수 없습니다 (체인의 서명 {signoff_entries}건은 이후의 최종화 시도){abandoned_note}"
            ))
        } else {
            SignoffAuditRecord::Contradicted(format!(
                "감사 체인(signoff-log)에는 서명 {signoff_entries}건이 기록되어 있으나 이 서명 기록(sha256 {record})은 없습니다 — 서명 기록이 교체되었거나 다시 계산되었습니다"
            ))
        };
    };
    // R9-I6: a record a trusted `signoff-abandoned` entry names belongs to a
    // finalize that FAILED after recording it. Restoring that record (e.g.
    // from a leftover pending file) must never make it Current.
    if abandoned.contains(&record) {
        return SignoffAuditRecord::NotVerifiable(
            "이 서명 기록은 완료되지 않은(포기된) 최종화 시도의 기록입니다 — 감사 체인의 포기 이벤트가 이 기록을 가리키므로 현재 서명으로 보지 않습니다 (다시 최종화하십시오)"
                .to_string(),
        );
    }
    // R6-I7: a genuine but OLDER sign-off restored over a newer one (or one
    // whose re-finalize never completed) is not the latest sign-off — when
    // the newer entries are still in the lane. R7-I7: removing them by
    // truncating the lane is NOT detected here (truncation of the lane's
    // own tail is a documented non-goal; see docs/audit-hmac-design.md).
    if later_signoffs > 0 {
        return SignoffAuditRecord::NotVerifiable(format!(
            "더 최신 서명 존재 — 이 기록은 최신이 아님: 감사 체인(signoff-log)에 이 서명 뒤로 서명 {later_signoffs}건이 더 기록되어 있습니다 (이전 서명 기록으로 되돌려졌거나, 이후 최종화가 완료되지 않음 — 다시 최종화하십시오)"
        ));
    }
    // R13 I2 (P16): a `lane-repair` marker after this record's entry — the
    // repair cut a tail that may have held a newer sign-off or this
    // record's abandonment: whether it is the latest is UNKNOWN.
    if lane.repaired_after(index) {
        return SignoffAuditRecord::NotVerifiable(format!(
            "{SIGNOFF_REPAIRED_AFTER_NOTE} — 잘린 꼬리에 더 최신 서명이나 이 서명의 포기 기록이 있었을 수 있어 이 서명이 최신인지 알 수 없습니다 (다시 최종화하십시오)"
        ));
    }
    // R7-I7 / R8-I9: the record names how many entries the lane held when
    // it was signed; its own entry must be the FIRST sign-off entry at or
    // after that position. Other events appended in between (a rotation
    // marker, an abandonment note — a race with the finalize) do not move
    // it; an entry before that position, or another sign-off in between,
    // means the lane before it was cut or re-written.
    if let Some(expected) = signed_lane_entries
        && first_signoff_from_expected != Some(index)
    {
        return SignoffAuditRecord::Contradicted(format!(
            "서명 시 서명 감사 레인(signoff-log)에는 항목 {expected}개가 있었으나 이 서명의 항목은 {}번째에 있습니다(그 위치 이후 첫 서명 항목이 아님) — 레인이 잘렸거나 재작성됨",
            index + 1
        ));
    }
    // R8 P0/P1/P2: what the entry may be relied on for is decided by THIS
    // PC holding keys (`verification.requirement`), never by whether the
    // entry carries an HMAC.
    match verification.line_trust(index) {
        crate::audit::LineTrust::SelfConsistentOnly { key_id } => {
            return SignoffAuditRecord::Verified {
                integrity: if key_id.is_some() {
                    "HMAC 항목이나 이 PC에 키가 없어 구조만 확인"
                } else {
                    verification.integrity.label()
                },
                authenticated: false,
                unchecked_key_id: key_id,
            };
        }
        crate::audit::LineTrust::Authenticated => {}
        trust => {
            return SignoffAuditRecord::NotVerifiable(signoff_entry_not_authenticated(&trust));
        }
    }
    // R7-I3: this PC authenticated part of the lane and a later part is
    // signed under a key id it does not hold — a re-written tail (e.g. the
    // newer sign-offs removed) cannot be ruled out.
    if let Some(reason) = &verification.rewrite_not_excluded {
        return SignoffAuditRecord::NotVerifiable(format!("서명 감사 레인(signoff-log): {reason}"));
    }
    SignoffAuditRecord::Verified {
        integrity: verification.integrity.label(),
        authenticated: true,
        unchecked_key_id: None,
    }
}

/// R8: why a sign-off entry that is not authenticated on a PC holding
/// audit keys does not confirm the record (P0) — and, for another PC's key,
/// where to check it (P2: not a FAIL).
fn signoff_entry_not_authenticated(trust: &crate::audit::LineTrust) -> String {
    match trust {
        crate::audit::LineTrust::OtherPc { key_id } => format!(
            "이 서명의 감사 항목은 이 PC에서 인증 불가 — {} 보유 PC에서 확인하십시오 (다른 PC의 감사 키로 서명됨, 변조 판정 아님)",
            crate::audit::key_id_phrase(key_id)
        ),
        crate::audit::LineTrust::NotAuthenticated {
            retired_unproven: true,
        } => "이 서명의 감사 항목은 은퇴한 감사 키로만 서명되었고 그 뒤에 현재 키의 항목이 없어, 은퇴 전에 기록된 것인지 보일 수 없습니다 — 서명 확인 불가 (현재 키로 다시 최종화하십시오)"
            .to_string(),
        crate::audit::LineTrust::PreKey => format!(
            "이 서명의 감사 항목은 감사 키 도입 이전에 기록되어 {} — 이 PC에 감사 키가 있어 인증되지 않은 서명은 확인된 것으로 표시하지 않습니다. 다시 최종화하십시오",
            crate::audit::SELF_CONSISTENT_NOTE
        ),
        crate::audit::LineTrust::RewriteNotExcluded { .. }
        | crate::audit::LineTrust::LocationUnverified
        | crate::audit::LineTrust::ChainBroken => format!(
            "이 서명의 감사 항목은 확인할 수 없습니다 — {} {REFINALIZE_WITH_KEY}",
            trust.note()
        ),
        _ => format!(
            "감사 키가 설정되어 있으나 이 서명의 감사 항목에 HMAC 서명이 없습니다 — 키 없이 추가됐거나 HMAC이 제거된 항목일 수 있어 서명을 확인할 수 없습니다. {REFINALIZE_WITH_KEY}"
        ),
    }
}

/// R8-I9: the event a finalize that recorded its sign-off entry but then
/// FAILED (report or package) appends to the sign-off lane, naming the
/// record it abandons. That sign-off entry is then shown only — it neither
/// makes the previous sign-off "not the latest" nor caps an older record.
pub const SIGNOFF_ABANDONED_EVENT: &str = "signoff-abandoned";

/// R8-I9: appends the [`SIGNOFF_ABANDONED_EVENT`] entry for `signoff_text`
/// (HMAC-keyed when a key is configured). For the finalize flow to call
/// when the report or package fails after [`record_signoff_audit`].
pub fn record_signoff_abandoned(
    case_dir: &std::path::Path,
    signoff_text: &str,
    reason: &str,
) -> Result<(), String> {
    record_signoff_abandoned_sha(
        case_dir,
        &crate::sha256::digest_bytes(signoff_text.as_bytes()),
        reason,
    )
}

/// R13-S1: [`record_signoff_abandoned`] for a record known by its SHA-256
/// (the finalize journal no longer carries the record text).
pub fn record_signoff_abandoned_sha(
    case_dir: &std::path::Path,
    signoff_sha256: &str,
    reason: &str,
) -> Result<(), String> {
    crate::audit::append_chained_jsonl(
        &case_dir.join(SIGNOFF_LOG_REL_PATH),
        &serde_json::json!({
            "schema_version": 1,
            "event": SIGNOFF_ABANDONED_EVENT,
            "signoff_record_sha256": signoff_sha256,
            "reason": reason,
        })
        .to_string(),
    )
    .map_err(|err| format!("완료되지 않은 최종화를 감사 체인에 기록하지 못했습니다: {err}"))
}

/// R13 I2: the sign-off lane was repaired after this record's entry.
pub const SIGNOFF_REPAIRED_AFTER_NOTE: &str =
    "서명 감사 레인(signoff-log)이 이 서명 항목 뒤에서 수리됨(lane-repair)";

/// R13-S1 (P15): the sign-off lane entry a finalize appends BEFORE its
/// journal and its sign-off entry — what a later recovery may do for that
/// finalize, keyed (HMAC) when an audit key is configured. The journal on
/// disk is only a pointer to it: a recovery acts only on a journal that
/// matches the lane's LATEST trusted begin entry with no
/// [`FINALIZE_COMPLETE_EVENT`] / [`FINALIZE_RESOLVED_EVENT`] after it.
pub const FINALIZE_BEGIN_EVENT: &str = "finalize-begin";
/// R13-S3 (P15): appended once a finalize completed (package published,
/// sign-off promoted) — before its journal is removed, so a journal whose
/// removal failed is only deleted by the next recovery.
pub const FINALIZE_COMPLETE_EVENT: &str = "finalize-complete";
/// R13 (P15): appended when an unfinished finalize was cleaned up (its
/// failure path or a recovery left nothing unresolved, or an examiner
/// dismissed its journal) — the begin entry is closed.
pub const FINALIZE_RESOLVED_EVENT: &str = "finalize-resolved";

/// R13-S1/S2/S4 (P15/P17): the fields of a [`FINALIZE_BEGIN_EVENT`] entry.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FinalizeBegin {
    /// Random id naming this finalize in the journal and the lane.
    pub finalize_id: String,
    /// SHA-256 of the pending sign-off record bytes.
    pub signoff_record_sha256: String,
    /// SHA-256 of what `review/signoff.json` held before (`None`: nothing)
    /// — a recovery writes back only bytes that hash to it.
    pub previous_signoff_sha256: Option<String>,
    /// The ONE `reports/` package name this finalize's package-case may
    /// publish (`package-case --package-name`); a recovery marks only it.
    pub package_name: String,
    /// [`crate::util::host_id`] of the PC that ran it (P17).
    pub host_id: String,
    pub pid: u32,
    /// The writer process's start time (unix ms) and executable name.
    pub writer_started_ms: Option<u64>,
    pub writer_image: Option<String>,
    pub started_unix: u64,
}

impl FinalizeBegin {
    fn body(&self) -> String {
        serde_json::json!({
            "schema_version": 1,
            "event": FINALIZE_BEGIN_EVENT,
            "finalize_id": self.finalize_id,
            "signoff_record_sha256": self.signoff_record_sha256,
            "previous_signoff_sha256": self.previous_signoff_sha256,
            "package_name": self.package_name,
            "host_id": self.host_id,
            "pid": self.pid,
            "writer_started_ms": self.writer_started_ms,
            "writer_image": self.writer_image,
            "started_unix": self.started_unix,
        })
        .to_string()
    }

    fn from_value(value: &serde_json::Value) -> Option<Self> {
        let text = |key: &str| value.get(key).and_then(|v| v.as_str()).map(str::to_string);
        Some(Self {
            finalize_id: text("finalize_id")?,
            signoff_record_sha256: text("signoff_record_sha256")?,
            previous_signoff_sha256: text("previous_signoff_sha256"),
            package_name: text("package_name")?,
            host_id: text("host_id")?,
            pid: value.get("pid").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
            writer_started_ms: value.get("writer_started_ms").and_then(|v| v.as_u64()),
            writer_image: text("writer_image"),
            started_unix: value
                .get("started_unix")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
        })
    }
}

/// R13 (P15): appends `begin` to the sign-off lane. A failure refuses the
/// finalize (nothing durable has happened yet).
pub fn record_finalize_begin(
    case_dir: &std::path::Path,
    begin: &FinalizeBegin,
) -> Result<(), String> {
    crate::audit::append_chained_jsonl(&case_dir.join(SIGNOFF_LOG_REL_PATH), &begin.body())
        .map_err(|err| format!("최종화 시작을 감사 체인에 기록하지 못했습니다: {err}"))
}

/// R13-S3 (P15): appends the [`FINALIZE_COMPLETE_EVENT`] of `finalize_id`.
pub fn record_finalize_complete(
    case_dir: &std::path::Path,
    finalize_id: &str,
    signoff_sha256: &str,
    package_name: &str,
    manifest_sha256: Option<&str>,
) -> Result<(), String> {
    crate::audit::append_chained_jsonl(
        &case_dir.join(SIGNOFF_LOG_REL_PATH),
        &serde_json::json!({
            "schema_version": 1,
            "event": FINALIZE_COMPLETE_EVENT,
            "finalize_id": finalize_id,
            "signoff_record_sha256": signoff_sha256,
            "package_name": package_name,
            "package_manifest_sha256": manifest_sha256,
        })
        .to_string(),
    )
    .map_err(|err| format!("최종화 완료를 감사 체인에 기록하지 못했습니다: {err}"))
}

/// R13 (P15): appends the [`FINALIZE_RESOLVED_EVENT`] of `finalize_id`
/// (`outcome`: `failed`, `recovered`, `dismissed`, `refused`).
pub fn record_finalize_resolved(
    case_dir: &std::path::Path,
    finalize_id: &str,
    signoff_sha256: Option<&str>,
    outcome: &str,
) -> Result<(), String> {
    crate::audit::append_chained_jsonl(
        &case_dir.join(SIGNOFF_LOG_REL_PATH),
        &serde_json::json!({
            "schema_version": 1,
            "event": FINALIZE_RESOLVED_EVENT,
            "finalize_id": finalize_id,
            "signoff_record_sha256": signoff_sha256,
            "outcome": outcome,
        })
        .to_string(),
    )
    .map_err(|err| format!("최종화 정리를 감사 체인에 기록하지 못했습니다: {err}"))
}

/// R13 (P15): what the sign-off lane says about the finalize `finalize_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FinalizeLanePairing {
    /// The lane's latest trusted begin entry is this finalize's and nothing
    /// closes it: an interrupted finalize a recovery may clean up, with
    /// exactly what that entry records.
    Open(FinalizeBegin),
    /// A trusted complete entry names it: the finalize completed.
    Completed { manifest_sha256: Option<String> },
    /// A trusted resolved entry names it: already cleaned up.
    Resolved { outcome: String },
    /// No trusted begin entry pairs with it (none, not the latest, not
    /// authenticated where keys are held, the lane does not verify, keys
    /// unreadable) — why. Nothing may be changed on its account.
    Unpaired(String),
}

/// R13 (P15): [`FinalizeLanePairing`] of `finalize_id` under this PC's
/// verification keys. Trusted = authenticated here, or self-consistent
/// only on a PC that holds no audit key (P1 — anyone with the folder can
/// write such entries there, as any other keyless record).
pub fn finalize_lane_pairing(case_dir: &std::path::Path, finalize_id: &str) -> FinalizeLanePairing {
    let keys = match crate::audit_key::verification_keys() {
        Ok(keys) => keys,
        Err(err) => return FinalizeLanePairing::Unpaired(err),
    };
    let lane =
        match crate::audit::read_lane_rows_with_keys(&case_dir.join(SIGNOFF_LOG_REL_PATH), &keys) {
            Ok(lane) if !lane.present => {
                return FinalizeLanePairing::Unpaired(
                    "서명 감사 레인(signoff-log)이 없습니다".to_string(),
                );
            }
            Ok(lane) => lane,
            Err(err) => {
                return FinalizeLanePairing::Unpaired(format!(
                    "서명 감사 레인을 읽지 못했습니다: {err}"
                ));
            }
        };
    // R14 (P19): an entry before a chain break is not usable either.
    let trusted = |row: &crate::audit::LaneRow| {
        row.lane_broken_at.is_none()
            && matches!(
                row.trust,
                crate::audit::LineTrust::Authenticated
                    | crate::audit::LineTrust::SelfConsistentOnly { .. }
            )
    };
    let event = |row: &crate::audit::LaneRow| {
        row.value
            .get("event")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string()
    };
    let names_it = |row: &crate::audit::LaneRow| {
        row.value.get("finalize_id").and_then(|v| v.as_str()) == Some(finalize_id)
    };
    for row in lane.rows.iter().rev().filter(|row| trusted(row)) {
        match event(row).as_str() {
            FINALIZE_COMPLETE_EVENT if names_it(row) => {
                return FinalizeLanePairing::Completed {
                    manifest_sha256: row
                        .value
                        .get("package_manifest_sha256")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                };
            }
            FINALIZE_RESOLVED_EVENT if names_it(row) => {
                return FinalizeLanePairing::Resolved {
                    outcome: row
                        .value
                        .get("outcome")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string(),
                };
            }
            _ => {}
        }
    }
    let latest_begin = lane
        .rows
        .iter()
        .rev()
        .filter(|row| trusted(row) && event(row) == FINALIZE_BEGIN_EVENT)
        .find_map(|row| FinalizeBegin::from_value(&row.value).map(|begin| (row.index, begin)));
    let named = |only_trusted: bool| {
        lane.rows.iter().any(|row| {
            event(row) == FINALIZE_BEGIN_EVENT && names_it(row) && (!only_trusted || trusted(row))
        })
    };
    match latest_begin {
        // R14 (P19): what follows the begin entry must be known — an entry
        // this PC cannot vouch for (stripped HMAC, another key, a torn or
        // edited line) may be the cut-off complete / resolved entry, and
        // so may whatever a lane-repair removed after it.
        Some((index, begin)) if begin.finalize_id == finalize_id => {
            if lane.repaired_after(index) {
                FinalizeLanePairing::Unpaired(
                    "서명 감사 레인이 이 최종화의 시작 기록 뒤에서 수리되어(lane-repair) 완료 여부를 알 수 없습니다"
                        .to_string(),
                )
            } else if lane.rows[index + 1..].iter().any(|row| !trusted(row)) {
                FinalizeLanePairing::Unpaired(
                    "서명 감사 레인의 이 최종화 시작 기록 뒤에 이 PC에서 확인할 수 없는 항목이 있어 완료 여부를 알 수 없습니다"
                        .to_string(),
                )
            } else {
                FinalizeLanePairing::Open(begin)
            }
        }
        Some(_) if named(true) => FinalizeLanePairing::Unpaired(
            "이 최종화의 시작 기록 뒤에 다른 최종화가 시작되었습니다 (가장 최근 최종화가 아님)"
                .to_string(),
        ),
        _ if named(false) => FinalizeLanePairing::Unpaired(format!(
            "서명 감사 레인의 시작 기록이 이 PC에서 인증되지 않습니다{}",
            lane.failure
                .as_deref()
                .map(|err| format!(" (레인 검증 실패: {err})"))
                .unwrap_or_default()
        )),
        _ => FinalizeLanePairing::Unpaired(
            "서명 감사 레인(signoff-log)에 이 최종화의 시작 기록이 없습니다".to_string(),
        ),
    }
}

/// R14-S8: the lane holds a begin entry (ANY trust — another PC's keyed
/// entries do not authenticate here) of `finalize_id` naming
/// `package_name`, and no complete / resolved entry (any trust) of it.
/// Only for marking another PC's unfinished package beside it.
pub fn finalize_lane_mentions(
    case_dir: &std::path::Path,
    finalize_id: &str,
    package_name: &str,
) -> bool {
    // Every row counts whatever its trust (an empty key set: no key work).
    let Ok(lane) =
        crate::audit::read_lane_rows_with_keys(&case_dir.join(SIGNOFF_LOG_REL_PATH), &[])
    else {
        return false;
    };
    let mut begun = false;
    for value in lane.rows.iter().map(|row| &row.value) {
        if value.get("finalize_id").and_then(|v| v.as_str()) != Some(finalize_id) {
            continue;
        }
        match value.get("event").and_then(|v| v.as_str()) {
            Some(FINALIZE_BEGIN_EVENT) => {
                begun |= value.get("package_name").and_then(|v| v.as_str()) == Some(package_name);
            }
            Some(FINALIZE_COMPLETE_EVENT) | Some(FINALIZE_RESOLVED_EVENT) => return false,
            _ => {}
        }
    }
    begun
}

/// R12-S2/S6: where the sign-off record `signoff_text` stands in the
/// sign-off lane under `case_dir`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SignoffLaneState {
    /// The lane holds a `signoff` entry naming this record (any trust).
    pub recorded: bool,
    /// A trusted [`SIGNOFF_ABANDONED_EVENT`] entry names this record.
    pub abandoned: bool,
    /// R13 I2 (P16): a usable `lane-repair` marker follows this record's
    /// last `signoff` entry ([`crate::audit::LaneRows::repaired_after`]):
    /// the cut tail may have held its abandonment — `abandoned: false` is
    /// then UNKNOWN, not "not abandoned" (check before acting on it).
    pub repaired_after: bool,
}

/// R12-S2/S6: [`SignoffLaneState`] of `signoff_text` with this PC's
/// verification keys. A finalize journal's recovery uses it to abandon a
/// recorded sign-off once (never twice), and a finalize to tell whether
/// the "previous" sign-off it would restore was itself abandoned.
pub fn signoff_lane_state(
    case_dir: &std::path::Path,
    signoff_text: &str,
) -> Result<SignoffLaneState, String> {
    signoff_lane_state_sha(
        case_dir,
        &crate::sha256::digest_bytes(signoff_text.as_bytes()),
    )
}

/// R13-S1: [`signoff_lane_state`] for a record known by its SHA-256.
pub fn signoff_lane_state_sha(
    case_dir: &std::path::Path,
    sha: &str,
) -> Result<SignoffLaneState, String> {
    let keys = crate::audit_key::verification_keys()?;
    let lane = crate::audit::read_lane_rows_with_keys(&case_dir.join(SIGNOFF_LOG_REL_PATH), &keys)?;
    if !lane.present {
        return Ok(SignoffLaneState::default());
    }
    let sha = sha.to_string();
    let entry_at = lane.rows.iter().rposition(|row| {
        row.value.get("event").and_then(|v| v.as_str()) == Some("signoff")
            && row
                .value
                .get("signoff_record_sha256")
                .and_then(|v| v.as_str())
                == Some(sha.as_str())
    });
    Ok(SignoffLaneState {
        recorded: entry_at.is_some(),
        abandoned: abandoned_signoff_records(&lane.rows).contains(&sha),
        repaired_after: entry_at.is_some_and(|at| lane.repaired_after(at)),
    })
}

/// R8-I9: the record SHA-256s trusted `signoff-abandoned` entries name.
/// P0: with audit keys on this PC only an AUTHENTICATED entry counts (an
/// unauthenticated one would let anyone hide a newer sign-off); without
/// keys everything is self-consistency only anyway (P1).
fn abandoned_signoff_records(rows: &[crate::audit::LaneRow]) -> std::collections::BTreeSet<String> {
    rows.iter()
        .filter_map(|row| {
            let value = &row.value;
            let trusted = matches!(
                row.trust,
                crate::audit::LineTrust::Authenticated
                    | crate::audit::LineTrust::SelfConsistentOnly { .. }
            );
            (value.get("event").and_then(|v| v.as_str()) == Some(SIGNOFF_ABANDONED_EVENT)
                && trusted)
                .then(|| {
                    value
                        .get("signoff_record_sha256")?
                        .as_str()
                        .map(str::to_string)
                })
                .flatten()
        })
        .collect()
}

/// Whether the sign-off record `signoff_text` is in the sign-off audit
/// lane under `root`: one line for the report banner / verify-package.
/// R5-P1: `true` only for a verified entry naming exactly this record.
pub fn signoff_audit_status(root: &std::path::Path, signoff_text: &str) -> (bool, String) {
    let record = signoff_audit_record(root, signoff_text, true);
    (
        matches!(record, SignoffAuditRecord::Verified { .. }),
        record.note(),
    )
}

/// R5-P2: a signed target file hashed again for this check, or why it
/// could not be (missing, locked, read error) — the latter is "not
/// verified", never "changed".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveHash {
    Hashed(String),
    Unavailable(String),
}

/// R5-P2: the file each annotated record id names under `root`: indexed
/// videos (lossless path, R5-P3), carve outputs, recovered inodes and
/// joined outputs (later log entries win). Unreadable logs contribute
/// nothing (the id then reads "not verified").
pub fn evidence_target_paths(
    root: &std::path::Path,
) -> std::collections::BTreeMap<String, std::path::PathBuf> {
    // `db/videos.jsonl` is the index (not a chained lane); every other
    // source is a lane read through `audit::read_lane_rows` — R9 P3/I3: a
    // path re-hashed for a sign-off check comes only from the last entry
    // usable here, never from one this PC cannot authenticate (then the
    // id has no target here: "확인 불가").
    let rows = |rel: &str| -> Vec<serde_json::Value> {
        crate::audit::read_lane_rows(&root.join(rel))
            .map(|lane| lane.usable_values())
            .unwrap_or_default()
    };
    let mut out = std::collections::BTreeMap::new();
    for row in index_rows(root).unwrap_or_default() {
        if let (Some(id), Some(path)) = (field(&row, "id"), crate::model::record_os_path(&row)) {
            out.insert(id, path);
        }
    }
    for row in rows("artifacts/carved/carve-log.jsonl") {
        if let (Some(id), Some(path)) = (field(&row, "id"), field(&row, "output_path")) {
            out.insert(id, crate::util::resolve_case_artifact_path(root, &path));
        }
    }
    for row in rows("evidence/logs/tsk-audit.jsonl") {
        if field(&row, "event").as_deref() != Some("recover-inode") {
            continue;
        }
        if let Some(path) = field(&row, "output_path") {
            out.insert(
                crate::tsk::recovered_record_id(&row),
                crate::util::resolve_case_artifact_path(root, &path),
            );
        }
    }
    for row in rows("artifacts/joined/join-log.jsonl") {
        let row = crate::join::with_record_id(row);
        if let (Some(id), Some(path)) = (field(&row, "record_id"), field(&row, "output_path")) {
            out.insert(id, crate::util::resolve_case_artifact_path(root, &path));
        }
    }
    out
}

/// R5-P2: hashes again every target file a sign-off record bound with a
/// recorded SHA-256 (ids with `null` were never bound). `reuse` holds hashes
/// this run already computed (finalize's rehash of the indexed originals)
/// and is used instead of reading those files twice.
pub fn rehash_signed_targets(
    root: &std::path::Path,
    signoff_text: &str,
    reuse: &std::collections::BTreeMap<String, LiveHash>,
) -> std::collections::BTreeMap<String, LiveHash> {
    let mut out = std::collections::BTreeMap::new();
    let Ok(value) = serde_json::from_str::<serde_json::Value>(signoff_text) else {
        return out;
    };
    let Some(evidence) = value.get("evidence").and_then(|v| v.as_object()) else {
        return out;
    };
    let targets = evidence_target_paths(root);
    for (id, sha) in evidence {
        if !sha.is_string() {
            continue;
        }
        if let Some(known) = reuse.get(id) {
            out.insert(id.clone(), known.clone());
            continue;
        }
        let live = match targets.get(id) {
            None => LiveHash::Unavailable("대상 파일 위치가 케이스 기록에 없음".to_string()),
            Some(path) => match crate::audit::digest_file(path) {
                Ok(sha) => LiveHash::Hashed(sha),
                Err(err) => LiveHash::Unavailable(err),
            },
        };
        out.insert(id.clone(), live);
    }
    out
}

/// Where a v4 sign-off is checked: the case itself, or a package whose
/// manifest lists the files it holds (a lane the package never contained
/// cannot be checked there and is reported as not verified, not changed).
pub enum SignoffScope<'a> {
    Case,
    Package(&'a dyn Fn(&str) -> bool),
}

/// The full currency check of a sign-off record (D13): what the report
/// banner and `verify-package` print.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignoffCheck {
    pub currency: SignoffCurrency,
    /// Every change found since the sign-off (empty when current).
    pub changes: Vec<String>,
    /// What could not be checked here (evidence without a recorded hash,
    /// lanes a package does not hold).
    pub not_verified: Vec<String>,
    /// R5-P2: how many signed target files were hashed again for this
    /// check (0 = the bindings were compared with the case's records only).
    pub rehashed: usize,
    /// R6-I6: the sign-off audit entry for this record was authenticated by
    /// HMAC here. `false` with a current record = self-consistency only.
    pub authenticated: bool,
}

/// R7-I2: `Some(description)` when the sign-off lane under `root` holds at
/// least one entry (or cannot be read — then it is assumed to), `None`
/// when it is absent or empty.
///
/// R8-I9: only LIVE sign-off entries count — the sign-off entry of a
/// finalize attempt a trusted `signoff-abandoned` entry names (it failed
/// after recording) no longer caps an older record, and neither do other
/// events (rotation markers). A lane that does not verify counts as having
/// entries.
fn signoff_lane_has_entries(
    root: &std::path::Path,
    keys: &[crate::audit_key::AuditKey],
) -> Option<String> {
    // R9 P3: through the one lane reader. Every sign-off entry counts here,
    // trusted or not — this only ever ADDS a restriction (caps an older
    // record); only a trusted abandonment note lifts one.
    let lane = match crate::audit::read_lane_rows_with_keys(&root.join(SIGNOFF_LOG_REL_PATH), keys)
    {
        Ok(lane) if !lane.present => return None,
        Ok(lane) => lane,
        Err(err) => return Some(format!("레인을 읽지 못함: {err}")),
    };
    if let Some(err) = &lane.failure {
        return Some(format!("레인 검증 실패: {err}"));
    }
    let abandoned = abandoned_signoff_records(&lane.rows);
    let live = lane
        .rows
        .iter()
        .map(|row| &row.value)
        .filter(|value| value.get("event").and_then(|v| v.as_str()) == Some("signoff"))
        .filter(|value| {
            !value
                .get("signoff_record_sha256")
                .and_then(|v| v.as_str())
                .is_some_and(|sha| abandoned.contains(sha))
        })
        .count();
    (live > 0).then(|| format!("서명 {live}건"))
}

/// Checks a sign-off record against the case/package at `root`: for a
/// schema-v4 record the marks (`digests.content`), every annotated
/// record's target SHA-256 and every anchored lane; older records keep
/// their [`signoff_currency`] meaning (legacy binding).
pub fn check_signoff(
    root: &std::path::Path,
    signoff_text: &str,
    digests: &SignoffDigests,
    scope: SignoffScope<'_>,
) -> SignoffCheck {
    check_signoff_with(root, signoff_text, digests, scope, None)
}

/// [`check_signoff`] plus R5-P2's live re-hash of the signed target files
/// (`live`, from [`rehash_signed_targets`]): a re-hash that differs from
/// the signed SHA-256 is a change; a file that could not be read is "not
/// verified".
///
/// R5-P1: a v4 record is `Current` only when, besides every binding
/// matching, the sign-off audit lane holds a verified entry naming exactly
/// this record ([`signoff_audit_record`]); without one it is `Unbound`
/// (not verifiable), and a lane that contradicts it is a change.
pub fn check_signoff_with(
    root: &std::path::Path,
    signoff_text: &str,
    digests: &SignoffDigests,
    scope: SignoffScope<'_>,
    live: Option<&std::collections::BTreeMap<String, LiveHash>>,
) -> SignoffCheck {
    // R7-I2: a record below v4 is never recorded in the sign-off lane, so
    // its legacy binding is all that can be compared — but once the lane
    // holds entries, this case was finalized as v4 and an older-schema
    // record is exactly what a forger would produce by re-labelling a v4
    // record (`schema_version` 3 + `content_sha256` = the marks digest) to
    // skip the lane. Such a record is at most Unbound (NOT VERIFIED).
    //
    // R8-I2 (P0): and on a PC holding audit keys an older-schema record is
    // NEVER current — whatever the case files say: deleting the sign-off
    // lane (R7 only capped it while the lane held entries) must not turn a
    // re-labelled record into "current". It is at most amber (Unbound, "no
    // authentication"); a key-source error is treated as keys held (fail
    // closed).
    let legacy = || {
        let schema = serde_json::from_str::<serde_json::Value>(signoff_text)
            .ok()
            .and_then(|value| value.get("schema_version").and_then(|v| v.as_u64()))
            .unwrap_or(0);
        let mut check = SignoffCheck {
            currency: signoff_currency(signoff_text, digests),
            changes: Vec::new(),
            not_verified: Vec::new(),
            rehashed: 0,
            authenticated: false,
        };
        if check.currency == SignoffCurrency::Changed {
            return check;
        }
        let keys = crate::audit_key::verification_keys();
        let keys_held = keys
            .as_ref()
            .map_or(true, |keys| crate::audit::trust_policy(keys).keys_held());
        if keys_held {
            check.currency = SignoffCurrency::Unbound;
            check.not_verified.push(format!(
                "이전 형식(v{schema}) 서명 기록은 감사 키로 인증되지 않습니다(레거시 바인딩, 인증 없음) — 이 PC에는 감사 키가 있어 인증되지 않은 서명을 현재 내용에 대한 서명으로 표시하지 않습니다. 감사 키가 있는 PC에서 다시 최종화하십시오"
            ));
        } else if let Some(entries) =
            signoff_lane_has_entries(root, keys.as_deref().unwrap_or_default())
        {
            check.currency = SignoffCurrency::Unbound;
            check.not_verified.push(format!(
                "이전 형식(v{schema}) 서명 기록이지만 서명 감사 레인(signoff-log)에 항목이 있습니다({entries}) — 이 케이스는 v4로 최종화된 적이 있어 이전 형식 기록은 감사 체인으로 확인할 수 없습니다(v4 기록을 이전 형식으로 바꾼 것일 수 있음). 다시 최종화하십시오"
            ));
        }
        check
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(signoff_text) else {
        return legacy();
    };
    match value.get("schema_version").and_then(|v| v.as_u64()) {
        Some(SIGNOFF_SCHEMA_V4) => {}
        // R7-I2: a schema this build never writes is rejected — never read
        // through the v4 marks-only shortcut of `signoff_currency`.
        Some(schema) if schema > SIGNOFF_SCHEMA_V4 => {
            return SignoffCheck {
                currency: SignoffCurrency::Unbound,
                changes: Vec::new(),
                not_verified: vec![format!(
                    "지원하지 않는 서명 형식(schema_version {schema}) — 이 버전이 쓰는 형식은 v{SIGNOFF_SCHEMA_V4}까지라 서명 기록을 확인할 수 없습니다 (기록이 바뀌었거나 더 새 버전에서 만든 기록)"
                )],
                rehashed: 0,
                authenticated: false,
            };
        }
        _ => return legacy(),
    }
    let mut changes = Vec::new();
    let mut not_verified = Vec::new();
    let text = |key: &str| value.get(key).and_then(|v| v.as_str()).map(str::to_string);
    let (Some(annotations), Some(content)) = (text("annotations_sha256"), text("content_sha256"))
    else {
        return SignoffCheck {
            currency: SignoffCurrency::Changed,
            changes: vec![
                "v4 서명 기록에 annotations_sha256/content_sha256이 없습니다 — 기록이 손상됨"
                    .to_string(),
            ],
            not_verified,
            rehashed: 0,
            authenticated: false,
        };
    };
    // Recorded bindings, parsed back from the record.
    let mut recorded = SignoffBindings::default();
    let mut malformed = false;
    match value.get("evidence").and_then(|v| v.as_object()) {
        Some(map) => {
            for (id, sha) in map {
                match sha {
                    serde_json::Value::Null => {
                        recorded.evidence.insert(id.clone(), None);
                    }
                    serde_json::Value::String(sha) => {
                        recorded.evidence.insert(id.clone(), Some(sha.clone()));
                    }
                    _ => malformed = true,
                }
            }
        }
        None => malformed = true,
    }
    match value.get("lanes").and_then(|v| v.as_object()) {
        Some(map) => {
            for (rel, head) in map {
                match (
                    head.get("entries").and_then(|v| v.as_u64()),
                    head.get("last_entry_sha256").and_then(|v| v.as_str()),
                ) {
                    (Some(entries), Some(last)) => {
                        recorded.lanes.insert(
                            rel.clone(),
                            crate::audit::LaneHead {
                                entries,
                                last_entry_sha256: last.to_string(),
                            },
                        );
                    }
                    _ => malformed = true,
                }
            }
        }
        None => malformed = true,
    }
    if malformed
        || signoff_content_sha256(&signoff_v4_content_json(&annotations, &recorded)) != content
    {
        changes.push(
            "서명 기록의 결합 내용(content_sha256)이 기록된 증거 해시·감사 앵커와 맞지 않습니다 — 서명 기록이 변경됨"
                .to_string(),
        );
    }
    if annotations != digests.content {
        changes.push("sign-off 이후 판독 마크·메모·IN-OUT 구간·태그가 변경됨".to_string());
    }
    // R5-P2: these compare the hash the CASE RECORDS for each target now
    // with the one signed — not the file's bytes (see `live` below).
    // R5-P5: a record without a hash, or a log that cannot be read, is
    // "not verified" — never "changed".
    match evidence_hashes(root) {
        Ok(current) => {
            let read_outs = crate::read_out::ReadOuts::load(root);
            for (id, sha) in &recorded.evidence {
                match (sha, current.get(id)) {
                    // The image need not be at hand to see that the case
                    // still records the comparison that was signed.
                    (Some(sha), None) if read_outs.was_confirmed(id, sha) => {}
                    (Some(sha), Some(now)) if now.eq_ignore_ascii_case(sha) => {}
                    (Some(sha), Some(now)) => changes.push(format!(
                        "{id}: 케이스 기록의 대상 파일 해시가 서명 후 바뀜 (서명 시 {sha}, 현재 기록 {now})"
                    )),
                    (Some(sha), None) => not_verified.push(format!(
                        "{id}: 서명 시 대상 파일 SHA-256 {sha}이 기록됐으나 현재 케이스 기록에서 해시를 찾을 수 없어 확인 불가"
                    )),
                    (None, _) => not_verified.push(format!(
                        "{id}: 서명 시 대상 파일 해시가 없어 파일 교체 여부를 확인할 수 없음"
                    )),
                }
            }
        }
        Err(err) => not_verified.push(format!(
            "케이스 기록의 대상 파일 해시를 읽지 못해 확인 불가: {err}"
        )),
    }
    let mut rehashed = 0usize;
    if let Some(live) = live {
        for (id, sha) in &recorded.evidence {
            let Some(sha) = sha else {
                continue;
            };
            match live.get(id) {
                Some(LiveHash::Hashed(now)) if now.eq_ignore_ascii_case(sha) => rehashed += 1,
                Some(LiveHash::Hashed(now)) => {
                    rehashed += 1;
                    changes.push(format!(
                        "{id}: 대상 파일을 다시 해시한 값이 서명 시 해시와 다름 (서명 시 {sha}, 재해시 {now}) — 서명 후 파일이 바뀜"
                    ));
                }
                Some(LiveHash::Unavailable(why)) => not_verified.push(format!(
                    "{id}: 대상 파일을 다시 해시하지 못해 파일 자체는 확인 불가 — {why}"
                )),
                None => not_verified.push(format!(
                    "{id}: 대상 파일을 다시 해시하지 않음 — 파일 자체는 확인 불가"
                )),
            }
        }
    }
    for (rel, head) in &recorded.lanes {
        if let SignoffScope::Package(listed) = &scope
            && !listed(rel)
        {
            not_verified.push(format!(
                "{rel}: 패키지에 포함되지 않은 감사 레인 — 앵커(항목 {}개) 확인 불가",
                head.entries
            ));
            continue;
        }
        match crate::audit::check_lane_anchor(&root.join(rel), head) {
            crate::audit::AnchorStatus::Intact => {}
            crate::audit::AnchorStatus::Missing => changes.push(format!(
                "{rel}: 서명 시 항목 {}개였던 감사 레인이 없어짐",
                head.entries
            )),
            crate::audit::AnchorStatus::Truncated { now } => changes.push(format!(
                "{rel}: 감사 레인 끝부분이 삭제됨 (서명 시 항목 {}개, 현재 {now}개)",
                head.entries
            )),
            crate::audit::AnchorStatus::Rewritten => changes.push(format!(
                "{rel}: 서명 시 {}번째 항목이 다른 항목으로 바뀜 — 레인이 재작성됨",
                head.entries
            )),
            // R5-P5: unreadable (locked, I/O error) is not verified.
            crate::audit::AnchorStatus::Unreadable(err) => not_verified.push(format!(
                "{rel}: 감사 레인을 읽지 못해 앵커 확인 불가 — {err}"
            )),
            // R10-I7/I8: the anchored entry is there, but the lane up to it
            // is not usable here — not "changed", not current either.
            crate::audit::AnchorStatus::NotAuthenticated(why) => not_verified.push(format!(
                "{rel}: 앵커 지점까지 이 PC에서 인증되지 않은 항목이 있어 앵커 확인 불가 — {why}"
            )),
        }
    }
    // R5-P1: the record must be the one the sign-off lane recorded.
    let lane_listed = match &scope {
        SignoffScope::Case => true,
        SignoffScope::Package(listed) => listed(SIGNOFF_LOG_REL_PATH),
    };
    let mut unrecorded = false;
    let mut authenticated = false;
    match signoff_audit_record(root, signoff_text, lane_listed) {
        SignoffAuditRecord::Verified {
            authenticated: auth,
            ..
        } => authenticated = auth,
        SignoffAuditRecord::NotVerifiable(why) => {
            unrecorded = true;
            not_verified.push(format!("서명 감사 기록 확인 불가 — 서명 확인 불가: {why}"));
        }
        SignoffAuditRecord::Contradicted(why) => changes.push(why),
    }
    SignoffCheck {
        currency: if !changes.is_empty() {
            SignoffCurrency::Changed
        } else if unrecorded {
            SignoffCurrency::Unbound
        } else if !not_verified.is_empty() {
            // R6-I1: one item that could not be checked is enough to stop
            // the record reading as current.
            SignoffCurrency::PartiallyVerified
        } else {
            SignoffCurrency::Current
        },
        changes,
        not_verified,
        rehashed,
        authenticated,
    }
}

/// The banner for a checked sign-off: [`signoff_banner_html`] plus, for a
/// v4 record, what was compared, every change found, what could not be
/// checked, and whether the record is in the sign-off audit lane.
pub fn signoff_banner_checked_html(
    examiner: &str,
    signed_unix: i64,
    check: &SignoffCheck,
    v4: bool,
    audit_note: &str,
) -> String {
    let mut banner = if (v4 || !check.not_verified.is_empty())
        && check.currency == SignoffCurrency::Unbound
    {
        // R5-P1: a v4 record the sign-off lane does not confirm (R7-I2: or an
        // older / unsupported-schema record capped at Unbound, with reasons).
        signoff_banner_html(examiner, signed_unix, check.currency).replace(
            " — 이 기록에는 대상 내용의 해시가 없어 이후 판독 마크 변경 여부를 확인할 수 없습니다.",
            " — <strong>서명 확인 불가: 감사 체인(signoff-log)으로 이 서명 기록을 확인할 수 없어(아래 사유), 최종화 때 기록된 최신 서명인지 보증할 수 없습니다.</strong>",
        )
    } else if check.currency == SignoffCurrency::PartiallyVerified {
        // R6-I1: say how many items could not be checked.
        signoff_banner_html(examiner, signed_unix, check.currency).replace(
            "<strong>일부 항목 확인 불가 — ",
            &format!("<strong>{}개 항목 확인 불가 — ", check.not_verified.len()),
        )
    } else if check.currency == SignoffCurrency::Current && !check.authenticated {
        // R6-I6: a keyless match must not read like an authentication.
        // R8 P1: nor may a legacy (v<4) record's — only possible on a PC
        // without audit keys now (I2), and never authenticated.
        let base = signoff_banner_html(examiner, signed_unix, check.currency);
        match base.rfind("</div>") {
            Some(close) => format!(
                "{} <strong>(자기 일관성만 확인 — 인증 아님)</strong>{}",
                &base[..close],
                &base[close..]
            ),
            None => base,
        }
    } else {
        signoff_banner_html(examiner, signed_unix, check.currency)
    };
    let mut details = Vec::new();
    if v4
        && matches!(
            check.currency,
            SignoffCurrency::Current | SignoffCurrency::PartiallyVerified
        )
    {
        // R5-P2: say exactly what was compared.
        details.push(format!(
            "서명 형식 v4: {}판독 내용, 케이스 기록의 대상 파일 해시, 감사 레인 앵커(항목 수·마지막 해시)가 서명 시와 일치함 — 서명 후 로그 끝부분 삭제 없음. {}",
            if check.not_verified.is_empty() {
                ""
            } else {
                "확인한 범위에서 "
            },
            if check.rehashed > 0 {
                format!("대상 파일 {}개는 이번에 다시 해시해 서명 시 값과 일치함을 확인함", check.rehashed)
            } else {
                "대상 파일 자체는 이번에 다시 해시하지 않음(케이스 기록의 해시와 비교)".to_string()
            }
        ));
        if !check.not_verified.is_empty() {
            details.push(format!(
                "다만 아래 {}개 항목은 확인 불가 — 서명 일치를 단정할 수 없음",
                check.not_verified.len()
            ));
        }
        if !check.authenticated {
            details.push(SELF_CONSISTENT_ONLY.to_string());
        }
    } else if check.currency == SignoffCurrency::Current {
        // R8 P1: a legacy record's match is self-consistency only.
        details.push(SELF_CONSISTENT_ONLY.to_string());
    }
    details.extend(check.changes.iter().map(|change| format!("변경: {change}")));
    details.extend(
        check
            .not_verified
            .iter()
            .map(|item| format!("확인 불가: {item}")),
    );
    details.push(audit_note.to_string());
    let list = details
        .iter()
        .map(|item| crate::util::html_escape(item))
        .collect::<Vec<_>>()
        .join("<br>");
    if let Some(close) = banner.rfind("</div>") {
        banner.insert_str(
            close,
            &format!("<br><span style=\"font-size:12px\">{list}</span>"),
        );
    }
    banner
}

/// [`inject_signoff_banner`] with a full [`check_signoff`] result.
pub fn inject_signoff_banner_checked(
    html: String,
    signoff: &Signoff,
    check: &SignoffCheck,
    audit_note: &str,
) -> String {
    let banner = format!(
        "{}{}",
        signoff_source_marker(&signoff.text),
        signoff_banner_checked_html(
            &signoff.examiner,
            signoff.signed_unix,
            check,
            signoff.schema_version == SIGNOFF_SCHEMA_V4,
            audit_note
        )
    );
    match html.find("<body>") {
        Some(index) => format!(
            "{}{}{}",
            &html[..index + "<body>".len()],
            banner,
            &html[index + "<body>".len()..]
        ),
        None => format!("{banner}{html}"),
    }
}

/// Inserts the sign-off banner right after `<body>`, with the marker of the
/// record (`signoff_text`) it was rendered from.
pub fn inject_signoff_banner(
    html: String,
    examiner: &str,
    signed_unix: i64,
    currency: SignoffCurrency,
    signoff_text: &str,
) -> String {
    let banner = format!(
        "{}{}",
        signoff_source_marker(signoff_text),
        signoff_banner_html(examiner, signed_unix, currency)
    );
    match html.find("<body>") {
        Some(index) => format!(
            "{}{}{}",
            &html[..index + "<body>".len()],
            banner,
            &html[index + "<body>".len()..]
        ),
        None => format!("{banner}{html}"),
    }
}
