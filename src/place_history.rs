//! Which files used the same place of a volume, one after the other.
//!
//! A dashcam deletes its oldest recordings and writes new ones over them,
//! while the directory keeps the names, sizes and start clusters of many of
//! the deleted ones. Lined up by the recorder's own modification times they
//! tell which recordings took a deleted video's place, and which one a piece
//! of old footage may come from. Entries that were themselves replaced leave
//! no trace, so a history names what is recorded, not everything that was.

use serde::{Deserialize, Serialize};

/// Occupants kept per candidate: a busy place can have dozens.
const MAX_OCCUPANTS: usize = 12;

/// One file that used (part of) the place.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Occupant {
    pub card_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified: Option<String>,
    /// Clusters it shares with the place.
    pub units: u64,
    /// It is on the volume now; otherwise it was deleted, too.
    pub live: bool,
    /// The place was set aside for it, but its entry records no byte written.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reserved: bool,
}

struct Extent {
    start: u64,
    end: u64,
    file: usize,
}

struct File {
    card_path: String,
    modified: Option<String>,
    live: bool,
    reserved: bool,
}

/// The recorded extents of a volume's files (reader byte offsets).
#[derive(Default)]
pub struct PlaceHistory {
    files: Vec<File>,
    extents: Vec<Extent>,
    /// Highest end among the extents up to each index.
    reach: Vec<u64>,
    cluster: u64,
}

/// What became of a deleted file's place.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Replaced {
    /// Later recordings in the order they were written, the present ones last.
    pub by: Vec<Occupant>,
    /// Clusters held by a live file whose time is not later: either the
    /// deleted file was not stored in one piece or the clock was changed.
    pub unordered_units: u64,
    /// Occupants left out of the list, the oldest ones.
    pub omitted: usize,
}

impl PlaceHistory {
    pub fn new(cluster: u64) -> Self {
        PlaceHistory {
            cluster: cluster.max(1),
            ..PlaceHistory::default()
        }
    }

    /// Adds a file by the runs it occupies.
    pub fn add(&mut self, path: &str, modified: Option<&str>, live: bool, runs: &[(u64, u64)]) {
        self.push(path, modified, live, false, runs);
    }

    /// Adds a deleted file by the place set aside for it although its entry
    /// records nothing written: it may own footage found there, but is no
    /// evidence that it replaced another file.
    pub fn add_reserved(&mut self, path: &str, modified: Option<&str>, run: (u64, u64)) {
        self.push(path, modified, false, true, &[run]);
    }

    fn push(
        &mut self,
        path: &str,
        modified: Option<&str>,
        live: bool,
        reserved: bool,
        runs: &[(u64, u64)],
    ) {
        let file = self.files.len();
        self.files.push(File {
            card_path: path.to_string(),
            modified: modified.map(str::to_string),
            live,
            reserved,
        });
        self.extents.extend(
            runs.iter()
                .filter(|(_, bytes)| *bytes > 0)
                .map(|&(start, bytes)| Extent {
                    start,
                    // A damaged 64-bit size must not wrap the end below the start.
                    end: start.saturating_add(bytes),
                    file,
                }),
        );
    }

    /// Sorts the extents; call once after the last [`PlaceHistory::add`].
    pub fn finish(mut self) -> Self {
        self.extents.sort_by_key(|extent| extent.start);
        let mut reach = 0;
        self.reach = self
            .extents
            .iter()
            .map(|extent| {
                reach = reach.max(extent.end);
                reach
            })
            .collect();
        self
    }

    /// Bytes each file shares with the runs `(start, bytes)`, as (file, bytes).
    fn overlapping(&self, runs: &[(u64, u64)]) -> Vec<(usize, u64)> {
        let mut shared = std::collections::BTreeMap::<usize, u64>::new();
        for &(start, bytes) in runs {
            let end = start.saturating_add(bytes);
            let upto = self.extents.partition_point(|extent| extent.start < end);
            for index in (0..upto).rev() {
                if self.reach[index] <= start {
                    break;
                }
                let extent = &self.extents[index];
                if extent.end > start {
                    let both = extent.end.min(end) - extent.start.max(start);
                    let total = shared.entry(extent.file).or_default();
                    *total = total.saturating_add(both);
                }
            }
        }
        shared.into_iter().collect()
    }

    fn occupant(&self, file: usize, bytes: u64) -> Occupant {
        let file = &self.files[file];
        Occupant {
            card_path: file.card_path.clone(),
            modified: file.modified.clone(),
            units: bytes.div_ceil(self.cluster),
            live: file.live,
            reserved: file.reserved,
        }
    }

    /// The later files recorded in the place of a deleted file that was
    /// last written at modified.
    pub fn replaced(&self, start: u64, bytes: u64, modified: Option<&str>) -> Replaced {
        let mut out = Replaced::default();
        let Some(modified) = modified else {
            return out;
        };
        for (file, shared) in self.overlapping(&[(start, bytes)]) {
            let occupant = self.occupant(file, shared);
            if occupant.reserved {
                continue;
            }
            let later = occupant
                .modified
                .as_deref()
                .is_some_and(|at| clock(at) > clock(modified));
            if later {
                out.by.push(occupant);
            } else if occupant.live {
                out.unordered_units += occupant.units;
            }
        }
        out.by.sort_by(|a, b| {
            let key = |o: &Occupant| (o.live, o.modified.as_deref().map(clock).map(str::to_string));
            key(a).cmp(&key(b))
        });
        out.omitted = out.by.len().saturating_sub(MAX_OCCUPANTS);
        out.by.drain(..out.omitted);
        out
    }

    /// The deleted files recorded where a piece of old footage lies (its
    /// runs of reader bytes, which skip what other files hold), newest first;
    /// those that only had the place set aside come last.
    pub fn former(&self, runs: &[(u64, u64)]) -> Vec<Occupant> {
        let mut found: Vec<Occupant> = self
            .overlapping(runs)
            .into_iter()
            .map(|(file, shared)| self.occupant(file, shared))
            .filter(|occupant| !occupant.live)
            .collect();
        found.sort_by(|a, b| (a.reserved, &b.modified).cmp(&(b.reserved, &a.modified)));
        found.truncate(MAX_OCCUPANTS);
        found
    }
}

/// The recorder's own clock reading, without a zone some entries state.
fn clock(stamp: &str) -> &str {
    stamp.get(..19).unwrap_or(stamp)
}

/// name, name, ... with the present ones marked.
pub fn names(occupants: &[Occupant]) -> String {
    occupants
        .iter()
        .map(|occupant| {
            let name = occupant
                .card_path
                .rsplit('/')
                .next()
                .unwrap_or(&occupant.card_path);
            if occupant.live {
                format!("{name}(현재 있음)")
            } else if occupant.reserved {
                format!("{name}(기록된 길이 0)")
            } else {
                name.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" → ")
}

#[cfg(test)]
mod tests {
    use super::*;

    const C: u64 = 1000;

    fn at(minute: u32) -> String {
        format!("2026-01-01 10:{minute:02}:00")
    }

    /// A ring of three generations, offset against each other, plus a file
    /// that was there before all of them.
    fn ring() -> PlaceHistory {
        let mut history = PlaceHistory::new(C);
        history.add("n/first.avi", Some(&at(1)), false, &[(10 * C, 10 * C)]);
        history.add("n/second-a.avi", Some(&at(20)), false, &[(5 * C, 10 * C)]);
        history.add("n/second-b.avi", Some(&at(21)), false, &[(15 * C, 10 * C)]);
        history.add("n/third.avi", Some(&at(40)), true, &[(12 * C, 30 * C)]);
        history.add("old/keep.avi", Some(&at(0)), true, &[(10 * C, 2 * C)]);
        history.finish()
    }

    #[test]
    fn later_recordings_are_named_in_order_and_older_files_are_not_blamed() {
        let replaced = ring().replaced(10 * C, 10 * C, Some(&at(1)));
        let list: Vec<(&str, u64, bool)> = replaced
            .by
            .iter()
            .map(|o| (o.card_path.as_str(), o.units, o.live))
            .collect();
        assert_eq!(
            list,
            [
                ("n/second-a.avi", 5, false),
                ("n/second-b.avi", 5, false),
                ("n/third.avi", 8, true)
            ]
        );
        assert_eq!(replaced.unordered_units, 2);
    }

    /// A camera whose clock fell back to its first day still overwrote: the
    /// order is not known, and nothing is said about it.
    #[test]
    fn a_reset_clock_and_a_stated_zone_order_nothing() {
        let mut history = PlaceHistory::new(C);
        history.add("a.avi", Some("2000-01-01 00:00:10"), true, &[(0, 5 * C)]);
        history.add(
            "b.avi",
            Some("2026-01-01 10:01:00 +09:00"),
            false,
            &[(0, 5 * C)],
        );
        let replaced = history.finish().replaced(0, 5 * C, Some(&at(1)));
        assert!(replaced.by.is_empty(), "{replaced:?}");
        assert_eq!(replaced.unordered_units, 5);
    }

    #[test]
    fn a_file_with_nothing_written_may_own_footage_but_replaced_nothing() {
        let mut history = PlaceHistory::new(C);
        history.add("old.avi", Some(&at(1)), false, &[(0, 5 * C)]);
        history.add_reserved("new.tmp", Some(&at(9)), (0, 10 * C));
        let history = history.finish();
        assert_eq!(
            history.replaced(0, 5 * C, Some(&at(1))),
            Replaced::default()
        );
        assert_eq!(
            names(&history.former(&[(0, C)])),
            "old.avi → new.tmp(기록된 길이 0)"
        );
        assert_eq!(history.former(&[(7 * C, C)])[0].card_path, "new.tmp");
    }

    #[test]
    fn without_a_time_nothing_is_claimed() {
        assert_eq!(ring().replaced(10 * C, 10 * C, None), Replaced::default());
    }

    #[test]
    fn old_footage_names_the_deleted_files_of_its_place_newest_first() {
        let former = ring().former(&[(16 * C, C)]);
        let names: Vec<&str> = former.iter().map(|o| o.card_path.as_str()).collect();
        assert_eq!(names, ["n/second-b.avi", "n/first.avi"]);
    }
}
