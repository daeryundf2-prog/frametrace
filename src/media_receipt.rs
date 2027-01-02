//! Review derivatives may be used while the original drive is detached.
//! A stamp is a cache key, never a substitute for hashing evidence for export.
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
};

pub(crate) use crate::scan::observed_file as stamp;

// Covers old receipts without a stamp and repeated Range requests. Keep
// this separate from audit::digest_file, which must always read the file.
static RECENT: LazyLock<Mutex<HashMap<PathBuf, (String, String)>>> =
    LazyLock::new(Default::default);

pub(crate) fn review_digest(path: &Path) -> Result<String, String> {
    let Some(before) = stamp(path) else {
        return crate::audit::digest_file(path);
    };
    if let Some((saved, hash)) = RECENT.lock().unwrap_or_else(|e| e.into_inner()).get(path)
        && *saved == before
    {
        return Ok(hash.clone());
    }
    let hash = crate::audit::digest_file(path)?;
    if stamp(path).as_ref() != Some(&before) {
        return Err(format!("{} changed while hashing", path.display()));
    }
    let mut entries = RECENT.lock().unwrap_or_else(|e| e.into_inner());
    if entries.len() >= 4096 {
        entries.clear();
    }
    entries.insert(path.to_owned(), (before, hash.clone()));
    Ok(hash)
}

pub(crate) fn matches(path: &Path, digest: &str, saved: Option<&str>) -> bool {
    saved.is_some_and(|s| stamp(path).as_deref() == Some(s))
        || review_digest(path).is_ok_and(|actual| actual.eq_ignore_ascii_case(digest))
}

// One snapshot per viewer load, shared by thumbnails and proxies. A drive
// reconnected between loads must immediately be checked again.
#[derive(Default)]
pub(crate) struct ReviewSources {
    seen: HashMap<PathBuf, Result<std::fs::Metadata, std::io::ErrorKind>>,
    legacy: bool,
    offline: bool,
}

impl ReviewSources {
    fn metadata(&mut self, path: &Path) -> Result<&std::fs::Metadata, std::io::ErrorKind> {
        let result = self
            .seen
            .entry(path.to_owned())
            .or_insert_with(|| path.metadata().map_err(|e| e.kind()));
        if matches!(result, Err(std::io::ErrorKind::NotFound)) {
            self.offline = true;
        }
        result.as_ref().map_err(|e| *e)
    }

    pub(crate) fn warning(&self) -> Option<&'static str> {
        match (self.offline, self.legacy) {
            (true, true) => Some(
                "일부 원본이 연결되지 않았습니다. 입력 해시가 없는 구형 검토 사본도 포함되어 있습니다.",
            ),
            (true, false) => Some("일부 원본이 연결되지 않아 저장된 검토 사본을 표시합니다."),
            (false, true) => {
                Some("입력 해시가 없는 구형 검토 사본이 있습니다. 원본 일치는 확인되지 않았습니다.")
            }
            (false, false) => None,
        }
    }

    pub(crate) fn source_matches(
        &mut self,
        path: &Path,
        indexed: Option<&str>,
        digest: &str,
        saved: Option<&str>,
    ) -> bool {
        if indexed.is_some_and(|hash| !hash.eq_ignore_ascii_case(digest)) {
            return false;
        }
        match self.metadata(path) {
            Err(std::io::ErrorKind::NotFound) => true,
            Err(_) => false,
            Ok(meta) => meta.is_file() && matches(path, digest, saved),
        }
    }

    // Legacy derivatives lack input digests. Compare all available facts.
    pub(crate) fn legacy_source(
        &mut self,
        path: &Path,
        size: Option<u64>,
        seconds: Option<u64>,
        nanos: Option<u32>,
        made_unix: Option<u64>,
    ) -> bool {
        self.legacy = true;
        match self.metadata(path) {
            Ok(meta) => {
                meta.is_file()
                    && size == Some(meta.len())
                    // Made before the present source was written: another
                    // file's picture. A date ahead of now is a wrong clock.
                    && (made_unix.zip(seconds).is_none_or(|(made, at)| made >= at)
                        || crate::util::now_unix().is_ok_and(|now| seconds > Some(now)))
                    && crate::audit::modified_nanos(meta).is_some_and(|ns| {
                        Some((ns / 1_000_000_000) as u64) == seconds
                            && nanos.is_none_or(|n| u128::from(n) == ns % 1_000_000_000)
                    })
            }
            Err(e) => e == std::io::ErrorKind::NotFound,
        }
    }
}

#[test]
fn a_replacement_with_preserved_size_and_time_invalidates_the_receipt_and_cache() {
    use std::fs::{self, File};
    let dir = crate::util::unique_dir(&std::env::temp_dir().join("ft-receipt-change"));
    let path = dir.join("source.mp4");
    let replacement = dir.join("other.mp4");
    fs::write(&path, b"one").unwrap();
    fs::write(&replacement, b"two").unwrap();
    let modified = path.metadata().unwrap().modified().unwrap();
    File::options()
        .write(true)
        .open(&replacement)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    let saved = stamp(&path).unwrap();
    let hash = review_digest(&path).unwrap();
    fs::rename(&replacement, &path).unwrap();
    assert_eq!(path.metadata().unwrap().modified().unwrap(), modified);
    assert!(!ReviewSources::default().source_matches(&path, Some(&hash), &hash, Some(&saved)));
    assert_eq!(
        review_digest(&path).unwrap(),
        crate::audit::digest_file(&path).unwrap()
    );
    fs::remove_dir_all(dir).unwrap();
}
