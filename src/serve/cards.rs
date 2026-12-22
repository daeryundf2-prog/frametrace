//! Memory cards and other removable drives the start screen can offer
//! (`GET /api/cards`), so an examiner who plugs a dashcam card in needs no
//! drive letter. Read-only: volume information and a bounded file count.

use super::*;
use std::collections::HashMap;

/// One mounted removable volume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RemovableVolume {
    pub(crate) root: String,
    pub(crate) label: String,
    pub(crate) serial: u32,
    pub(crate) total_bytes: u64,
    pub(crate) free_bytes: u64,
}

/// What one walk over a card found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CardCount {
    videos: u64,
    newest_unix: u64,
    complete: bool,
}

impl RemovableVolume {
    /// The volume while it stays plugged in.
    fn key(&self) -> String {
        format!("{}{:x}-{:x}", self.root, self.serial, self.total_bytes)
    }

    /// The card with its recordings, which its results are remembered by:
    /// the same card with other recordings on it is another id (dashcams
    /// overwrite in a loop, some write one constant serial). Free space is
    /// no part of it: Windows itself writes to a card it mounts.
    fn id(&self, count: CardCount) -> String {
        let (serial, total) = (self.serial, self.total_bytes);
        if count.complete {
            format!(
                "{serial:x}-{total:x}-{}-{}",
                count.videos, count.newest_unix
            )
        } else {
            format!("{serial:x}-{total:x}-free{:x}", self.free_bytes)
        }
    }
}

/// Bounds of the walk of one card (once per plugging in, on its own thread).
const CARD_MAX_ENTRIES: usize = 200_000;
const CARD_MAX_TIME: Duration = Duration::from_secs(20);

/// Volume key → its count, `None` while it is counted.
type CardCounts = HashMap<String, Option<CardCount>>;
static CARD_COUNTS: Mutex<Option<CardCounts>> = Mutex::new(None);

/// `GET /api/cards` → `{ok, cards: [{id, root, label, total_bytes,
/// video_files, complete}]}`. A card still being counted is left out;
/// `complete: false` = at least that many. The device is never read while
/// the lock is held: a failing card must not hold up the other requests.
pub(crate) fn api_cards() -> String {
    let volumes: Vec<RemovableVolume> = removable_volumes()
        .into_iter()
        .filter(|volume| !holds_frametrace(&volume.root))
        .collect();
    let (body, uncounted) = {
        let mut counts = CARD_COUNTS.lock().unwrap_or_else(|p| p.into_inner());
        cards_json(&volumes, counts.get_or_insert_default())
    };
    for volume in uncounted {
        thread::spawn(move || {
            let count = count_card(Path::new(&volume.root), CARD_MAX_ENTRIES, CARD_MAX_TIME);
            let mut counts = CARD_COUNTS.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(slot) = counts.get_or_insert_default().get_mut(&volume.key()) {
                *slot = Some(count);
            }
        });
    }
    body.to_string()
}

/// Pure part of [`api_cards`]: the body, and the volumes to count now.
/// Forgets the ones that are gone.
fn cards_json(
    volumes: &[RemovableVolume],
    counts: &mut CardCounts,
) -> (serde_json::Value, Vec<RemovableVolume>) {
    counts.retain(|key, _| volumes.iter().any(|volume| volume.key() == *key));
    let mut cards = Vec::new();
    let mut uncounted = Vec::new();
    for volume in volumes {
        match counts.get(&volume.key()) {
            None => {
                counts.insert(volume.key(), None);
                uncounted.push(volume.clone());
            }
            Some(None) => {}
            Some(Some(count)) => cards.push(serde_json::json!({
                "id": volume.id(*count),
                "root": volume.root,
                "label": volume.label,
                "total_bytes": volume.total_bytes,
                "video_files": count.videos,
                "complete": count.complete,
            })),
        }
    }
    (serde_json::json!({ "ok": true, "cards": cards }), uncounted)
}

/// Counts the videos under `root`. A FrameTrace case folder is not entered:
/// its clips and proxies are results, not recordings.
fn count_card(root: &Path, max_entries: usize, max_time: Duration) -> CardCount {
    let deadline = std::time::Instant::now() + max_time;
    let mut count = CardCount {
        videos: 0,
        newest_unix: 0,
        complete: true,
    };
    let mut entries = 0usize;
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        if crate::case_db::case_db_path(&dir).is_file() {
            continue;
        }
        let Ok(read) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in read.flatten() {
            entries += 1;
            if entries > max_entries || std::time::Instant::now() > deadline {
                count.complete = false;
                return count;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_file() && super::system::is_video_name(&entry.path()) {
                count.videos += 1;
                let modified = entry
                    .metadata()
                    .ok()
                    .and_then(|meta| meta.modified().ok())
                    .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |age| age.as_secs());
                count.newest_unix = count.newest_unix.max(modified);
            }
        }
    }
    count
}

/// Whether FrameTrace runs from that drive or keeps its cases there: a
/// working drive, never offered as evidence.
fn holds_frametrace(root: &str) -> bool {
    let exe = std::env::current_exe().ok();
    let (cases, _) = super::jobs::default_case_home();
    [exe, Some(cases)]
        .into_iter()
        .flatten()
        .any(|path| on_drive(root, &path))
}

fn on_drive(root: &str, path: &Path) -> bool {
    let path = crate::util::strip_windows_extended_prefix(path);
    let text = path.to_string_lossy();
    text.get(..root.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(root))
}

/// Whether `path` is the root of a removable drive: the card itself is the
/// evidence, so taking the whole volume needs no warning.
#[cfg(windows)]
pub(crate) fn is_removable_root(path: &Path) -> bool {
    use windows::Win32::Storage::FileSystem::GetDriveTypeW;
    let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let text = crate::util::strip_windows_extended_prefix(&resolved);
    let text = text.to_string_lossy();
    let drive = text.trim_end_matches(['\\', '/', '.']);
    if drive.len() != 2 || !drive.ends_with(':') {
        return false;
    }
    let wide: Vec<u16> = format!("{drive}\\").encode_utf16().chain(Some(0)).collect();
    (unsafe { GetDriveTypeW(windows::core::PCWSTR(wide.as_ptr())) }) == DRIVE_REMOVABLE
}

#[cfg(not(windows))]
pub(crate) fn is_removable_root(_path: &Path) -> bool {
    false
}

/// `DRIVE_REMOVABLE` of `GetDriveTypeW`.
#[cfg(windows)]
const DRIVE_REMOVABLE: u32 = 2;

/// The removable drives that hold a mounted volume. An empty slot of a card
/// reader has a drive letter but no volume, and is left out.
#[cfg(windows)]
fn removable_volumes() -> Vec<RemovableVolume> {
    use windows::Win32::Storage::FileSystem::{
        GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW,
    };
    use windows::Win32::System::Diagnostics::Debug::{
        SEM_FAILCRITICALERRORS, SetThreadErrorMode, THREAD_ERROR_MODE,
    };
    use windows::core::PCWSTR;

    // Without this an empty slot can raise a "no disk in drive" dialog.
    let mut previous = THREAD_ERROR_MODE(0);
    let _ = unsafe { SetThreadErrorMode(SEM_FAILCRITICALERRORS, Some(&mut previous)) };
    let present = unsafe { GetLogicalDrives() };
    let volumes = (0u8..26)
        .filter(|bit| present & (1 << bit) != 0)
        .filter_map(|bit| {
            let root = format!("{}:\\", char::from(b'A' + bit));
            let wide: Vec<u16> = root.encode_utf16().chain(Some(0)).collect();
            let path = PCWSTR(wide.as_ptr());
            if unsafe { GetDriveTypeW(path) } != DRIVE_REMOVABLE {
                return None;
            }
            let mut name = [0u16; 261];
            let mut serial = 0u32;
            unsafe {
                GetVolumeInformationW(path, Some(&mut name), Some(&mut serial), None, None, None)
            }
            .ok()?;
            let (mut total_bytes, mut free_bytes) = (0u64, 0u64);
            unsafe {
                GetDiskFreeSpaceExW(path, None, Some(&mut total_bytes), Some(&mut free_bytes))
            }
            .ok()?;
            let end = name.iter().position(|&unit| unit == 0).unwrap_or(0);
            Some(RemovableVolume {
                root,
                label: String::from_utf16_lossy(&name[..end]),
                serial,
                total_bytes,
                free_bytes,
            })
        })
        .collect();
    let _ = unsafe { SetThreadErrorMode(previous, None) };
    volumes
}

/// Other systems mount cards as folders: nothing is offered there.
#[cfg(not(windows))]
fn removable_volumes() -> Vec<RemovableVolume> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn volume(root: &Path) -> RemovableVolume {
        RemovableVolume {
            root: root.display().to_string(),
            label: "BLACKBOX".into(),
            serial: 0xabc,
            total_bytes: 1000,
            free_bytes: 400,
        }
    }

    #[test]
    fn a_card_is_counted_once_per_plugging_in_and_known_by_its_recordings() {
        let root = std::env::temp_dir().join(format!("ft-cards-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("DCIM/전방")).unwrap();
        std::fs::write(root.join("DCIM/전방/a.MP4"), b"x").unwrap();
        std::fs::write(root.join("DCIM/전방/b.avi"), b"x").unwrap();
        std::fs::write(root.join("setup.txt"), b"x").unwrap();
        // A case kept on the same stick: its clips are no recordings.
        std::fs::create_dir_all(root.join("case/db")).unwrap();
        std::fs::create_dir_all(root.join("case/artifacts/clips")).unwrap();
        std::fs::write(root.join("case/db/case.db"), b"x").unwrap();
        std::fs::write(root.join("case/artifacts/clips/c.mp4"), b"x").unwrap();
        let count = |max| count_card(&root, max, Duration::from_secs(60));

        let mut card = volume(&root);
        let mut counts = CardCounts::new();
        let (body, uncounted) = cards_json(std::slice::from_ref(&card), &mut counts);
        assert_eq!(
            body["cards"],
            serde_json::json!([]),
            "not offered uncounted"
        );
        assert_eq!(uncounted, [card.clone()]);
        let (_, uncounted) = cards_json(std::slice::from_ref(&card), &mut counts);
        assert_eq!(uncounted, [], "one walk, however often it is polled");

        counts.insert(card.key(), Some(count(1000)));
        let (first, _) = cards_json(std::slice::from_ref(&card), &mut counts);
        assert_eq!(first["cards"][0]["video_files"], 2, "{first}");
        assert_eq!(first["cards"][0]["complete"], true);

        // Windows writes to a card it mounts: still the same card.
        card.free_bytes = 300;
        let (same, uncounted) = cards_json(std::slice::from_ref(&card), &mut counts);
        assert_eq!((same, uncounted.len()), (first.clone(), 0));

        // Pulled out, recorded on, plugged in again: another id.
        let (none, _) = cards_json(&[], &mut counts);
        assert_eq!(none["cards"], serde_json::json!([]));
        assert!(counts.is_empty(), "a removed card is forgotten");
        std::fs::write(root.join("DCIM/전방/c.mp4"), b"x").unwrap();
        counts.insert(card.key(), Some(count(1000)));
        let (changed, _) = cards_json(std::slice::from_ref(&card), &mut counts);
        assert_ne!(changed["cards"][0]["id"], first["cards"][0]["id"]);

        assert!(!count(2).complete, "a bounded walk says so");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_drive_frametrace_works_from_is_recognised() {
        assert!(on_drive(
            "E:\\",
            Path::new(r"e:\FrameTrace\frametrace-app.exe")
        ));
        assert!(!on_drive("E:\\", Path::new(r"C:\Users\x\FrameTrace")));
    }
}
