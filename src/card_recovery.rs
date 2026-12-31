//! Deleted videos of the memory card a case was made from: found through the
//! card's own directory entries ([`crate::fatfs`]) and read out into the case
//! at once, because the card will be pulled. The card is only read.

use std::fs;
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::recovery_scan::{RecoveryCandidate, ScanProgress, ScanSummary};
use crate::volume::BlockReader;

/// Starts the `image_path` of a candidate that came from a card: there is no
/// image to read it from later.
pub(crate) const CARD_PREFIX: &str = "메모리카드 ";
/// Left free on the case's drive.
const RESERVE_BYTES: u64 = 1024 * 1024 * 1024;
/// So many failures in a row mean the card is gone.
const MAX_FAILURES_IN_A_ROW: usize = 3;

/// The recordings a walk over a card found.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recordings {
    pub videos: u64,
    pub newest_unix: u64,
    /// The whole card was walked.
    pub complete: bool,
}

/// Bounds of a walk over a card.
pub const WALK_MAX_ENTRIES: usize = 200_000;
pub const WALK_MAX_TIME: Duration = Duration::from_secs(20);

impl Recordings {
    /// Counts the videos under `root`. A FrameTrace case folder is not
    /// entered: its clips and proxies are results, not recordings.
    pub fn on(root: &Path, max_entries: usize, max_time: Duration) -> Self {
        let deadline = Instant::now() + max_time;
        let mut found = Self {
            complete: true,
            ..Self::default()
        };
        let mut entries = 0usize;
        let mut pending = vec![root.to_path_buf()];
        while let Some(dir) = pending.pop() {
            if crate::case_db::case_db_path(&dir).is_file() {
                continue;
            }
            let Ok(read) = fs::read_dir(&dir) else {
                // Unread is not empty: this count tells no card apart.
                found.complete = false;
                continue;
            };
            for entry in read {
                let Ok(entry) = entry else {
                    found.complete = false;
                    continue;
                };
                entries += 1;
                if entries > max_entries || Instant::now() > deadline {
                    found.complete = false;
                    return found;
                }
                let Ok(kind) = entry.file_type() else {
                    found.complete = false;
                    continue;
                };
                if kind.is_dir() {
                    pending.push(entry.path());
                } else if kind.is_file()
                    && crate::tsk::path_has_video_extension(&entry.file_name().to_string_lossy())
                {
                    found.videos += 1;
                    let modified = entry
                        .metadata()
                        .ok()
                        .and_then(|meta| meta.modified().ok())
                        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                        .map_or_else(
                            || {
                                found.complete = false;
                                0
                            },
                            |age| age.as_secs(),
                        );
                    found.newest_unix = found.newest_unix.max(modified);
                }
            }
        }
        found
    }

    /// Whether both walks saw everything and saw different recordings.
    fn differ_from(self, other: Self) -> bool {
        self.complete && other.complete && self != other
    }
}

/// The card a case was made from. Another card, or the same one after it
/// recorded again, must never add its videos to this case.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardSource {
    pub letter: char,
    pub label: String,
    pub serial: u32,
    pub total_bytes: u64,
    /// Dashcams may write one constant serial, so the serial and size alone
    /// do not tell two cards apart.
    pub recordings: Recordings,
}

impl CardSource {
    /// The card in drive `letter`; its recordings are not counted (see
    /// [`Self::with_recordings`]).
    #[cfg(windows)]
    pub fn volume(letter: char) -> std::io::Result<Self> {
        let info = crate::volume::info(letter)?;
        Ok(Self {
            letter,
            label: info.label,
            serial: info.serial,
            total_bytes: info.total_bytes,
            recordings: Recordings::default(),
        })
    }

    /// Counts what is on the card: up to [`WALK_MAX_TIME`].
    pub fn with_recordings(mut self) -> Self {
        self.recordings = Recordings::on(
            Path::new(&format!("{}:\\", self.letter)),
            WALK_MAX_ENTRIES,
            WALK_MAX_TIME,
        );
        self
    }

    /// This card where it is plugged in now, in whichever slot, told by its
    /// volume alone or (`count`) by its recordings too.
    #[cfg(windows)]
    pub fn find(&self, count: bool) -> Result<Self, String> {
        let mut other = None;
        let others = ('A'..='Z').filter(|letter| *letter != self.letter);
        for letter in std::iter::once(self.letter).chain(others) {
            if !crate::volume::is_removable(letter) {
                continue;
            }
            let Ok(mut present) = Self::volume(letter) else {
                continue;
            };
            if count && self.is_same_card(&present) {
                present = present.with_recordings();
                // An incomplete walk must be corroborated by the raw scan.
                present.recordings.complete &= self.recordings.complete;
            }
            if self.is_same_card(&present) {
                return Ok(present);
            }
            other.get_or_insert(present);
        }
        Err(match other {
            Some(present) => format!(
                "지금 꽂힌 카드는 이 케이스를 만들 때의 카드와 다릅니다 (케이스: {}, 지금: {}) — 다른 카드이거나 그 뒤에 녹화한 카드입니다. 새 케이스로 분석하십시오",
                self.describe(),
                present.describe()
            ),
            None => format!(
                "이 케이스의 카드가 꽂혀 있지 않습니다 — {}",
                self.describe()
            ),
        })
    }

    #[cfg(not(windows))]
    pub fn find(&self, _count: bool) -> Result<Self, String> {
        Err(WINDOWS_ONLY.to_string())
    }

    pub fn describe(&self) -> String {
        let (high, low) = (self.serial >> 16, self.serial & 0xFFFF);
        let label = if self.label.is_empty() {
            String::new()
        } else {
            format!("{}, ", self.label)
        };
        format!(
            "{CARD_PREFIX}{}: ({label}일련번호 {high:04X}-{low:04X})",
            self.letter
        )
    }

    fn is_same_card(&self, other: &Self) -> bool {
        self.serial == other.serial
            && self.total_bytes == other.total_bytes
            && !self.recordings.differ_from(other.recordings)
    }
}

fn source_file(case_dir: &Path) -> PathBuf {
    case_dir.join("db").join("card-source.json")
}

pub fn record_source(case_dir: &Path, card: &CardSource) -> Result<(), String> {
    let text = serde_json::to_string(card).map_err(|err| err.to_string())?;
    let path = source_file(case_dir);
    crate::util::write_text(&path, &text)
        .map_err(|err| format!("failed to write {}: {err}", path.display()))
}

/// `None` when the case was not made from a card.
pub fn source_of(case_dir: &Path) -> Option<CardSource> {
    serde_json::from_str(&fs::read_to_string(source_file(case_dir)).ok()?).ok()
}

/// Whether most videos indexed in the case are on the card, by path and size.
fn holds_indexed_videos(case_dir: &Path, live: &[crate::fatfs::Entry]) -> bool {
    let key = |path: &str| {
        let path = path.replace('\\', "/");
        path.split_once(":/")
            .map_or(path.as_str(), |(_, rest)| rest)
            .to_lowercase()
    };
    let on_card: std::collections::HashSet<(String, u64)> = live
        .iter()
        .map(|entry| (key(&entry.card_path()), entry.size))
        .collect();
    let Ok(index) = crate::scan::read_index_rows(case_dir) else {
        return false;
    };
    let rows: Vec<_> = index.rows.iter().filter(|row| !row.stale).collect();
    let found = rows
        .iter()
        .filter(|row| {
            row.size_bytes
                .is_some_and(|size| on_card.contains(&(key(&row.source_path), size)))
        })
        .count();
    found > 0 && found * 2 > rows.len()
}

/// What [`recover_from_card`] did.
#[derive(Debug, Default)]
pub struct CardRecovery {
    pub scan: ScanSummary,
    pub read_out: usize,
    pub failed: usize,
}

/// Opens the case's card and recovers from it. `as_admin` asks Windows for
/// administrator rights; without it a refusal is [`NEEDS_ADMIN`].
#[cfg(windows)]
pub fn recover_case_card(
    case_dir: &Path,
    as_admin: bool,
    progress: Option<&ScanProgress<'_>>,
) -> Result<CardRecovery, String> {
    let card = source_of(case_dir)
        .ok_or("메모리카드로 만든 케이스가 아닙니다")?
        .find(true)?;
    let opened = if as_admin {
        crate::volume::open_volume_as_admin(card.letter)
    } else {
        crate::volume::open_volume(card.letter)
    };
    let reader = opened.map_err(|err| match err.kind() {
        std::io::ErrorKind::PermissionDenied => NEEDS_ADMIN.to_string(),
        _ => format!("{}: {err}", card.describe()),
    })?;
    // Asked again after opening: the opened volume stays this card.
    let card = card.find(true)?;
    recover_from_card(case_dir, reader, &card, progress)
}

#[cfg(not(windows))]
pub fn recover_case_card(
    _case_dir: &Path,
    _as_admin: bool,
    _progress: Option<&ScanProgress<'_>>,
) -> Result<CardRecovery, String> {
    Err(WINDOWS_ONLY.to_string())
}

#[cfg(not(windows))]
const WINDOWS_ONLY: &str =
    "카드 직접 읽기는 Windows에서만 지원합니다 — 카드의 raw 이미지를 만들어 분석하십시오";

const NOT_SEEN: &str = " · 마지막 검사에서는 카드에 보이지 않았습니다";
/// How much of the notes about read-out files a killed run may lose.
const SAVE_EVERY: Duration = Duration::from_secs(10);

pub const NEEDS_ADMIN: &str = "카드에서 삭제된 영상을 찾으려면 Windows 관리자 승인이 필요합니다 — 화면 위의 [승인하고 찾기]를 누르십시오.";

/// Lists the deleted videos of the card in `reader` as candidates and reads
/// out every one that is not overwritten.
pub fn recover_from_card<R: Read + Seek>(
    case_dir: &Path,
    reader: BlockReader<R>,
    card: &CardSource,
    progress: Option<&ScanProgress<'_>>,
) -> Result<CardRecovery, String> {
    if source_of(case_dir).is_some_and(|saved| !saved.is_same_card(card)) {
        return Err("다른 카드이거나 그 뒤에 다시 쓴 카드입니다".into());
    }
    let scanned_unix = crate::util::now_unix()?;
    let name = card.describe();
    let mut volume = crate::fatfs::Volume::open(reader, 0)
        .map_err(|err| format!("{name}: {err} — FAT32·exFAT 카드만 직접 읽을 수 있습니다"))?;
    let mut done = CardRecovery::default();
    done.scan.backend = "fat-native".to_string();
    let (mut candidates, scan) = crate::recovery_scan::native_candidates(
        case_dir,
        &mut volume,
        &name,
        0,
        &mut done.scan,
        progress,
    )?;

    let bytes_of = |runs: &[(u64, u64)]| runs.iter().map(|run| run.1).sum::<u64>();
    let earlier: Vec<RecoveryCandidate> = crate::recovery_scan::checked_candidates(case_dir)?
        .into_iter()
        .filter(|row| row.image_path.starts_with(CARD_PREFIX))
        .collect();
    // Formatted cards of one model look alike from outside; what was found on
    // this one before must still be there.
    let serial = |description: &str| {
        description
            .rsplit_once("일련번호 ")
            .map(|(_, s)| s.to_owned())
    };
    let known = |row: &RecoveryCandidate| {
        earlier
            .iter()
            .any(|old| old.id == row.id && serial(&old.image_path) == serial(&name))
    };
    let matched_recovery = candidates.iter().any(known);
    if !card.recordings.complete {
        let identified =
            matched_recovery || (earlier.is_empty() && holds_indexed_videos(case_dir, &scan.live));
        if !identified {
            return Err("녹화 목록이 불완전하여 동일 카드인지 확인할 수 없습니다".into());
        }
        done.scan.warnings.push(
            "녹화 목록이 불완전합니다. 이전 삭제 영상 또는 색인된 영상과 대조했습니다".into(),
        );
    }
    if !earlier.is_empty() && !matched_recovery {
        return Err(format!(
            "{name}: 이 케이스에서 전에 찾은 삭제 영상이 이 카드에는 하나도 없습니다 — 다른 카드이거나 그 뒤에 다시 쓴 카드입니다. 새 케이스로 분석하십시오"
        ));
    }
    // What was read out stays as it was then, and no row an examiner may have
    // marked disappears because the card no longer shows it.
    for mut old in earlier {
        let read_out = case_dir.join(&old.preview_path).is_file();
        match candidates.iter_mut().find(|row| row.id == old.id) {
            Some(row) if read_out => {
                if let Some(note) = old.note.strip_suffix(NOT_SEEN) {
                    old.note.truncate(note.len());
                }
                *row = old;
            }
            Some(_) => {}
            None => {
                if !read_out {
                    old.byte_runs.clear();
                }
                if !old.note.ends_with(NOT_SEEN) {
                    old.note.push_str(NOT_SEEN);
                }
                candidates.push(old);
            }
        }
    }
    // Whole ones first, should the space or the card give out.
    candidates.sort_by_key(|row| row.grade != "intact");
    // Listed before the first copy: a cancelled run leaves no file unexplained.
    crate::recovery_scan::write_candidates(case_dir, scanned_unix, &candidates)?;
    let total: u64 = candidates
        .iter()
        .filter(|row| row.grade != "overwritten")
        .map(|row| bytes_of(&row.byte_runs))
        .sum();
    let mut read = 0u64;
    let mut failures_in_a_row = 0;
    let mut no_space = 0usize;
    let mut unvalidated = None;
    let mut saved = Instant::now();
    for index in 0..candidates.len() {
        if saved.elapsed() > SAVE_EVERY {
            crate::recovery_scan::write_candidates(case_dir, scanned_unix, &candidates)?;
            saved = Instant::now();
        }
        let row = &mut candidates[index];
        let bytes = bytes_of(&row.byte_runs);
        if row.grade == "overwritten" || bytes == 0 {
            continue;
        }
        let target = case_dir.join(&row.preview_path);
        if target.is_file() {
            crate::recovery_scan::verify_preview(case_dir, row, &target)?;
            read += bytes;
            continue; // read out by an earlier run on this card
        }
        if failures_in_a_row >= MAX_FAILURES_IN_A_ROW {
            done.failed += 1;
            continue;
        }
        if crate::diskspace::ensure_available(case_dir, bytes + RESERVE_BYTES, "card").is_err() {
            no_space += 1;
            continue;
        }
        let worn_before = volume.reader().unreadable_bytes();
        let runs = row.byte_runs.clone();
        let mut copy = |runs: &[(u64, u64)], sink: &mut dyn std::io::Write| {
            let before = volume.reader().unreadable_bytes();
            let written = volume.copy_runs(runs, sink)?;
            Ok((written, volume.reader().unreadable_bytes() - before))
        };
        let frames = crate::recovery_scan::frame_kind(row);
        let copied = if row.source == crate::recovery_scan::SOURCE_FAT_ENTRY {
            crate::recovery_scan::publish_fat_entry(case_dir, row, &target, &mut |sink| {
                copy(&runs, sink)
            })
        } else if frames.is_some() {
            crate::recovery_scan::read_native_frames(case_dir, row, &target, &mut copy)
        } else {
            crate::recovery_scan::read_native_region(case_dir, row, &target, &mut copy)
        };
        if let Err(err) = copied {
            failures_in_a_row += 1;
            done.failed += 1;
            done.scan.warnings.push(format!("{}: {err}", row.name));
            continue;
        }
        failures_in_a_row = 0;
        read += bytes;
        let worn = volume.reader().unreadable_bytes() - worn_before;
        if worn > 0 {
            row.note.push_str(&format!(
                " · 카드에서 읽히지 않은 {worn}바이트는 0으로 채웠습니다"
            ));
        }
        if let Some(kind) = frames {
            // Now, while the healthy videos of the card can lend their header.
            let raw = target.with_extension("raw");
            if let Err(err) = crate::video_repair::rebuild_frames(
                case_dir,
                Some((&row.image_path, row.partition_offset)),
                &raw,
                kind,
                &target,
            ) {
                done.failed += 1;
                done.scan.warnings.push(format!(
                    "{}: 헤더 없는 영상을 재생용 파일로 만들지 못했습니다 — 꺼낸 데이터는 {}에 있습니다: {err}",
                    row.name,
                    raw.display()
                ));
                continue;
            }
            done.read_out += 1;
            continue; // checked by the rebuild
        }
        done.read_out += 1;
        if !row.size_exact
            && let Ok(meta) = fs::metadata(&target)
        {
            row.size_bytes = meta.len();
            row.size_exact = true;
        }
        if let Err(err) = crate::validation::validate_artifact(
            case_dir,
            &target.to_string_lossy(),
            &crate::validation::ValidationOptions::default(),
        ) {
            unvalidated.get_or_insert(err);
        }
        if let Some(progress) = progress {
            progress(read, total);
        }
    }
    if no_space > 0 {
        done.scan.warnings.push(format!(
            "저장 공간이 부족해 삭제 영상 {no_space}개를 꺼내지 못했습니다 — 공간을 비운 뒤 카드를 꽂은 채 '삭제 영상 찾기'를 다시 실행하십시오"
        ));
    }
    if let Some(err) = unvalidated {
        done.scan.warnings.push(format!(
            "꺼낸 영상의 재생 확인(ffprobe)을 하지 못했습니다: {err}"
        ));
    }
    crate::recovery_scan::publish_native(
        case_dir,
        scanned_unix,
        &volume,
        (&name, 0),
        &candidates,
        &scan,
        &mut done.scan,
    )?;
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fatfs::tests::{fat32_scenario, sha256_hex};
    use std::io::Cursor;

    fn card() -> CardSource {
        CardSource {
            letter: 'E',
            label: "BLACKBOX".into(),
            serial: 0x0ABC_1234,
            total_bytes: 64_000_000_000,
            recordings: Recordings {
                videos: 12,
                newest_unix: 1_797_000_000,
                complete: true,
            },
        }
    }

    fn new_case(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ft-card-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("db/filesystem")).unwrap();
        fs::create_dir_all(dir.join("evidence/logs")).unwrap();
        dir
    }

    #[test]
    fn deleted_videos_are_in_the_case_when_the_card_is_gone() {
        let case = new_case("recover");
        let scenario = fat32_scenario();
        let len = scenario.image.len() as u64;
        let reader = BlockReader::new(Cursor::new(scenario.image.clone()), len);
        let done = recover_from_card(&case, reader, &card(), None).unwrap();
        assert_eq!((done.scan.intact, done.scan.overwritten), (2, 1));
        assert_eq!((done.read_out, done.failed), (2, 0));

        // The card is pulled: only the case is left to read from.
        let rows = crate::recovery_scan::latest_candidates(&case);
        let row = |name: &str| rows.iter().find(|row| row.name == name).unwrap();
        let whole = row("DELETED_CONTIG.MP4");
        let bytes = fs::read(case.join(&whole.preview_path)).unwrap();
        assert_eq!(sha256_hex(&bytes), sha256_hex(&scenario.contiguous));
        assert_eq!(
            whole.image_path,
            "메모리카드 E: (BLACKBOX, 일련번호 0ABC-1234)"
        );
        let lost = row("REUSED_FIRST.MP4");
        assert!(
            !case.join(&lost.preview_path).exists(),
            "nothing is made up"
        );
        let log = fs::read_to_string(case.join("evidence/logs/tsk-audit.jsonl")).unwrap();
        assert_eq!(log.matches("recover-fat-entry").count(), 2);
        assert!(log.contains(&sha256_hex(&scenario.contiguous)));
        let _ = fs::remove_dir_all(case);
    }

    #[test]
    fn the_card_of_a_case_is_remembered_and_told_from_another() {
        let case = new_case("source");
        assert_eq!(source_of(&case), None);
        record_source(&case, &card()).unwrap();
        assert_eq!(source_of(&case), Some(card()));
        let is_same = |change: &dyn Fn(&mut CardSource)| {
            let mut present = card();
            change(&mut present);
            card().is_same_card(&present)
        };
        assert!(is_same(&|now| now.letter = 'F'), "another slot, same card");
        assert!(!is_same(&|now| now.serial = 7));
        // One model of card, formatted by one dashcam: only the recordings
        // tell them apart.
        assert!(!is_same(&|now| now.recordings.videos = 13));
        assert!(!is_same(&|now| now.recordings.newest_unix += 60));
        // A card too large to walk is not refused for that.
        assert!(is_same(&|now| now.recordings = Recordings::default()));
        let _ = fs::remove_dir_all(case);
    }

    fn run_on(case: &Path, image: &[u8]) -> Result<CardRecovery, String> {
        let reader = BlockReader::new(Cursor::new(image.to_vec()), image.len() as u64);
        recover_from_card(case, reader, &card(), None)
    }

    /// The first folder slot now holds another recording of the same name;
    /// the second file is still there.
    #[test]
    fn a_later_recording_never_takes_the_place_of_one_read_out_before() {
        use crate::fatfs::tests::{Fat32Builder, mp4_bytes};
        let card_with = |seed: u32| {
            let mut fat = Fat32Builder::new(8, 70_000);
            let kept = fat.add_file(2, "REC000.MP4", &mp4_bytes(9, 30_000));
            let file = fat.add_file(2, "REC001.MP4", &mp4_bytes(seed, 40_000 + seed as usize));
            fat.delete(&kept, false);
            fat.delete(&file, false);
            fat.build()
        };
        let case = new_case("again");
        assert_eq!(run_on(&case, &card_with(1)).unwrap().read_out, 2);
        let first = crate::recovery_scan::latest_candidates(&case);
        let first = first.iter().find(|row| row.name == "REC001.MP4").unwrap();
        assert_eq!(run_on(&case, &card_with(1)).unwrap().read_out, 0);
        assert_eq!(run_on(&case, &card_with(2)).unwrap().read_out, 1);
        let rows = crate::recovery_scan::latest_candidates(&case);
        assert_eq!(rows.len(), 3, "{rows:?}");
        for row in rows.iter().filter(|row| row.name == "REC001.MP4") {
            let seed = if row.id == first.id { 1 } else { 2 };
            let bytes = fs::read(case.join(&row.preview_path)).unwrap();
            assert!(
                bytes == mp4_bytes(seed, 40_000 + seed as usize),
                "{}",
                row.id
            );
            assert_eq!(row.note.ends_with(NOT_SEEN), seed == 1);
        }
        // Back on the card: the row no longer says it is gone.
        run_on(&case, &card_with(1)).unwrap();
        let rows = crate::recovery_scan::latest_candidates(&case);
        let again = rows.iter().find(|row| row.id == first.id).unwrap();
        assert!(!again.note.contains(NOT_SEEN), "{}", again.note);
        let _ = fs::remove_dir_all(case);
    }

    /// Two formatted cards of one model: nothing but the data differs.
    #[test]
    fn a_card_without_anything_found_before_is_refused() {
        use crate::fatfs::tests::{Fat32Builder, mp4_bytes};
        let card_with = |seed: u32| {
            let mut fat = Fat32Builder::new(8, 70_000);
            let file = fat.add_file(2, "REC001.MP4", &mp4_bytes(seed, 40_000 + seed as usize));
            fat.delete(&file, false);
            fat.build()
        };
        let case = new_case("other-card");
        run_on(&case, &card_with(1)).unwrap();
        let before = crate::recovery_scan::latest_candidates(&case);
        let refused = run_on(&case, &card_with(2)).unwrap_err();
        assert!(refused.contains("다른 카드"), "{refused}");
        assert_eq!(crate::recovery_scan::latest_candidates(&case), before);
        let _ = fs::remove_dir_all(case);
    }

    /// The mdat header survived, ftyp and moov did not: footage without a
    /// header, not an MP4 that cannot play.
    #[test]
    fn frames_behind_a_lone_mdat_header_are_not_hidden_by_it() {
        use crate::fatfs::tests::Fat32Builder;
        let mut nals = Vec::new();
        let mut nal = |bytes: &[u8]| {
            nals.extend((bytes.len() as u32).to_be_bytes());
            nals.extend(bytes);
        };
        nal(&[0x67, 0x42, 0, 0x1E, 0xD8, 0x80, 0x80]);
        nal(&[0x68, 0x80, 0x80]);
        for n in 0..40 {
            let mut slice = if n == 0 {
                vec![0x65, 0xB8]
            } else {
                vec![0x41, 0xE0]
            };
            slice.extend([0x55; 900]);
            nal(&slice);
        }
        let mut file = (nals.len() as u32 + 8).to_be_bytes().to_vec();
        file.extend(b"mdat");
        file.extend(&nals);
        let mut fat = Fat32Builder::new(8, 70_000);
        let folder = fat.mkdir(2, "DCIM").0;
        let lost = fat.add_file(folder, "REC001.MP4", &file);
        fat.delete(&lost, false);
        fat.clear_dir(folder);
        let case = new_case("lone-mdat");
        run_on(&case, &fat.build()).unwrap();
        let rows = crate::recovery_scan::latest_candidates(&case);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].signature.as_deref(), Some("h264-frames"));
        let raw = case.join(&rows[0].preview_path).with_extension("raw");
        assert!(fs::read(raw).unwrap() == nals);
        let _ = fs::remove_dir_all(case);
    }

    #[test]
    #[ignore = "requires FRAMETRACE_IT=1 and ffmpeg with libx265 / ffprobe"]
    fn headerless_hevc_keeps_its_codec_in_candidates_and_repair_log() {
        use crate::fatfs::tests::Fat32Builder;
        assert_eq!(std::env::var("FRAMETRACE_IT").as_deref(), Ok("1"));
        let case = new_case("hevc");
        let source = case.join("source.mp4");
        let status = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-f", "lavfi", "-i"])
            .arg("testsrc2=s=160x120:r=15:d=3")
            .args(["-c:v", "libx265", "-x265-params"])
            .arg("repeat-headers=1:pools=none:frame-threads=1:log-level=error")
            .arg(&source)
            .status()
            .unwrap();
        assert!(status.success());
        let data = fs::read(source).unwrap();
        let at = data.windows(4).position(|b| b == b"mdat").unwrap();
        let size = u32::from_be_bytes(data[at - 4..at].try_into().unwrap()) as usize;
        let nals = &data[at + 4..at - 4 + size];
        let mut fat = Fat32Builder::new(1, 66_000);
        let folder = fat.mkdir(2, "DCIM").0;
        let lost = fat.add_file(folder, "REC001.MP4", nals);
        fat.delete(&lost, false);
        fat.clear_dir(folder);
        let done = run_on(&case, &fat.build()).unwrap();
        let rows = crate::recovery_scan::latest_candidates(&case);
        let row = rows.iter().find(|row| row.grade == "frames").unwrap();
        let preview = case.join(&row.preview_path);
        let lane =
            crate::audit::read_lane_rows(&case.join("evidence/logs/tsk-audit.jsonl")).unwrap();
        let repair = &lane
            .usable()
            .find(|r| r.value["event"] == "repair-video")
            .unwrap_or_else(|| panic!("{:?}", done.scan.warnings))
            .value;
        assert!(fs::read(preview.with_extension("raw")).unwrap() == nals);
        assert_eq!(row.signature.as_deref(), Some("h265-frames"));
        assert_eq!(repair["method"], "h265-frames-rebuild");
        assert_eq!(repair["codec"], "hevc");
        fs::remove_dir_all(case).unwrap();
    }

    /// A complete MP4 box chain around `len` bytes of footage.
    fn boxed_mp4(seed: u32, len: usize) -> Vec<u8> {
        let mut mp4 = b"\0\0\0\x18ftypisom\0\0\x02\0isommp42".to_vec();
        mp4.extend((len as u32 + 8).to_be_bytes());
        mp4.extend(b"mdat");
        mp4.extend(crate::fatfs::tests::pattern(seed, len));
        mp4.extend(b"\0\0\0\x10moov\0\0\0\x08free");
        mp4
    }

    /// No directory entry names them any more: found in the free space, read
    /// out whole, and once.
    #[test]
    fn videos_without_a_directory_entry_come_from_the_free_space() {
        use crate::fatfs::tests::Fat32Builder;
        let (gone, listed) = (boxed_mp4(1, 90_000), boxed_mp4(2, 70_000));
        let mut fat = Fat32Builder::new(8, 70_000);
        let folder = fat.mkdir(2, "DCIM").0;
        let lost = fat.add_file(folder, "REC001.MP4", &gone);
        fat.delete(&lost, false);
        fat.clear_dir(folder);
        let known = fat.add_file(2, "REC002.MP4", &listed);
        fat.delete(&known, false);
        let image = fat.build();
        let case = new_case("free-space");
        let run = || {
            let len = image.len() as u64;
            let reader = BlockReader::new(Cursor::new(image.clone()), len);
            recover_from_card(&case, reader, &card(), None).unwrap()
        };
        let done = run();
        assert_eq!(
            (done.read_out, done.failed),
            (2, 0),
            "{:?}",
            done.scan.warnings
        );
        assert_eq!((done.scan.deleted_entries, done.scan.carved), (1, 1));
        let rows = crate::recovery_scan::latest_candidates(&case);
        let bytes = |source: &str| {
            let row = rows.iter().find(|row| row.source == source).unwrap();
            assert!(row.size_exact);
            fs::read(case.join(&row.preview_path)).unwrap()
        };
        assert!(bytes("unallocated") == gone);
        assert!(bytes(crate::recovery_scan::SOURCE_FAT_ENTRY) == listed);
        assert_eq!(run().read_out, 0);
        assert_eq!(crate::recovery_scan::latest_candidates(&case).len(), 2);
        let _ = fs::remove_dir_all(case);
    }
    #[test]
    fn redo_incomplete_card() {
        let root = new_case("incomplete");
        let mut present = card();
        present.recordings.complete = false;
        let image = fat32_scenario().image;
        let len = image.len() as u64;
        assert!(
            recover_from_card(
                &root,
                BlockReader::new(Cursor::new(image), len),
                &present,
                None
            )
            .is_err()
        );
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn card_slot_and_partial_walk_preserve_recovered_ids() {
        let root = new_case("slot");
        let image = fat32_scenario().image;
        let run = |c: &CardSource| {
            recover_from_card(
                &root,
                BlockReader::new(Cursor::new(&image), image.len() as u64),
                c,
                None,
            )
        };
        run(&card()).unwrap();
        let previous = crate::recovery_scan::latest_candidates(&root);
        let mut present = card();
        present.letter = 'F';
        run(&present).unwrap();
        present.recordings.complete = false;
        let done = run(&present).unwrap();
        assert!(done.scan.warnings.iter().any(|w| w.contains("불완전")));
        assert_eq!(done.read_out, 0);
        let ids =
            |rows: &[RecoveryCandidate]| rows.iter().map(|r| r.id.clone()).collect::<Vec<_>>();
        assert_eq!(
            ids(&previous),
            ids(&crate::recovery_scan::latest_candidates(&root))
        );
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn first_partial_walk_is_corroborated_by_the_index() {
        let image = fat32_scenario().image;
        let mut partial = card();
        partial.recordings.complete = false;
        for (tag, name, accepted) in [
            ("own", "LIVE_VIDEO.MP4", true),
            ("other", "OTHER.MP4", false),
        ] {
            let root = new_case(&format!("first-{tag}"));
            record_source(&root, &partial).unwrap();
            fs::write(
                root.join("db/videos.jsonl"),
                serde_json::json!({"id":"vid_000001","source_path":format!("E:\\{name}"),"size_bytes":3 * 512 + 100}).to_string(),
            )
            .unwrap();
            let reader = BlockReader::new(Cursor::new(&image), image.len() as u64);
            let done = recover_from_card(&root, reader, &partial, None);
            assert_eq!(done.is_ok(), accepted, "{tag}: {:?}", done.err());
            fs::remove_dir_all(root).unwrap();
        }
    }
}
