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

impl RemovableVolume {
    /// The card with its present contents: the same card with other
    /// recordings on it is another id (dashcams overwrite in a loop).
    fn id(&self) -> String {
        format!(
            "{:08x}-{:x}-{:x}",
            self.serial, self.total_bytes, self.free_bytes
        )
    }
}

/// Bounds of the video count of one card (it runs once per card).
const CARD_MAX_ENTRIES: usize = 20_000;
const CARD_MAX_TIME: Duration = Duration::from_millis(1_500);

/// Card id → `(video files, whole card counted)`, for the cards plugged in.
type CardCounts = HashMap<String, (u64, bool)>;
static CARD_COUNTS: Mutex<Option<CardCounts>> = Mutex::new(None);

/// `GET /api/cards` → `{ok, cards: [{id, root, label, total_bytes,
/// video_files, complete}]}`. `complete: false` = at least that many.
pub(crate) fn api_cards() -> String {
    let mut counts = CARD_COUNTS.lock().unwrap_or_else(|p| p.into_inner());
    cards_json(&removable_volumes(), counts.get_or_insert_default()).to_string()
}

/// Pure part of [`api_cards`]: counts each new card once and forgets the
/// ones that are gone.
pub(crate) fn cards_json(
    volumes: &[RemovableVolume],
    counts: &mut CardCounts,
) -> serde_json::Value {
    counts.retain(|id, _| volumes.iter().any(|volume| volume.id() == *id));
    let cards: Vec<serde_json::Value> = volumes
        .iter()
        .map(|volume| {
            let id = volume.id();
            let (videos, complete) = *counts.entry(id.clone()).or_insert_with(|| {
                super::system::count_videos(
                    Path::new(&volume.root),
                    CARD_MAX_ENTRIES,
                    CARD_MAX_TIME,
                )
            });
            serde_json::json!({
                "id": id,
                "root": volume.root,
                "label": volume.label,
                "total_bytes": volume.total_bytes,
                "video_files": videos,
                "complete": complete,
            })
        })
        .collect();
    serde_json::json!({ "ok": true, "cards": cards })
}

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
    /// `DRIVE_REMOVABLE` of `GetDriveTypeW`.
    const REMOVABLE: u32 = 2;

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
            if unsafe { GetDriveTypeW(path) } != REMOVABLE {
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

    #[test]
    fn a_card_is_counted_once_and_again_after_its_contents_changed() {
        let root = std::env::temp_dir().join(format!("ft-cards-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("DCIM/전방")).unwrap();
        std::fs::write(root.join("DCIM/전방/a.MP4"), b"x").unwrap();
        std::fs::write(root.join("DCIM/전방/b.avi"), b"x").unwrap();
        std::fs::write(root.join("setup.txt"), b"x").unwrap();
        let mut volume = RemovableVolume {
            root: root.display().to_string(),
            label: "BLACKBOX".into(),
            serial: 0xabc,
            total_bytes: 1000,
            free_bytes: 400,
        };
        let mut counts = CardCounts::new();
        let first = cards_json(std::slice::from_ref(&volume), &mut counts);
        assert_eq!(first["cards"][0]["video_files"], 2, "{first}");
        assert_eq!(first["cards"][0]["complete"], true);
        assert_eq!(first["cards"][0]["label"], "BLACKBOX");

        // Polled again: the walk is not repeated.
        std::fs::write(root.join("DCIM/전방/c.mp4"), b"x").unwrap();
        let again = cards_json(std::slice::from_ref(&volume), &mut counts);
        assert_eq!(again, first);

        // New recordings change the free space, hence the id.
        volume.free_bytes = 300;
        let changed = cards_json(std::slice::from_ref(&volume), &mut counts);
        assert_ne!(changed["cards"][0]["id"], first["cards"][0]["id"]);
        assert_eq!(changed["cards"][0]["video_files"], 3);

        assert_eq!(cards_json(&[], &mut counts)["cards"], serde_json::json!([]));
        assert!(counts.is_empty(), "a removed card is forgotten");
        let _ = std::fs::remove_dir_all(&root);
    }
}
