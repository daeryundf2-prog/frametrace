//! A summary for the client: what is left of the recordings around one
//! moment, in everyday words.
//!
//! It states only what the case records: which recordings are there, which
//! were deleted, and which later ones took their place. It never says what a
//! video shows; somebody has to watch it.

use crate::cut_off::CutOff;
use crate::recovery_scan::RecoveryCandidate;
use crate::rectime::{display_stamp, recording_name_time as parse_name_time};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Rows of one kind this close together become one line of the table.
const JOIN_S: i64 = 180;
/// Overwriting recordings further apart than this were separate drives.
const SESSION_S: i64 = 30 * 60;

#[derive(Debug, Clone, Copy)]
pub struct Moment {
    /// The time in question, as it really was (naive seconds).
    pub at: i64,
    /// Real time minus the device's clock, in minutes.
    pub clock_offset_min: i64,
    /// How far to look before and after.
    pub minutes: i64,
}

impl Moment {
    /// `2026-01-15 14:30` (or with a `T`, or with seconds).
    pub fn parse(at: &str, clock_offset_min: i64, minutes: i64) -> Result<Self, String> {
        let text = at.trim().replace('T', " ");
        let text = if text.matches(':').count() == 1 {
            format!("{text}:00")
        } else {
            text
        };
        let time = parse_name_time(&text)
            .filter(|time| time.has_time)
            .ok_or("시각을 2026-01-15 14:30처럼 입력하십시오")?;
        if !(1..=24 * 60).contains(&minutes) {
            return Err("앞뒤 범위는 1분에서 1440분 사이로 입력하십시오".into());
        }
        if clock_offset_min.abs() > 366 * 24 * 60 {
            return Err("시계 차이가 너무 큽니다".into());
        }
        Ok(Moment {
            at: time.secs_naive,
            clock_offset_min,
            minutes,
        })
    }

    fn real(&self, device: i64) -> i64 {
        device + self.clock_offset_min * 60
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum State {
    Kept,
    Earlier,
    EarlierShortened,
    /// The front part of its file ([`crate::cut_off`]).
    Shortened,
    /// A file with the header and none of the pictures it describes.
    HeaderOnly,
    /// Its file is there, but ffprobe could not open it.
    Unopened,
    /// A file name without a byte of content.
    Empty,
    Whole,
    Partly,
    /// The image ends partway through it.
    Cut,
    Overwritten,
    /// Its place is in use, but not provably by a later recording.
    Taken,
    Unclear,
    Piece,
}

impl State {
    fn text(self) -> &'static str {
        match self {
            State::Kept => "영상이 남아 있습니다.",
            State::Earlier => "이 시각에 시작해 확인한 시간대까지 이어지는 것으로 추정됩니다.",
            State::EarlierShortened => {
                "기록된 길이로는 시간대가 겹치지만 파일이 잘려 해당 부분이 남았는지 알 수 없습니다."
            }
            State::Shortened => {
                "파일이 중간에서 잘려 일부만 남아 있습니다. 기록된 길이보다 일찍 끝납니다."
            }
            State::HeaderOnly => {
                "파일이 잘려 앞부분의 정보만 남았고, 볼 수 있는 영상 내용은 없습니다."
            }
            State::Unopened => {
                "파일은 있지만 영상이 열리지 않았습니다. 손상되었거나 전용 재생 프로그램이 필요할 수 있습니다."
            }
            State::Empty => "파일 이름만 있고 내용이 비어 있습니다(0바이트).",
            State::Whole => {
                "지워졌지만 저장된 자리는 현재 다른 파일이 쓰지 않습니다. 재생해서 확인해야 합니다."
            }
            State::Partly => "지워졌고, 저장된 자리의 일부만 남아 있습니다.",
            State::Cut => {
                "지워졌고, 저장장치 복사본이 영상 중간에서 끝나 앞부분만 읽을 수 있습니다. 나머지가 남아 있는지는 알 수 없습니다."
            }
            State::Overwritten => "지워졌고, 저장된 자리를 나중에 녹화된 영상이 쓰고 있습니다.",
            State::Taken => "지워졌고, 저장된 자리를 다른 파일이 쓰고 있습니다.",
            State::Unclear => "지워졌고, 남아 있는지 알 수 없습니다.",
            State::Piece => "이 무렵의 것으로 추정되는 짧은 영상 조각이 남아 있습니다.",
        }
    }
}

/// One recording of the time in question (device clock).
#[derive(Debug, Clone)]
struct Recording {
    start: i64,
    /// What the camera recorded it as, by the folder it is in.
    kind: &'static str,
    state: State,
    /// Further files with exactly its content.
    copies: usize,
    /// Start times of the recordings now or later in its place.
    replaced: Vec<i64>,
}

/// Dashcams keep one folder per kind of recording.
fn kind_of(path: &str) -> &'static str {
    let folder = path
        .rsplit(['/', '\\'])
        .nth(1)
        .unwrap_or_default()
        .to_lowercase();
    let named = |names: &[&str]| names.iter().any(|name| folder.contains(name));
    if named(&["event", "evt", "충격"]) {
        "충격 감지 녹화"
    } else if named(&["park", "주차"]) {
        "주차 녹화"
    } else if named(&["motion", "모션"]) {
        "움직임 감지 녹화"
    } else if named(&["normal", "cont", "drive", "상시", "주행"]) {
        "상시 녹화"
    } else {
        "녹화"
    }
}

fn name_time(path: &str) -> Option<i64> {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    parse_name_time(name)
        .filter(|time| time.has_time)
        .map(|time| time.secs_naive)
}

/// Cut files the validation log knows of: a case indexed by an older
/// version, or without ffprobe, has them only there.
struct ValidatedCuts {
    by_hash: HashMap<String, CutOff>,
    /// The latest validation of each path that looked at the end of the
    /// file, for rows without a hash.
    by_path: HashMap<String, (u64, Option<CutOff>)>,
    read_outs: std::sync::Arc<crate::read_out::ReadOuts>,
}

impl ValidatedCuts {
    fn load(case_dir: &Path) -> Self {
        let (mut by_hash, mut by_path) = (HashMap::new(), HashMap::new());
        let lane =
            crate::audit::read_lane_rows(&case_dir.join("evidence/logs/validation-log.jsonl"));
        for row in lane.iter().flat_map(|lane| lane.usable()) {
            let field = |key: &str| row.value[key].as_str();
            let (Some(path), Some(hash)) = (field("target_path"), field("target_sha256")) else {
                continue;
            };
            let cut: Option<CutOff> = serde_json::from_value(row.value["cut_off"].clone()).ok();
            if let Some(cut) = &cut {
                by_hash.insert(hash.to_ascii_lowercase(), cut.clone());
            }
            if row.value.get("cut_off").is_some() {
                let at = row.value["validated_unix"].as_u64().unwrap_or(0);
                by_path.insert(crate::scan::source_key(Path::new(path)), (at, cut));
            }
        }
        Self {
            by_hash,
            by_path,
            read_outs: crate::read_out::ReadOuts::load(case_dir),
        }
    }

    fn of(&self, row: &serde_json::Value) -> Option<CutOff> {
        let id = row["id"].as_str().unwrap_or_default();
        if self.read_outs.foreign(id) {
            return None;
        }
        let indexed: Option<CutOff> = serde_json::from_value(row["cut_off"].clone()).ok();
        let own = row["sha256"].as_str().map(str::to_owned);
        if let Some(hash) = self.read_outs.hash_of(id, own) {
            return indexed.or_else(|| self.by_hash.get(&hash.to_ascii_lowercase()).cloned());
        }
        match self.by_path.get(&crate::model::record_path_key(row)) {
            // The file indexed later than it was validated may be another one.
            Some((at, cut)) if row["modified_unix"].as_u64().is_none_or(|time| time <= *at) => {
                cut.clone()
            }
            _ => indexed,
        }
    }
}

/// Picture intervals are relative to the file start. Audio may outlast every camera.
fn overlaps_window(probe: &serde_json::Value, from: i64, to: i64) -> bool {
    let Some(streams) = probe["streams"].as_array() else {
        return false;
    };
    let seconds = |value: &serde_json::Value| {
        value
            .as_f64()
            .or_else(|| value.as_str()?.parse().ok())
            .filter(|v| v.is_finite())
    };
    let format = &probe["format"];
    let base = seconds(&format["start_time"]);
    streams.iter().any(|track| {
        if track["codec_type"] != "video" || crate::validation::is_cover_art(track) {
            return false;
        }
        let start = seconds(&track["start_time"])
            .zip(base)
            .map_or(0.0, |(at, base)| at - base);
        let end = seconds(&track["duration"])
            .filter(|d| *d > 0.0)
            .map(|duration| start + duration)
            .or_else(|| {
                let mut parts = track["tags"]["DURATION"].as_str()?.split(':');
                let mut part = || parts.next()?.parse::<f64>().ok();
                let end = part()? * 3600.0 + part()? * 60.0 + part()?;
                (parts.next().is_none() && end.is_finite())
                    .then_some(end - base.unwrap_or_default())
            })
            .or_else(|| {
                (streams.len() == 1)
                    .then(|| seconds(&format["duration"]))
                    .flatten()
            });
        start <= to as f64 && end.is_some_and(|end| end > start && end > from as f64)
    })
}

/// As on rescan, a missing or empty compatibility file does not erase the
/// primary index. Never combine two snapshots or mask a read/parse error.
fn live_recordings(
    case_dir: &Path,
    unplaced: &mut Unplaced,
    from: i64,
    to: i64,
) -> Result<(Vec<Recording>, usize), String> {
    let mut path = case_dir.join("db/videos.jsonl");
    let (text, stored) = match std::fs::read_to_string(&path) {
        Ok(text) if !text.trim().is_empty() => (text, Vec::new()),
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
            return Err(format!("failed to read {}: {err}", path.display()));
        }
        result => {
            let rows = crate::case_db::load_video_record_lines(case_dir)?;
            if rows.is_empty() {
                if let Err(err) = result {
                    return Err(format!("failed to read {}: {err}", path.display()));
                }
            } else {
                path = crate::case_db::case_db_path(case_dir);
                unplaced.from_db = true;
            }
            (String::new(), rows)
        }
    };
    let cuts = ValidatedCuts::load(case_dir);
    let mut stale = 0;
    let mut found: Vec<Recording> = Vec::new();
    let (mut untimed, mut hashes) = (Vec::new(), std::collections::HashMap::new());
    let lines = text.lines().filter(|line| !line.trim().is_empty());
    for line in lines.chain(stored.iter().map(String::as_str)) {
        let row: serde_json::Value = serde_json::from_str(line)
            .map_err(|err| format!("invalid row in {}: {err}", path.display()))?;
        if row["index_status"] == "stale" {
            stale += 1;
            continue;
        }
        if crate::validation::proven_without_video(&row) {
            unplaced.no_video += 1;
            continue;
        }
        let Some(source) = row["listed_source"]["card_path"]
            .as_str()
            .filter(|path| !path.is_empty())
            .or_else(|| row["source_path"].as_str())
        else {
            continue;
        };
        let state = if row["size_bytes"] == 0 {
            State::Empty
        } else if let Some(cut) = cuts.of(&row) {
            if cut.nothing_left() {
                State::HeaderOnly
            } else {
                State::Shortened
            }
        } else if row["ffprobe_error"]
            .as_str()
            .is_some_and(|why| why != "ffprobe skipped")
        {
            State::Unopened
        } else {
            State::Kept
        };
        let hash = row["sha256"].as_str().filter(|_| state != State::Empty);
        let Some(start) = name_time(source) else {
            if state != State::Empty {
                untimed.push((hash.map(str::to_owned), state));
            }
            continue;
        };
        let state = if start < from
            && row["ffprobe_ok"] == true
            && overlaps_window(&row["ffprobe"], from - start, to - start)
        {
            match state {
                State::Kept => State::Earlier,
                State::Shortened => State::EarlierShortened,
                other => other,
            }
        } else {
            state
        };
        // A merged case or a copy on the card is not a second recording.
        if let Some(hash) = hash {
            let first = *hashes
                .entry((hash.to_owned(), start))
                .or_insert(found.len());
            if let Some(first) = found.get_mut(first) {
                first.copies += 1;
                continue;
            }
        }
        found.push(Recording {
            start,
            kind: kind_of(source),
            state,
            copies: 0,
            replaced: Vec::new(),
        });
    }
    let mut timed = std::collections::HashMap::new();
    for ((hash, _), at) in hashes {
        let first = timed.entry(hash).or_insert(at);
        *first = at.min(*first);
    }
    let mut seen = std::collections::HashSet::new();
    for (hash, state) in untimed {
        match hash {
            Some(hash) if timed.contains_key(&hash) => found[timed[&hash]].copies += 1,
            Some(hash) if !seen.insert(hash.clone()) => {}
            _ if state == State::HeaderOnly => unplaced.header_only += 1,
            _ => {
                unplaced.live += 1;
                unplaced.shortened += usize::from(state == State::Shortened);
            }
        }
    }
    Ok((found, stale))
}

fn deleted_recording(row: &RecoveryCandidate) -> Option<Recording> {
    let own = row.card_path.as_deref().filter(|_| {
        row.source == crate::recovery_scan::SOURCE_FAT_ENTRY || row.source == "deleted-entry"
    });
    // Footage without an entry of its own: the last file recorded there.
    let path = own.or_else(|| row.former_files.first().map(|f| f.card_path.as_str()))?;
    Some(Recording {
        start: name_time(path)?,
        kind: kind_of(path),
        state: match (own, row.grade.as_str()) {
            (None, _) => State::Piece,
            // Free now does not mean unused since deletion: a later file may
            // itself have been deleted, leaving the original content uncertain.
            (_, "intact") if row.replaced_by.is_empty() => State::Whole,
            (_, "partial") if row.beyond_image_units > 0 && row.overwritten_units == 0 => {
                State::Cut
            }
            (_, "partial") => State::Partly,
            (_, "overwritten")
                if row.replaced_by.iter().any(|file| {
                    file.live && crate::tsk::path_has_video_extension(&file.card_path)
                }) =>
            {
                State::Overwritten
            }
            (_, "overwritten") => State::Taken,
            _ => State::Unclear,
        },
        copies: 0,
        replaced: row
            .replaced_by
            .iter()
            .filter(|file| crate::tsk::path_has_video_extension(&file.card_path))
            .filter_map(|file| name_time(&file.card_path))
            .collect(),
    })
}

/// `1월 15일 14:17` or, on the day already named, `14:17`.
fn spoken(seconds: i64, day: Option<&str>, precise: bool) -> String {
    let stamp = display_stamp(seconds);
    let date = &stamp[..10];
    let time = if precise {
        &stamp[11..]
    } else {
        &stamp[11..16]
    };
    if day.is_some_and(|other| other[..4] != date[..4]) {
        return format!("{}년 {}", &date[..4], spoken(seconds, None, precise));
    }
    if day == Some(date) {
        time.to_string()
    } else {
        let number = |text: &str| text.trim_start_matches('0').to_string();
        format!(
            "{}월 {}일 {time}",
            number(&date[5..7]),
            number(&date[8..10])
        )
    }
}

fn span(from: i64, to: i64, precise: bool) -> String {
    let start = spoken(from, None, precise);
    if from == to || (!precise && to.div_euclid(60) == from.div_euclid(60)) {
        start
    } else {
        let end = spoken(to, Some(&display_stamp(from)[..10]), precise);
        format!("{start}~{end}")
    }
}

/// Times grouped into the drives they belong to.
fn sessions(mut times: Vec<i64>) -> Vec<(i64, i64)> {
    times.sort_unstable();
    let mut out: Vec<(i64, i64)> = Vec::new();
    for time in times {
        match out.last_mut() {
            Some((_, end)) if time - *end <= SESSION_S => *end = time,
            _ => out.push((time, time)),
        }
    }
    out
}

struct Line {
    from: i64,
    to: i64,
    kind: &'static str,
    state: State,
    count: usize,
    replaced: Vec<i64>,
}

fn lines(recordings: &[Recording]) -> Vec<Line> {
    let mut out: Vec<Line> = Vec::new();
    let groups: std::collections::BTreeSet<_> =
        recordings.iter().map(|r| (r.state, r.kind)).collect();
    for (state, kind) in groups {
        let first = out.len();
        for recording in recordings
            .iter()
            .filter(|r| (r.state, r.kind) == (state, kind))
        {
            match out[first..].last_mut() {
                Some(line) if recording.start - line.to <= JOIN_S => {
                    line.to = recording.start;
                    line.count += 1;
                    line.replaced.extend(&recording.replaced);
                }
                _ => out.push(Line {
                    from: recording.start,
                    to: recording.start,
                    kind,
                    state,
                    count: 1,
                    replaced: recording.replaced.clone(),
                }),
            }
        }
    }
    out.sort_by_key(|line| (line.from, line.state));
    out
}

/// The summary page of the case around the moment.
pub fn render(case_dir: &Path, moment: &Moment) -> Result<String, String> {
    let device_at = moment.at - moment.clock_offset_min * 60;
    let (from, to) = (
        device_at - moment.minutes * 60,
        device_at + moment.minutes * 60,
    );
    let deleted = crate::recovery_scan::checked_candidates(case_dir)?;
    let mut unplaced = Unplaced::default();
    let (mut found, stale) = live_recordings(case_dir, &mut unplaced, from, to)?;
    let timed_live = found.len();
    found.extend(deleted.iter().filter_map(deleted_recording));
    unplaced.deleted = deleted.len() - (found.len() - timed_live);
    unplaced.not_searched = !crate::recovery_scan::scanned(case_dir);
    found.retain(|recording| {
        (from..=to).contains(&recording.start)
            || matches!(recording.state, State::Earlier | State::EarlierShortened)
    });
    found.sort_by_key(|recording| recording.start);
    Ok(page_with_stale(moment, &found, &unplaced, stale))
}

/// What the summary cannot place in time, and says so.
#[derive(Default)]
struct Unplaced {
    from_db: bool,
    no_video: usize,
    live: usize,
    /// Those of `live` whose file is cut off.
    shortened: usize,
    header_only: usize,
    deleted: usize,
    not_searched: bool,
}

fn page_with_stale(
    moment: &Moment,
    found: &[Recording],
    unplaced: &Unplaced,
    stale: usize,
) -> String {
    let count = |states: &[State]| found.iter().filter(|r| states.contains(&r.state)).count();
    let kept = count(&[State::Kept, State::Unopened]);
    let unopened = count(&[State::Unopened]);
    let shortened = count(&[State::Shortened]);
    let header_only = count(&[State::HeaderOnly]);
    let empty = count(&[State::Empty]);
    let copies: usize = found.iter().map(|r| r.copies).sum();
    let overwritten = count(&[State::Overwritten]);
    let open = count(&[
        State::Whole,
        State::Partly,
        State::Cut,
        State::Taken,
        State::Unclear,
    ]);
    let pieces = count(&[State::Piece]);
    let real = |device: i64| moment.real(device);
    let precise = moment.at.rem_euclid(60) != 0;
    let (first, last) = (
        moment.at - moment.minutes * 60,
        moment.at + moment.minutes * 60,
    );

    let mut points = Vec::new();
    if unplaced.from_db {
        points.push(
            "영상 색인 파일이 없거나 비어 있어 케이스 DB에 기록된 목록을 사용했습니다.".to_string(),
        );
    }
    let earlier = count(&[State::Earlier, State::EarlierShortened]);
    if earlier > 0 {
        points.push(format!("앞서 시작한 녹화 <b>{earlier}개가 기록된 영상 길이로 보아 이 시간대와 겹칠 수 있습니다.</b> 표의 시각은 녹화 시작 시각입니다."));
    }
    points.push(if kept > 0 {
        format!("이 시간대에 시작된 녹화 중 <b>{kept}개가 남아 있습니다.</b>")
    } else if earlier > 0 {
        "이 시간대 안에 새로 시작한 온전한 녹화는 확인되지 않았습니다.".to_string()
    } else {
        "이 시간대에 시작된 것으로 확인되는 녹화 중 <b>온전히 남아 있는 것은 없습니다.</b>"
            .to_string()
    });
    if unopened > 0 {
        points.push(format!(
            "<b>그중 {unopened}개는 파일은 있지만 영상이 열리지 않았습니다.</b> 손상되었거나 전용 재생 프로그램이 필요할 수 있습니다."
        ));
    }
    if shortened > 0 {
        points.push(format!(
            "<b>{}{shortened}개는 파일이 중간에서 잘려 일부만 남아 있습니다.</b> 기록된 길이보다 일찍 끝납니다.",
            if kept > 0 { "이와 별도로 " } else { "" }
        ));
    }
    if header_only > 0 {
        points.push(format!(
            "파일이 잘려 앞부분의 정보만 남은 {header_only}개는 볼 수 있는 영상 내용이 없어 남은 영상 수에 넣지 않았습니다."
        ));
    }
    if empty > 0 {
        points.push(format!(
            "이름만 있고 내용이 없는 빈 파일 {empty}개는 남은 영상 수에 넣지 않았습니다."
        ));
    }
    if copies > 0 {
        points.push(format!(
            "내용이 똑같은 사본 {copies}개는 따로 세지 않았습니다."
        ));
    }
    if stale > 0 {
        points.push(format!(
            "직전 스캔에서 확인 불가: 이전 색인 {stale}개는 잔존 집계에서 제외했습니다."
        ));
    }
    if unplaced.no_video > 0 {
        points.push(format!(
            "영상 트랙이 없는 파일(음성 등) {}개는 남은 영상 수에 넣지 않았습니다.",
            unplaced.no_video
        ));
    }
    if unplaced.live > 0 {
        points.push(format!(
            "이 밖에 <b>파일 이름에 녹화 시각이 없는 영상이 {}개 남아 있습니다.</b>{} 이 시간대의 것인지는 열어 보아야 알 수 있습니다.",
            unplaced.live,
            if unplaced.shortened > 0 {
                format!(
                    " 그중 {}개는 파일이 중간에서 잘려 일부만 남아 있습니다.",
                    unplaced.shortened
                )
            } else {
                String::new()
            }
        ));
    }
    if unplaced.header_only > 0 {
        points.push(format!(
            "파일 이름에 녹화 시각이 없는 파일 {}개는 잘려서 앞부분의 정보만 남아, 볼 수 있는 영상 내용이 없습니다.",
            unplaced.header_only
        ));
    }
    if overwritten > 0 {
        points.push(format!(
            "<b>{overwritten}개는 지워졌고, 그 자리에 나중에 녹화된 영상이 저장되었습니다.</b> 덮어써진 부분은 이 저장장치에서 되살릴 수 없습니다."
        ));
    }
    if open > 0 {
        points.push(format!(
            "지워졌지만 전부 또는 일부가 남아 있을 수 있는 영상이 {open}개 있습니다."
        ));
    }
    if pieces > 0 {
        points.push(format!(
            "지워진 영상의 짧은 조각이 {pieces}개 남아 있습니다."
        ));
    }
    if unplaced.deleted > 0 {
        points.push(format!(
            "지워진 영상이나 조각 중 언제 녹화된 것인지 알 수 없는 것이 {}개 있습니다.",
            unplaced.deleted
        ));
    }
    if unplaced.not_searched {
        points.push("지워진 영상은 아직 찾아보지 않았습니다.".to_string());
    }
    points.push(
        "영상에 무엇이 찍혔는지는 이 요약에 담지 않았습니다. 남아 있는 영상을 직접 확인해야 합니다."
            .to_string(),
    );

    let clock = match moment.clock_offset_min {
        0 => "블랙박스에 표시된 시각을 그대로 적었습니다. 블랙박스 시계가 실제 시각과 맞는지는 휴대전화 기록이나 CCTV로 확인해야 합니다.".to_string(),
        offset => {
            let (hours, minutes) = (offset.abs() / 60, offset.abs() % 60);
            let mut size = Vec::new();
            if hours > 0 {
                size.push(format!("{hours}시간"));
            }
            if minutes > 0 {
                size.push(format!("{minutes}분"));
            }
            format!(
                "블랙박스 시계가 실제보다 <b>{} {} 것으로 보고</b> 실제 시각을 계산했습니다. 휴대전화 기록이나 CCTV와 맞춰 보아야 정확한 시각을 알 수 있습니다.",
                size.join(" "),
                if offset > 0 { "느린" } else { "빠른" }
            )
        }
    };

    let with_year = |when: i64, text: String| {
        let stamp = display_stamp(when);
        if stamp[..4] != display_stamp(moment.at)[..4] {
            format!("{}년 {text}", &stamp[..4])
        } else {
            text
        }
    };
    let mut rows = String::new();
    for line in lines(found) {
        let later = sessions(line.replaced.iter().map(|t| real(*t)).collect());
        let later = match later[..] {
            // A long list helps nobody.
            [(first, _), _, _, .., (_, last)] => format!(
                "{}부터 {} 사이에 여러 번",
                with_year(first, spoken(first, None, precise)),
                with_year(last, spoken(last, None, precise))
            ),
            _ => later
                .iter()
                .map(|(from, to)| with_year(*from, span(*from, *to, precise)))
                .collect::<Vec<_>>()
                .join(" → "),
        };
        let state = if later.is_empty() {
            line.state.text().to_string()
        } else {
            format!(
                "{} <span class=\"later\">그 자리에 저장된 영상의 녹화 시각: {}</span>",
                line.state.text(),
                later
            )
        };
        rows.push_str(&format!(
            "<tr><td>{}</td><td>{}</td><td>{} {}개</td><td>{state}</td></tr>\n",
            span(real(line.from), real(line.to), precise),
            span(line.from, line.to, precise),
            line.kind,
            line.count
        ));
    }
    let table = if rows.is_empty() {
        "<p>이 시간대의 녹화 기록을 찾지 못했습니다.</p>".to_string()
    } else {
        format!(
            "<table><thead><tr><th>실제 시각{}</th><th>블랙박스 표시</th><th>녹화</th><th>상태</th></tr></thead><tbody>\n{rows}</tbody></table>",
            if moment.clock_offset_min == 0 {
                ""
            } else {
                " (추정)"
            }
        )
    };
    let how = if overwritten > 0 {
        "<h2>왜 지워졌나요?</h2><p>블랙박스는 보통 저장장치가 가득 차면 오래된 영상부터 지우고 그 자리에 새 영상을 저장합니다. 위 표의 ‘그 자리에 저장된 영상’은 저장장치에 남은 기록에서 찾은 것으로, 오래전 기록은 빠져 있을 수 있습니다.</p>"
    } else {
        ""
    };
    format!(
        r#"<!doctype html>
<html lang="ko"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>영상 확인 요약</title>
<style>
body {{ font: 16px/1.7 "Malgun Gothic", "Apple SD Gothic Neo", sans-serif; color: #111; background: #fff; max-width: 820px; margin: 0 auto; padding: 40px 24px; word-break: keep-all; }}
h1 {{ font-size: 26px; text-align: center; margin: 0 0 8px; }}
h2 {{ font-size: 19px; margin: 32px 0 8px; }}
.when {{ text-align: center; color: #333; margin: 0 0 24px; }}
li {{ margin: 6px 0; }}
table {{ width: 100%; border-collapse: collapse; font-size: 15px; }}
th, td {{ border: 1px solid #999; padding: 8px 10px; text-align: left; vertical-align: top; }}
th {{ background: #eef1f5; }}
td:nth-child(-n+3), th {{ white-space: nowrap; }}
.later {{ display: block; color: #333; font-size: 14px; }}
tr {{ break-inside: avoid; }}
@media (max-width: 600px) {{ td:nth-child(-n+3), th {{ white-space: normal; }} }}
@media print {{ body {{ padding: 0; max-width: none; }} }}
</style></head><body>
<h1>영상 확인 요약</h1>
<p class="when">확인한 시간대: {}년 {}</p>
<h2>결론</h2>
<ul>
{}</ul>
<h2>시각을 읽는 방법</h2>
<p>{clock}</p>
<h2>시간대별 영상 상태</h2>
{table}
{how}
<h2>더 확인할 자료</h2>
<ul>
<li><b>도로와 주변 상가의 CCTV</b> — 보관 기간이 짧으니 빨리 보존을 요청해야 합니다.</li>
<li><b>주변 차량의 블랙박스와 목격자가 가진 자료</b></li>
<li><b>이 저장장치를 전에 맡긴 곳이 있다면 그곳에서 만든 복사본</b></li>
</ul>
</body></html>
"#,
        &display_stamp(first)[..4],
        span(first, last, precise),
        points
            .iter()
            .map(|point| format!("<li>{point}</li>\n"))
            .collect::<String>()
    )
}

/// Writes the summary into the case's `exports` folder.
pub fn write(case_dir: &Path, moment: &Moment) -> Result<PathBuf, String> {
    let html = render(case_dir, moment)?;
    let stamp = crate::rectime::compact_stamp(moment.at);
    let path = crate::util::unique_path(
        &case_dir
            .join("exports")
            .join(format!("client-summary-{stamp}.html")),
    );
    crate::util::write_text(&path, &html)
        .map_err(|err| format!("failed to write {}: {err}", path.display()))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(text: &str) -> i64 {
        parse_name_time(text).unwrap().secs_naive
    }

    #[test]
    fn times_are_the_real_ones_and_overwriting_is_told_by_drive() {
        let moment = Moment::parse("2026-01-15 14:30", 720, 30).unwrap();
        let gone = |start: &str, by: &[&str]| Recording {
            start: secs(start),
            kind: kind_of("normal/a.avi"),
            state: State::Overwritten,
            copies: 0,
            replaced: by.iter().map(|t| secs(t)).collect(),
        };
        let found = [
            Recording {
                start: secs("2026-01-15 02:11:20"),
                kind: kind_of("D:\\EVENT\\a.avi"),
                state: State::Kept,
                copies: 0,
                replaced: Vec::new(),
            },
            gone(
                "2026-01-15 02:40:05",
                &["2026-01-15 05:20:10", "2026-01-15 21:50:15"],
            ),
            gone(
                "2026-01-15 02:41:04",
                &["2026-01-15 05:21:09", "2026-01-15 21:51:15"],
            ),
        ];
        let html = page_with_stale(&moment, &found, &Unplaced::default(), 0);
        assert!(html.contains("1월 15일 14:00~15:00"), "{html}");
        assert!(html.contains("<b>1개가 남아 있습니다.</b>"));
        assert!(html.contains("<b>2개는 지워졌고"));
        assert!(html.contains("<b>12시간 느린 것으로 보고</b>"));
        // One line for both, the night's clock turned into the next morning.
        assert!(html.contains("<td>1월 15일 14:40~14:41</td>"));
        assert!(html.contains("상시 녹화 2개") && html.contains("충격 감지 녹화 1개"));
        assert!(html.contains("1월 15일 17:20~17:21 → 1월 16일 09:50~09:51"));
    }

    #[test]
    fn an_earlier_recording_can_cover_the_window_but_audio_alone_cannot() {
        let root = crate::util::unique_dir(&std::env::temp_dir().join("summary-overlap"));
        std::fs::create_dir(root.join("db")).unwrap();
        let row = |name: &str, duration: &str| {
            serde_json::json!({
                "source_path": name, "ffprobe_ok": true,
                "ffprobe": {"format":{"duration":"700","start_time":"5"}, "streams":[
                    {"codec_type":"video","duration":duration,"start_time":"5"},
                    {"codec_type":"video","duration":"700","disposition":{"attached_pic":1}},
                    {"codec_type":"audio","duration":"700"}
                ]}
            })
            .to_string()
        };
        let rows = [
            row("front_20260115_154000.mp4", "600"),
            row("rear_20260115_153900.mp4", "300"),
        ];
        std::fs::write(root.join("db/videos.jsonl"), rows.join("\n")).unwrap();
        let html = render(&root, &Moment::parse("2026-01-15 16:45", 60, 1).unwrap()).unwrap();
        assert!(html.contains("녹화 <b>1개가 기록된 영상 길이"));
        assert!(html.contains("16:40") && !html.contains("16:39"));
        assert!(!html.contains("녹화 기록을 찾지 못했습니다"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn second_resolution_windows_show_the_boundaries_used_for_counting() {
        let root = crate::util::unique_dir(&std::env::temp_dir().join("ft-summary-seconds"));
        std::fs::create_dir(root.join("db")).unwrap();
        // The real clock is one hour ahead. Include both endpoints, but
        // not the recordings one second beyond them.
        let rows = ["225929", "225930", "230115", "230130", "230131"]
            .map(|time| format!(r#"{{"id":"{time}","source_path":"20261231_{time}.mp4"}}"#));
        std::fs::write(root.join("db/videos.jsonl"), rows.join("\n")).unwrap();
        let page = |at| render(&root, &Moment::parse(at, 60, 1).unwrap()).unwrap();
        let on_minute = page("2027-01-01 00:00");
        let later = page("2027-01-01 00:00:30");
        std::fs::remove_dir_all(root).unwrap();
        let window = |html: &str| {
            html.lines()
                .find(|line| line.contains("확인한 시간대"))
                .unwrap()
                .to_owned()
        };
        assert!(on_minute.contains("2개가 남아 있습니다"));
        assert!(later.contains("3개가 남아 있습니다"));
        assert_ne!(window(&on_minute), window(&later));
        assert!(window(&later).contains("12월 31일 23:59:30~2027년 1월 1일 00:01:30"));
        assert!(later.contains("<td>12월 31일 22:59:30~23:01:30</td>"));
    }

    #[test]
    fn empty_files_and_copies_are_not_counted_as_recordings_left() {
        let root = crate::util::unique_dir(&std::env::temp_dir().join("ft-summary-copies"));
        std::fs::create_dir(root.join("db")).unwrap();
        let row = |path: &str, size: u64, hash: &str, error: Option<&str>| {
            serde_json::json!({"source_path": path, "size_bytes": size, "sha256": hash,
                "ffprobe_ok": error.is_none(), "ffprobe_error": error})
            .to_string()
        };
        let broken = Some("moov atom not found");
        let rows = [
            row("/a/EVENT/20261230_081540_F.mp4", 9, "aa", None),
            row("/b/EVENT/20261230_081540_F.mp4", 9, "aa", None),
            row("/a/복사본.mp4", 9, "aa", None),
            // The same content under another time is still shown at that time.
            row("/a/EVENT/20261230_091540_F.mp4", 9, "aa", None),
            row("/a/EVENT/20261230_081600_F.mp4", 7, "bb", broken),
            row("/a/EVENT/20261230_081700_F.mp4", 0, "e3", broken),
            row("/a/other.mp4", 5, "cc", None),
        ];
        std::fs::write(root.join("db/videos.jsonl"), rows.join("\n")).unwrap();
        let page = |at| render(&root, &Moment::parse(at, 0, 5).unwrap()).unwrap();
        let (html, later) = (page("2026-12-30 08:15"), page("2026-12-30 09:15"));
        std::fs::remove_dir_all(root).unwrap();
        assert!(html.contains("<b>2개가 남아 있습니다.</b>"), "{html}");
        assert!(html.contains("그중 1개는 파일은 있지만 영상이 열리지 않았습니다"));
        assert!(html.contains("빈 파일 1개는"));
        assert!(html.contains("사본 2개는"));
        assert!(html.contains("녹화 시각이 없는 영상이 1개 남아"));
        assert!(html.contains("2026년 12월 30일 08:10~08:20"));
        assert!(later.contains("<b>1개가 남아 있습니다.</b>"), "{later}");
    }

    #[test]
    fn cut_files_are_counted_apart_from_whole_ones() {
        let root = crate::util::unique_dir(&std::env::temp_dir().join("ft-summary-cut"));
        std::fs::create_dir(root.join("db")).unwrap();
        let cut = |present: u64| serde_json::json!({"present_bytes": present, "media_bytes": 100, "pictures": null});
        let row = |path: &str, hash: Option<&str>, cut: serde_json::Value| {
            let mut row = serde_json::json!({"source_path": path, "size_bytes": 9, "sha256": hash,
                "modified_unix": 100, "ffprobe_ok": true, "ffprobe_error": null});
            if !cut.is_null() {
                row["cut_off"] = cut;
            }
            row.to_string()
        };
        let old = serde_json::Value::Null;
        let rows = [
            row("/a/20261230_081500_F.mp4", Some("aa"), old.clone()),
            row("/a/20261230_081600_F.mp4", Some("bb"), cut(5)),
            row("/a/20261230_081700_F.mp4", Some("cc"), cut(0)),
            // Indexed by an older version, and known from its validation.
            row("/a/20261230_081800_F.mp4", Some("DD"), old.clone()),
            row("/a/20261230_081900_F.mp4", None, old.clone()),
            row("/a/other.mp4", Some("ee"), cut(5)),
            row("/a/header.mp4", Some("ab"), cut(0)),
            // Indexed while it was being copied, and completed since.
            row("/a/20261230_082000_F.mp4", None, cut(5)),
        ];
        std::fs::write(root.join("db/videos.jsonl"), rows.join("\n")).unwrap();
        let page = || render(&root, &Moment::parse("2026-12-30 08:15", 0, 5).unwrap()).unwrap();
        let before = page();
        let validated = |path: &str, hash: &str, at: u64, cut: serde_json::Value| {
            serde_json::json!({"event": "validate-artifact", "target_path": path,
                "target_sha256": hash, "validated_unix": at, "cut_off": cut})
            .to_string()
        };
        let log = [
            validated("/a/20261230_081800_F.mp4", "dd", 200, cut(5)),
            validated("/a/20261230_081900_F.mp4", "ff", 200, cut(5)),
            validated("/a/20261230_082000_F.mp4", "ac", 200, old.clone()),
            // Other bytes than the ones indexed.
            validated("/a/20261230_081500_F.mp4", "00", 200, cut(5)),
        ];
        let lane = root.join("evidence/logs/validation-log.jsonl");
        std::fs::create_dir_all(lane.parent().unwrap()).unwrap();
        for line in log {
            crate::audit::append_chained_jsonl(&lane, &line).unwrap();
        }
        let after = page();
        std::fs::remove_dir_all(root).unwrap();
        assert!(before.contains("<b>3개가 남아 있습니다.</b>"), "{before}");
        assert!(before.contains("이와 별도로 2개는 파일이 중간에서 잘려"));
        assert!(before.contains("녹화 시각이 없는 파일 1개는 잘려서"));
        assert!(after.contains("<b>2개가 남아 있습니다.</b>"), "{after}");
        assert!(after.contains("이와 별도로 3개는 파일이 중간에서 잘려"));
        assert!(after.contains("앞부분의 정보만 남은 1개는"));
        assert!(after.contains("그중 1개는 파일이 중간에서 잘려"));
        assert!(after.contains("<td>녹화 1개</td><td>영상이 남아 있습니다.</td>"));
    }

    #[test]
    fn an_empty_window_and_an_unsearched_card_are_said_so() {
        let moment = Moment::parse("2026-01-15T14:30", 0, 10).unwrap();
        let html = page_with_stale(
            &moment,
            &[],
            &Unplaced {
                live: 2,
                not_searched: true,
                ..Default::default()
            },
            0,
        );
        assert!(html.contains("녹화 기록을 찾지 못했습니다"));
        assert!(html.contains("아직 찾아보지 않았습니다"));
        assert!(html.contains("녹화 시각이 없는 영상이 2개 남아 있습니다"));
        assert!(!html.contains("추정"));
        for bad in ["", "어제 3시", "2026-01-15"] {
            assert!(Moment::parse(bad, 0, 10).is_err(), "{bad}");
        }
        assert!(Moment::parse("2026-01-15 14:30", 0, 0).is_err());
    }
}

#[test]
fn redo_live_summary() {
    let root = std::env::temp_dir().join(format!("ft-stale-{}", std::process::id()));
    std::fs::create_dir_all(root.join("db")).unwrap();
    std::fs::write(
        root.join("db/videos.jsonl"),
        r#"{"id":"vid_1","source_path":"20260101_103000.mp4","index_status":"stale"}"#,
    )
    .unwrap();
    let html = render(&root, &Moment::parse("2026-01-01 10:30", 0, 1).unwrap()).unwrap();
    assert!(!html.contains("1개가 남아 있습니다"));
    assert!(html.contains("1개") && html.contains("확인 불가"));
    std::fs::write(root.join("db/videos.jsonl"),r#"{"id":"v","source_path":"20260101_103000.wav","ffprobe_ok":true,"audio_codec":"pcm_s16le"}"#).unwrap();
    let html = render(&root, &Moment::parse("2026-01-01 10:30", 0, 1).unwrap()).unwrap();
    assert!(html.contains("영상 트랙이 없는 파일(음성 등) 1개"));
    assert!(!html.contains("1개가 남아 있습니다"));
    // Listed from an image and not probed yet, and a format ffprobe cannot read.
    for probe in [
        "ffprobe skipped",
        "Invalid data found when processing input",
    ] {
        let row = serde_json::json!({"id":"v","source_path":"20260101_103000.avi","ffprobe_ok":false,"ffprobe_error":probe});
        std::fs::write(root.join("db/videos.jsonl"), row.to_string()).unwrap();
        let html = render(&root, &Moment::parse("2026-01-01 10:30", 0, 1).unwrap()).unwrap();
        assert!(html.contains("1개가 남아 있습니다"));
    }
    std::fs::remove_dir_all(root).unwrap();
}
