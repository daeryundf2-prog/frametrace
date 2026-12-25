use std::path::{Component, Path, PathBuf};
use std::process::Command;

pub fn resolve_tool_binary(input: &str, allowed_names: &[&str]) -> Result<String, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(format!(
            "tool binary must not be empty; allowed tools: {}",
            allowed_names.join(", ")
        ));
    }

    if is_allowed_tool_name(trimmed, allowed_names) {
        return resolve_bare_tool_path(trimmed, allowed_names).ok_or_else(|| {
            format!(
                "tool '{trimmed}' not found in PATH or FrameTrace's tools folder (tools/<tool>, tools/bin); install it and retry (a bare name is never executed directly to avoid planted-binary search paths)"
            )
        });
    }

    if !looks_like_path(trimmed) {
        return Err(format!(
            "unsupported tool binary '{trimmed}'; allowed tools: {}",
            allowed_names.join(", ")
        ));
    }

    // Checks run on the display form so argv[0], error strings and audit
    // text never carry the Windows `\\?\` verbatim prefix. The allowlist
    // check is by file name, which the prefix strip never changes.
    let canonical = crate::util::canonicalize_display(Path::new(trimmed))
        .map_err(|err| format!("failed to canonicalize tool binary '{trimmed}': {err}"))?;
    if !canonical.is_file() {
        return Err(format!(
            "tool binary is not a file: {}",
            canonical.display()
        ));
    }
    let file_name = canonical
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            format!(
                "tool binary has an invalid file name: {}",
                canonical.display()
            )
        })?;
    if !is_allowed_tool_name(file_name, allowed_names) {
        return Err(format!(
            "unsupported tool binary '{}'; allowed tools: {}",
            canonical.display(),
            allowed_names.join(", ")
        ));
    }

    Ok(canonical.to_string_lossy().to_string())
}

pub fn command_version(input: &str, allowed_names: &[&str], version_arg: &str) -> String {
    let binary = match resolve_tool_binary(input, allowed_names) {
        Ok(binary) => binary,
        Err(err) => return format!("unavailable: {err}"),
    };
    // P7: a version probe is bounded — a wedged tool must not hang the
    // command (or the HTTP handler) that asked for its version.
    let secs = crate::util::version_probe_timeout_secs();
    let result =
        crate::util::run_with_timeout_detailed(Command::new(&binary).arg(version_arg), Some(secs));
    describe_version_probe(&binary, secs, result)
}

/// Provenance text for one version probe. R6: a probe that ran out of
/// time says exactly that — the tool resolved and started, its version is
/// simply not known — and is never recorded as "unavailable", which would
/// claim as fact that the tool was missing or broken.
pub fn describe_version_probe(
    binary: &str,
    secs: u64,
    result: Result<std::process::Output, crate::util::RunError>,
) -> String {
    match result {
        Err(crate::util::RunError::TimedOut(_)) => format!(
            "version probe timed out after {secs}s ({binary} started but did not report its version; version not recorded)"
        ),
        Ok(output) if output.status.success() => {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            stdout
                .lines()
                .chain(stderr.lines())
                .find(|line| !line.trim().is_empty())
                .unwrap_or("unknown")
                .trim()
                .to_string()
        }
        Ok(output) => format!(
            "unavailable: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ),
        Err(err) => format!("unavailable: {}", err.message()),
    }
}

/// Refuses a case folder in which a folder or file FrameTrace writes under
/// its default name (logs, database, reports, artifacts) is a link leading
/// out of the case: the write would land in, or overwrite, a file elsewhere.
/// Folders FrameTrace only reads (`evidence/originals`, an examiner's own)
/// may be links.
pub fn require_case_without_outside_links(case_dir: &Path) -> Result<(), String> {
    let Ok(case_root) = case_dir.canonicalize() else {
        return Ok(()); // the caller reports a missing case folder
    };
    let check = |path: &Path, files_too: bool| -> Result<(), String> {
        let is_link =
            std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink());
        if !is_link
            || !(files_too || path.is_dir())
            || path
                .canonicalize()
                .is_ok_and(|target| target.starts_with(&case_root))
        {
            return Ok(());
        }
        Err(format!(
            "케이스 안의 {} 이(가) 케이스 밖을 가리키는 링크입니다 — 결과물이 케이스 밖에 쓰이므로 진행하지 않습니다 (링크를 실제 폴더·파일로 바꾸십시오)",
            path.display()
        ))
    };
    // `join_rel`: a verbatim (`\\?\`) Windows root does not take `/` inside a name.
    for folder in [
        "evidence",
        "evidence/logs",
        "artifacts",
        "db",
        "review",
        "reports",
    ] {
        check(&crate::audit::join_rel(&case_root, folder), true)?;
    }
    for (folder, files_too) in [
        ("artifacts", false),
        ("artifacts/Recovery", false),
        ("artifacts/recovered", false),
        ("evidence/logs", true),
        ("db", true),
        ("review", true),
        ("reports", true),
    ] {
        let Ok(entries) = std::fs::read_dir(crate::audit::join_rel(&case_root, folder)) else {
            continue; // not created yet
        };
        for entry in entries.flatten() {
            check(&entry.path(), files_too)?;
        }
    }
    for lane in crate::audit::KNOWN_CHAIN_LANES {
        check(&crate::audit::join_rel(&case_root, lane), true)?;
    }
    Ok(())
}

pub fn require_case_output_path(
    case_dir: &Path,
    output_path: &Path,
    label: &str,
) -> Result<(), String> {
    let case_root = case_dir
        .canonicalize()
        .map_err(|err| format!("failed to canonicalize case directory: {err}"))?;
    let absolute_output = lexical_absolute_path(output_path)
        .map_err(|err| format!("failed to resolve {label} output path: {err}"))?;
    let existing_parent = nearest_existing_parent(
        absolute_output
            .parent()
            .ok_or_else(|| format!("{label} output path has no parent"))?,
    );
    let canonical_parent = existing_parent
        .canonicalize()
        .map_err(|err| format!("failed to canonicalize {label} output parent: {err}"))?;
    if !canonical_parent.starts_with(&case_root) {
        return Err(format!(
            "{label} output must be inside the case directory {}; parent resolves to {}",
            crate::util::strip_windows_extended_prefix(&case_root).display(),
            crate::util::strip_windows_extended_prefix(&canonical_parent).display()
        ));
    }

    // The parent check only covers existing ancestors. An already-existing
    // leaf is a separate escape vector: a symlink leaf resolves outside the
    // case root even though its parent directory is inside. Reject symlink
    // leaves outright and re-verify containment for any existing target.
    match std::fs::symlink_metadata(&absolute_output) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(format!(
                    "{label} output path is a symlink: {}",
                    absolute_output.display()
                ));
            }
            let canonical_leaf = absolute_output
                .canonicalize()
                .map_err(|err| format!("failed to canonicalize {label} output: {err}"))?;
            if !canonical_leaf.starts_with(&case_root) {
                return Err(format!(
                    "{label} output must be inside the case directory {}; resolves to {}",
                    crate::util::strip_windows_extended_prefix(&case_root).display(),
                    crate::util::strip_windows_extended_prefix(&canonical_leaf).display()
                ));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(format!("failed to inspect {label} output: {err}")),
    }

    Ok(())
}

pub fn require_case_report_path(
    case_dir: &Path,
    output_path: &Path,
    default_relative: &str,
    label: &str,
) -> Result<(PathBuf, bool), String> {
    require_case_output_path(case_dir, output_path, label)?;
    let resolve = || -> std::io::Result<(PathBuf, PathBuf)> {
        let root = case_dir.canonicalize()?;
        let absolute = lexical_absolute_path(output_path)?;
        let ancestor = nearest_existing_parent(absolute.parent().unwrap());
        let resolved = ancestor
            .canonicalize()?
            .join(absolute.strip_prefix(&ancestor).unwrap());
        Ok((root, resolved))
    };
    let (root, resolved) =
        resolve().map_err(|err| format!("failed to resolve {label} output: {err}"))?;
    let relative = resolved
        .strip_prefix(&root)
        .map_err(|_| format!("{label} output must be inside the case directory"))?;
    let is_default = relative == Path::new(default_relative);
    let protected = [
        "case.json",
        "db/case.db",
        "db/videos.jsonl",
        "db/video_paths.tsv",
        "db/video_index.json",
    ]
    .iter()
    .any(|path| relative == Path::new(path))
        || ["db/scan_runs", "evidence/logs", "review", "reports"]
            .iter()
            .any(|path| relative.starts_with(path));
    if protected && !is_default {
        return Err(format!(
            "{label} output targets a protected case path: {}",
            output_path.display()
        ));
    }
    match std::fs::symlink_metadata(&resolved) {
        Ok(metadata) if !is_default || !metadata.file_type().is_file() => {
            return Err(format!(
                "{label} output already exists: {}",
                output_path.display()
            ));
        }
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(format!("failed to inspect {label} output: {err}")),
    }
    Ok((resolved, is_default))
}

pub fn write_case_report(
    case_dir: &Path,
    output_path: &Path,
    default_relative: &str,
    label: &str,
    text: &str,
) -> Result<(), String> {
    let (resolved, is_default) =
        require_case_report_path(case_dir, output_path, default_relative, label)?;
    let write = || -> std::io::Result<()> {
        if is_default {
            crate::util::write_text_atomic(&resolved, text)
        } else {
            std::fs::create_dir_all(resolved.parent().unwrap())?;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&resolved)?;
            std::io::Write::write_all(&mut file, text.as_bytes())
        }
    };
    write().map_err(|err| {
        format!(
            "failed to write {label} output {}: {err}",
            output_path.display()
        )
    })
}

fn is_allowed_tool_name(candidate: &str, allowed_names: &[&str]) -> bool {
    allowed_names.iter().any(|allowed| {
        candidate == *allowed
            || candidate
                .strip_suffix(".exe")
                .is_some_and(|without_exe| without_exe == *allowed)
    })
}

/// Bare tool names are resolved against PATH here instead of being handed to
/// `Command::new`, because the OS process search also covers the current
/// directory (Windows `CreateProcess`) and empty/relative PATH entries
/// (Unix `execvp`) — exactly where a planted binary would ride along with
/// evidence media. When the tool cannot be found, `None` is returned: the
/// caller must refuse to spawn rather than fall back to a bare name, which
/// would reintroduce the planting vector this resolver exists to prevent.
///
/// Order: a tool the pinned manifest provides (`tools/manifest.json`
/// `provides`: ffmpeg, ffprobe, the libewf / Sleuth Kit binaries,
/// deepfake-lens) resolves from FrameTrace's install tree
/// ([`tool_search_dirs`]: `tools/<tool>`, then `tools/bin`) FIRST and only
/// then from PATH, because the default user PATH holds user-writable
/// directories (WindowsApps, Python Scripts, npm, .cargo\bin) where a
/// planted `ffmpeg.exe` would otherwise shadow the verified one. Any other
/// tool keeps PATH first, then tools/bin.
fn resolve_bare_tool_path(name: &str, allowed_names: &[&str]) -> Option<String> {
    let path_var = std::env::var("PATH").unwrap_or_default();
    resolve_bare_in(
        name,
        allowed_names,
        &path_var,
        tools_root().as_deref(),
        is_manifest_tool(name),
    )
}

/// Manifest tools that live in their own `<exe dir>/tools/<name>/` folder
/// instead of the shared `tools/bin` (PR #6 merge, 2026-10-26).
///
/// Windows loads a program's DLLs from the program's own folder first. The
/// official Sleuth Kit win32 zip ships 32-bit runtime DLLs (`ucrtbase.dll`,
/// `vcruntime140.dll`, `zlib.dll`, ...) and a libewf build ships its own
/// DLL set; copied next to the 64-bit `ffmpeg.exe` in one folder, a
/// program can load a DLL of the wrong bitness or version and fail to
/// start (0xc000007b). Each of these tools therefore gets a private folder:
///
/// * `tools/bin/`       — FFmpeg (`frametrace tools install ffmpeg`, or a
///   manual copy of ffmpeg.exe / ffprobe.exe); deepfake-lens fallback.
/// * `tools/libewf/`    — ewfinfo / ewfverify / ewfexport and their DLLs
///   (manual: `scripts/build-libewf-tools.ps1 -Destination <exe dir>\tools\libewf`).
/// * `tools/sleuthkit/` — mmls / fls / icat and the DLLs of the zip's `bin`.
///
/// The guided installer only writes `tools/bin`, so
/// `tool_install::validate_manifest` refuses an installable archive entry
/// for a tool listed here: the installer and this resolver can never
/// disagree about where a tool lives.
pub const ISOLATED_TOOLS: &[&str] = &["libewf", "sleuthkit"];

/// Whether manifest tool `tool_name` has its own `tools/<name>/` folder.
pub fn is_isolated_tool(tool_name: &str) -> bool {
    ISOLATED_TOOLS.contains(&tool_name)
}

/// `<exe dir>/tools`, the trusted install tree next to the binary.
fn tools_root() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    Some(exe.parent()?.join("tools"))
}

/// The ONE answer to "which install-tree folders may hold bare tool
/// `name`", in search order: the providing tool's private folder
/// (`tools/libewf`, `tools/sleuthkit` — [`ISOLATED_TOOLS`]) first, then
/// `tools/bin` (FFmpeg's folder; still searched for libewf / Sleuth Kit so
/// a copy made under the old instructions keeps working — doctor warns
/// about the 32-bit DLLs such a copy leaves there). The list is fixed by
/// the manifest, never a directory glob.
pub fn tool_search_dirs(name: &str) -> Vec<PathBuf> {
    tools_root()
        .map(|root| tool_search_dirs_in(&root, name))
        .unwrap_or_default()
}

fn tool_search_dirs_in(tools_root: &Path, name: &str) -> Vec<PathBuf> {
    let mut dirs = Vec::with_capacity(2);
    if let Some(tool) = isolated_tool_for_binary(name) {
        dirs.push(tools_root.join(tool));
    }
    dirs.push(tools_root.join("bin"));
    dirs
}

/// The [`ISOLATED_TOOLS`] entry providing binary `name` (`fls` →
/// `sleuthkit`), if any.
pub fn isolated_tool_for_binary(name: &str) -> Option<&'static str> {
    let bare = name.strip_suffix(".exe").unwrap_or(name);
    let tool = crate::tool_install::tool_for_binary(bare)?;
    ISOLATED_TOOLS
        .iter()
        .copied()
        .find(|isolated| *isolated == tool.name)
}

/// 32-bit runtime DLLs the official Sleuth Kit win32 zip ships. Found in
/// `tools/bin` (next to the 64-bit FFmpeg) they can break FFmpeg's DLL
/// lookup — doctor reports them so the examiner moves Sleuth Kit to
/// `tools/sleuthkit`.
pub const TSK_RUNTIME_DLLS: &[&str] = &["ucrtbase.dll", "vcruntime140.dll", "zlib.dll"];

/// [`TSK_RUNTIME_DLLS`] present in `<exe dir>/tools/bin`.
pub fn foreign_runtime_dlls_in_tools_bin() -> Vec<String> {
    tools_root()
        .map(|root| foreign_runtime_dlls_in(&root.join("bin")))
        .unwrap_or_default()
}

fn foreign_runtime_dlls_in(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<String> = entries
        .flatten()
        .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
        .filter(|file| {
            TSK_RUNTIME_DLLS
                .iter()
                .any(|dll| dll.eq_ignore_ascii_case(file))
        })
        .collect();
    found.sort();
    found
}

/// Whether the pinned tool manifest provides `name` (`ffmpeg` or
/// `ffmpeg.exe`).
fn is_manifest_tool(name: &str) -> bool {
    let bare = name.strip_suffix(".exe").unwrap_or(name);
    crate::tool_install::tool_for_binary(bare).is_some()
}

/// [`resolve_bare_tool_path`] against an explicit PATH value and `tools`
/// root (unit tests).
fn resolve_bare_in(
    name: &str,
    allowed_names: &[&str],
    path_var: &str,
    tools_root: Option<&Path>,
    tools_bin_first: bool,
) -> Option<String> {
    // Portable layout: `<exe dir>/tools/...` holds forensic tools next to
    // the binary so examiners never need admin rights to extend PATH. The
    // directory is part of the trusted install tree, unlike the CWD.
    let from_tools_bin = || find_in_install_tree(tools_root, name, allowed_names);
    let from_path = || {
        find_in_path_dirs(name, allowed_names, path_var)
            .map(|path| path.to_string_lossy().to_string())
    };
    if tools_bin_first {
        from_tools_bin().or_else(from_path)
    } else {
        from_path().or_else(from_tools_bin)
    }
}

/// For a manifest tool that resolves from the install tree
/// ([`tool_search_dirs`]; "tools/bin" below means that tree): the
/// different copy on PATH that tools/bin takes precedence over — the one a
/// PATH-first lookup (older FrameTrace builds, other programs, a shell)
/// would run. FrameTrace does not use it; doctor, `tools list --json` and
/// `GET /api/tools` report it as `shadowed_by` so the examiner can check it
/// is not a planted binary. `None` when the tool does not resolve from
/// tools/bin or PATH has no other copy — and always for deepfake-lens,
/// whose real order is different (`FRAMETRACE_DEEPFAKE_LENS`, then the
/// private venv `tools/python/deepfake-lens`, then this resolver), so a
/// tools/bin-vs-PATH comparison would not describe what runs.
pub fn shadowed_by(name: &str) -> Option<String> {
    lookup_bare(name, &PathDirs::from_env()).shadowed_by
}

/// One bare-name resolution plus its shadow, from one PATH walk
/// ([`PathDirs`]) — `tool_install::status` walks PATH once for all of a
/// tool's binaries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BareLookup {
    /// What [`resolve_tool_binary`] resolves `name` to.
    pub used: Option<String>,
    /// [`shadowed_by`].
    pub shadowed_by: Option<String>,
}

/// [`resolve_tool_binary`]`(name, &[name])` and [`shadowed_by`]`(name)`
/// against an already-walked PATH.
pub fn lookup_bare(name: &str, path: &PathDirs) -> BareLookup {
    lookup_in(name, path, tools_root().as_deref())
}

fn lookup_in(name: &str, path: &PathDirs, tools_root: Option<&Path>) -> BareLookup {
    let allowed = [name];
    let from_bin = find_in_install_tree(tools_root, name, &allowed);
    let from_path = path.find(name, &allowed);
    if !is_manifest_tool(name) {
        let used = from_path
            .map(|path| path.to_string_lossy().to_string())
            .or(from_bin);
        return BareLookup {
            used,
            shadowed_by: None,
        };
    }
    let bare = name.strip_suffix(".exe").unwrap_or(name);
    let shadowed_by = match (&from_bin, &from_path) {
        (Some(used), Some(other)) if bare != "deepfake-lens" => {
            let same = match (Path::new(used).canonicalize(), other.canonicalize()) {
                (Ok(a), Ok(b)) => a == b,
                _ => Path::new(used) == other.as_path(),
            };
            (!same).then(|| other.to_string_lossy().to_string())
        }
        _ => None,
    };
    BareLookup {
        used: from_bin.or_else(|| from_path.map(|path| path.to_string_lossy().to_string())),
        shadowed_by,
    }
}

#[cfg(test)]
thread_local! {
    /// PATH walks on this thread (tests: `status()` walks PATH once).
    static PATH_WALKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// PATH walks so far on this thread (tests).
#[cfg(test)]
pub(crate) fn path_walks() -> usize {
    PATH_WALKS.with(|walks| walks.get())
}

/// The absolute, existing PATH directories, canonicalized once (relative
/// and empty entries are never searched — see [`find_in_path_dirs`]).
pub struct PathDirs(Vec<PathBuf>);

impl PathDirs {
    pub fn from_env() -> Self {
        Self::from_var(&std::env::var("PATH").unwrap_or_default())
    }

    fn from_var(path_var: &str) -> Self {
        #[cfg(test)]
        PATH_WALKS.with(|walks| walks.set(walks.get() + 1));
        Self(
            std::env::split_paths(path_var)
                .filter(|dir| !dir.as_os_str().is_empty() && dir.is_absolute())
                .filter_map(|dir| dir.canonicalize().ok())
                .collect(),
        )
    }

    fn find(&self, name: &str, allowed_names: &[&str]) -> Option<PathBuf> {
        self.0
            .iter()
            .find_map(|dir| find_in_canonical_dir(dir, name, allowed_names))
    }
}

/// Whether an optional forensic tool has been dropped into the portable
/// install tree next to the executable ([`tool_search_dirs`]).
pub fn tools_bin_tool_exists(name: &str) -> bool {
    tool_search_dirs(name).iter().any(|dir| {
        [name.to_string(), format!("{name}.exe")]
            .iter()
            .any(|candidate| dir.join(candidate).is_file())
    })
}

/// First match for `name` in [`tool_search_dirs_in`] order.
fn find_in_install_tree(
    tools_root: Option<&Path>,
    name: &str,
    allowed_names: &[&str],
) -> Option<String> {
    let root = tools_root?;
    tool_search_dirs_in(root, name)
        .iter()
        .find_map(|dir| find_in_dir(dir, name, allowed_names))
}

fn find_in_dir(dir: &Path, name: &str, allowed_names: &[&str]) -> Option<String> {
    for candidate_name in [name.to_string(), format!("{name}.exe")] {
        let candidate = dir.join(&candidate_name);
        let Ok(metadata) = std::fs::metadata(&candidate) else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let Ok(canonical) = crate::util::canonicalize_display(&candidate) else {
            continue;
        };
        let file_name = canonical.file_name().and_then(|n| n.to_str());
        if file_name.map(|n| is_allowed_tool_name(n, allowed_names)) == Some(true) {
            return Some(canonical.to_string_lossy().to_string());
        }
    }
    None
}

fn find_in_path_dirs(name: &str, allowed_names: &[&str], path_var: &str) -> Option<PathBuf> {
    for dir in std::env::split_paths(path_var) {
        // An empty PATH entry conventionally means the current directory,
        // and a relative one (`.`, `bin`, `..\tools`) is resolved against
        // it too — the planted-binary vector this resolver exists to
        // close. Only absolute entries are searched (on Windows a
        // root-relative `\bin` is not absolute either: it follows the
        // current drive).
        if dir.as_os_str().is_empty() || !dir.is_absolute() {
            continue;
        }
        let Ok(dir) = dir.canonicalize() else {
            continue;
        };
        if let Some(found) = find_in_canonical_dir(&dir, name, allowed_names) {
            return Some(found);
        }
    }
    None
}

fn find_in_canonical_dir(dir: &Path, name: &str, allowed_names: &[&str]) -> Option<PathBuf> {
    for candidate_name in [name.to_string(), format!("{name}.exe")] {
        let candidate = dir.join(&candidate_name);
        let Ok(metadata) = std::fs::metadata(&candidate) else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let Ok(canonical) = crate::util::canonicalize_display(&candidate) else {
            continue;
        };
        if let Some(file_name) = canonical.file_name().and_then(|file| file.to_str())
            && is_allowed_tool_name(file_name, allowed_names)
        {
            return Some(canonical);
        }
    }
    None
}

fn looks_like_path(value: &str) -> bool {
    value.contains('/')
        || value.contains('\\')
        || value.starts_with('.')
        || Path::new(value).components().count() > 1
}

fn lexical_absolute_path(path: &Path) -> Result<PathBuf, std::io::Error> {
    let raw = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    Ok(normalize_lexically(&raw))
}

fn normalize_lexically(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(component.as_os_str()),
            Component::Normal(part) => out.push(part),
        }
    }
    out
}

fn nearest_existing_parent(path: &Path) -> PathBuf {
    let mut current = path.to_path_buf();
    loop {
        if current.exists() {
            return current;
        }
        if !current.pop() {
            return PathBuf::from(".");
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn resolves_bare_tools_from_exe_relative_tools_bin() {
        let exe = std::env::current_exe().unwrap();
        let tools_bin = exe.parent().unwrap().join("tools").join("bin");
        std::fs::create_dir_all(&tools_bin).unwrap();
        let probe = tools_bin.join("frametrace-probe-icat.exe");
        std::fs::write(&probe, b"stub").unwrap();
        let Some(resolved) =
            super::resolve_bare_tool_path("frametrace-probe-icat", &["frametrace-probe-icat"])
        else {
            panic!("tool in tools/bin must resolve");
        };
        assert!(
            resolved.ends_with("frametrace-probe-icat.exe"),
            "unexpected resolution: {resolved}"
        );
        let _ = std::fs::remove_file(&probe);
    }

    /// A link two folders deep: on Windows the case root is a verbatim path,
    /// where a name joined with `/` finds nothing.
    #[test]
    fn a_nested_folder_linked_out_of_the_case_is_refused() {
        let base = std::env::temp_dir().join(format!("frametrace-links-{}", std::process::id()));
        let (case, outside) = (base.join("case"), base.join("outside"));
        std::fs::create_dir_all(case.join("evidence")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        assert!(super::require_case_without_outside_links(&case).is_ok());
        let link = case.join("evidence").join("logs");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        #[cfg(windows)]
        assert!(
            std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&link)
                .arg(&outside)
                .output()
                .expect("run mklink")
                .status
                .success()
        );
        let result = super::require_case_without_outside_links(&case);
        #[cfg(unix)]
        let _ = std::fs::remove_file(&link);
        #[cfg(windows)]
        let _ = std::fs::remove_dir(&link);
        let _ = std::fs::remove_dir_all(&base);
        assert!(result.is_err());
    }

    #[test]
    fn missing_bare_tool_is_an_error_never_a_bare_name() {
        // A tool absent from PATH and tools/bin must not fall back to a bare
        // name: Command::new would then search the CWD (Windows) or empty
        // PATH entries (Unix) — the planted-binary vector.
        let err = super::resolve_tool_binary(
            "frametrace-definitely-missing-tool",
            &["frametrace-definitely-missing-tool"],
        )
        .unwrap_err();
        assert!(err.contains("not found"), "{err}");
        assert!(!err.starts_with("frametrace-definitely-missing-tool"));
    }

    use super::{find_in_path_dirs, require_case_output_path, resolve_tool_binary};
    use std::fs;
    use std::path::Path;

    #[test]
    fn rejects_unapproved_bare_tool_names() {
        let err = resolve_tool_binary("sh", &["ffprobe"]).unwrap_err();
        assert!(err.contains("unsupported tool binary"));
    }

    #[test]
    fn accepted_bare_tool_names_resolve_to_allowed_files() {
        let resolved = resolve_tool_binary("ffprobe", &["ffprobe"]).unwrap();
        let file_name = Path::new(&resolved)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(resolved.as_str());
        assert!(
            file_name == "ffprobe"
                || file_name
                    .strip_suffix(".exe")
                    .is_some_and(|without_exe| without_exe == "ffprobe"),
            "unexpected resolution: {resolved}"
        );
    }

    #[test]
    fn finds_tool_in_custom_path_dirs_without_current_directory() {
        let base = std::env::temp_dir().join(format!(
            "frametrace-path-search-test-{}",
            std::process::id()
        ));
        let tool_dir = base.join("tools");
        let dot_dir = base.join(".");
        fs::create_dir_all(&tool_dir).unwrap();
        fs::write(tool_dir.join("ffprobe.exe"), b"not really ffprobe").unwrap();

        let custom_path = std::env::join_paths([&tool_dir, &dot_dir])
            .expect("joining test PATH entries")
            .to_string_lossy()
            .to_string();
        let found = find_in_path_dirs("ffprobe", &["ffprobe"], &custom_path).unwrap();
        assert_eq!(found.file_name().unwrap(), "ffprobe.exe");

        // A directory that only holds an unapproved variant must not match.
        let impostor_dir = base.join("impostor");
        fs::create_dir_all(&impostor_dir).unwrap();
        fs::write(impostor_dir.join("ffprobe.bat"), b"impostor").unwrap();
        let impostor_path = impostor_dir.display().to_string();
        assert!(find_in_path_dirs("ffprobe", &["ffprobe"], &impostor_path).is_none());

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn relative_path_entries_are_never_searched() {
        // A tool reachable only through relative PATH entries — resolved
        // against the current directory, i.e. the cargo package root
        // here — must not be found; the same directory given absolutely
        // is.
        let cwd = std::env::current_dir().unwrap();
        let rel = Path::new("target").join(format!("ft-relpath-test-{}", std::process::id()));
        let tool_dir = cwd.join(&rel).join("bin");
        fs::create_dir_all(&tool_dir).unwrap();
        fs::write(tool_dir.join("ffprobe.exe"), b"planted").unwrap();
        fs::write(tool_dir.join("ffprobe"), b"planted").unwrap();
        let relative_entries = [rel.join("bin"), Path::new(".").join(&rel).join("bin")];
        for entry in &relative_entries {
            assert!(entry.is_relative());
            let path_var = std::env::join_paths([entry]).unwrap();
            assert!(
                find_in_path_dirs("ffprobe", &["ffprobe"], &path_var.to_string_lossy()).is_none(),
                "relative PATH entry {} was searched",
                entry.display()
            );
        }
        // `.` and `bin` style entries mixed with nothing absolute.
        let mixed = std::env::join_paths([Path::new("."), Path::new("bin"), &rel.join("bin")])
            .unwrap()
            .to_string_lossy()
            .to_string();
        assert!(find_in_path_dirs("ffprobe", &["ffprobe"], &mixed).is_none());
        let absolute = tool_dir.display().to_string();
        assert!(find_in_path_dirs("ffprobe", &["ffprobe"], &absolute).is_some());
        let _ = fs::remove_dir_all(cwd.join(rel));
    }

    /// B-7 (Fix round 2): a manifest tool installed in tools/bin is used
    /// even when a (possibly planted) copy sits on PATH; that PATH copy is
    /// reported as `shadowed_by`. Other tools keep PATH first.
    #[test]
    fn manifest_tools_resolve_from_tools_bin_before_path_and_report_the_shadow() {
        use super::{PathDirs, is_manifest_tool, lookup_in, resolve_bare_in};
        let shadow_in = |name: &str, path_var: &str, bin: Option<&Path>| {
            lookup_in(name, &PathDirs::from_var(path_var), bin).shadowed_by
        };
        let base =
            std::env::temp_dir().join(format!("frametrace-tools-bin-first-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let tools_root = base.join("tools");
        let tools_bin = tools_root.join("bin");
        let planted = base.join("user-writable");
        fs::create_dir_all(&tools_bin).unwrap();
        fs::create_dir_all(&planted).unwrap();
        let exe = if cfg!(windows) {
            "ffmpeg.exe"
        } else {
            "ffmpeg"
        };
        fs::write(tools_bin.join(exe), b"pinned").unwrap();
        fs::write(planted.join(exe), b"planted").unwrap();
        let path_var = planted.display().to_string();
        let canon = |p: &Path| p.canonicalize().unwrap();

        assert!(is_manifest_tool("ffmpeg") && is_manifest_tool("ffprobe.exe"));
        assert!(is_manifest_tool("fls") && is_manifest_tool("deepfake-lens"));
        assert!(!is_manifest_tool("python") && !is_manifest_tool("frametrace-probe-icat"));

        let used = resolve_bare_in("ffmpeg", &["ffmpeg"], &path_var, Some(&tools_root), true)
            .expect("resolves");
        assert_eq!(canon(Path::new(&used)), canon(&tools_bin.join(exe)));
        let shadow =
            shadow_in("ffmpeg", &path_var, Some(&tools_root)).expect("the PATH copy is reported");
        assert_eq!(canon(Path::new(&shadow)), canon(&planted.join(exe)));

        // A non-manifest tool: PATH first, as before.
        let used =
            resolve_bare_in("ffmpeg", &["ffmpeg"], &path_var, Some(&tools_root), false).unwrap();
        assert_eq!(canon(Path::new(&used)), canon(&planted.join(exe)));

        // Nothing in tools/bin: PATH is the fallback and nothing is shadowed.
        let empty_root = base.join("empty-tools");
        let empty_bin = empty_root.join("bin");
        fs::create_dir_all(&empty_bin).unwrap();
        let used =
            resolve_bare_in("ffmpeg", &["ffmpeg"], &path_var, Some(&empty_root), true).unwrap();
        assert_eq!(canon(Path::new(&used)), canon(&planted.join(exe)));
        assert!(shadow_in("ffmpeg", &path_var, Some(&empty_root)).is_none());
        // tools/bin itself on PATH is the same file, not a shadow.
        let same = tools_bin.display().to_string();
        assert!(shadow_in("ffmpeg", &same, Some(&tools_root)).is_none());
        // No PATH copy: nothing shadowed.
        assert!(shadow_in("ffmpeg", "", Some(&tools_root)).is_none());
        // The lookup resolves like resolve_bare_in, from the same walk.
        let walked = lookup_in("ffmpeg", &PathDirs::from_var(&path_var), Some(&tools_root));
        assert_eq!(
            canon(Path::new(&walked.used.unwrap())),
            canon(&tools_bin.join(exe))
        );

        // Fix round 3: deepfake-lens resolves from its private venv first
        // (not tools/bin), so a tools/bin-vs-PATH shadow would be wrong:
        // never reported.
        let lens = if cfg!(windows) {
            "deepfake-lens.exe"
        } else {
            "deepfake-lens"
        };
        fs::write(tools_bin.join(lens), b"pinned").unwrap();
        fs::write(planted.join(lens), b"other").unwrap();
        assert!(shadow_in("deepfake-lens", &path_var, Some(&tools_root)).is_none());
        let _ = fs::remove_dir_all(base);
    }

    /// PR #6 merge: Sleuth Kit / libewf live in their own `tools/<tool>/`
    /// folder (their DLLs must not sit next to the 64-bit FFmpeg); FFmpeg
    /// stays in `tools/bin`. One function decides the order for every
    /// caller (resolver, status lookup, shadow report).
    #[test]
    fn isolated_tools_resolve_from_their_own_folder_then_tools_bin() {
        use super::{
            ISOLATED_TOOLS, PathDirs, foreign_runtime_dlls_in, isolated_tool_for_binary, lookup_in,
            resolve_bare_in, tool_search_dirs_in,
        };
        let base =
            std::env::temp_dir().join(format!("frametrace-isolated-tools-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("tools");
        let bin = root.join("bin");
        let tsk = root.join("sleuthkit");
        let ffmpeg_dir = root.join("ffmpeg");
        for dir in [&bin, &tsk, &ffmpeg_dir] {
            fs::create_dir_all(dir).unwrap();
        }
        let exe = |name: &str| {
            if cfg!(windows) {
                format!("{name}.exe")
            } else {
                name.to_string()
            }
        };
        let canon = |p: &Path| p.canonicalize().unwrap();

        // The search order is fixed per binary.
        assert_eq!(
            tool_search_dirs_in(&root, "fls"),
            vec![tsk.clone(), bin.clone()]
        );
        assert_eq!(
            tool_search_dirs_in(&root, "ewfinfo.exe"),
            vec![root.join("libewf"), bin.clone()]
        );
        assert_eq!(tool_search_dirs_in(&root, "ffmpeg"), vec![bin.clone()]);
        assert_eq!(tool_search_dirs_in(&root, "ffprobe"), vec![bin.clone()]);
        assert_eq!(tool_search_dirs_in(&root, "python"), vec![bin.clone()]);
        assert_eq!(isolated_tool_for_binary("icat"), Some("sleuthkit"));
        assert_eq!(isolated_tool_for_binary("ewfexport.exe"), Some("libewf"));
        assert_eq!(isolated_tool_for_binary("ffmpeg"), None);
        // Every isolated tool is a manifest tool that the guided installer
        // cannot install (it only writes tools/bin).
        let manifest = crate::tool_install::manifest().unwrap();
        for name in ISOLATED_TOOLS {
            let tool = crate::tool_install::find_tool(manifest, name).expect("manifest tool");
            assert!(
                crate::tool_install::not_installable_reason(tool).is_some(),
                "{name} must stay a manual install"
            );
        }

        // A copy in tools/sleuthkit wins over a legacy copy in tools/bin.
        fs::write(tsk.join(exe("fls")), b"tsk").unwrap();
        fs::write(bin.join(exe("fls")), b"legacy").unwrap();
        let used = resolve_bare_in("fls", &["fls"], "", Some(&root), true).unwrap();
        assert_eq!(canon(Path::new(&used)), canon(&tsk.join(exe("fls"))));
        let walked = lookup_in("fls", &PathDirs::from_var(""), Some(&root));
        assert_eq!(
            canon(Path::new(&walked.used.unwrap())),
            canon(&tsk.join(exe("fls")))
        );
        // Only the legacy tools/bin copy: still found (old instructions).
        fs::remove_file(tsk.join(exe("fls"))).unwrap();
        let used = resolve_bare_in("fls", &["fls"], "", Some(&root), true).unwrap();
        assert_eq!(canon(Path::new(&used)), canon(&bin.join(exe("fls"))));
        // FFmpeg has no private folder: tools/ffmpeg is never searched.
        fs::write(ffmpeg_dir.join(exe("ffmpeg")), b"stray").unwrap();
        assert_eq!(
            resolve_bare_in("ffmpeg", &["ffmpeg"], "", Some(&root), true),
            None
        );

        // Sleuth Kit's 32-bit runtime DLLs left in tools/bin are reported.
        assert!(foreign_runtime_dlls_in(&bin).is_empty());
        fs::write(bin.join("UCRTBASE.dll"), b"x").unwrap();
        fs::write(bin.join("zlib.dll"), b"x").unwrap();
        fs::write(bin.join("avcodec-61.dll"), b"x").unwrap();
        assert_eq!(
            foreign_runtime_dlls_in(&bin),
            vec!["UCRTBASE.dll", "zlib.dll"]
        );
        assert!(foreign_runtime_dlls_in(&base.join("missing")).is_empty());
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn resolved_tool_paths_never_carry_the_verbatim_prefix() {
        let base = std::env::temp_dir().join(format!(
            "frametrace-tool-display-test-{}",
            std::process::id()
        ));
        let tool_dir = base.join("bin");
        fs::create_dir_all(&tool_dir).unwrap();
        let tool = tool_dir.join("frametrace-probe-disp.exe");
        fs::write(&tool, b"stub").unwrap();

        let explicit =
            resolve_tool_binary(&tool.display().to_string(), &["frametrace-probe-disp"]).unwrap();
        let via_path = find_in_path_dirs(
            "frametrace-probe-disp",
            &["frametrace-probe-disp"],
            &tool_dir.display().to_string(),
        )
        .unwrap();
        for resolved in [explicit.clone(), via_path.display().to_string()] {
            assert!(
                !resolved.starts_with(r"\\?\"),
                "verbatim prefix: {resolved}"
            );
            assert!(Path::new(&resolved).is_absolute(), "{resolved}");
            // Still the same file as the input once both are canonicalized.
            assert_eq!(
                Path::new(&resolved).canonicalize().unwrap(),
                tool.canonicalize().unwrap()
            );
        }

        // Allowlist enforcement is unchanged for explicit paths.
        let err = resolve_tool_binary(&tool.display().to_string(), &["ffprobe"]).unwrap_err();
        assert!(err.contains("unsupported tool binary"), "{err}");
        assert!(!err.contains(r"\\?\"), "{err}");

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn containment_errors_show_plain_paths() {
        let base = std::env::temp_dir().join(format!(
            "frametrace-output-policy-display-test-{}",
            std::process::id()
        ));
        let case_dir = base.join("case");
        fs::create_dir_all(&case_dir).unwrap();
        let err = require_case_output_path(&case_dir, &base.join("out.mp4"), "test").unwrap_err();
        assert!(err.contains("inside the case directory"), "{err}");
        assert!(!err.contains(r"\\?\"), "{err}");
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn rejects_case_output_outside_case_root() {
        let base = std::env::temp_dir().join(format!(
            "frametrace-output-policy-test-{}",
            std::process::id()
        ));
        let case_dir = base.join("case");
        fs::create_dir_all(&case_dir).unwrap();
        let outside = base.join("outside.mp4");
        let err = require_case_output_path(&case_dir, &outside, "test").unwrap_err();
        assert!(err.contains("inside the case directory"));
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn accepts_case_output_inside_case_root() {
        let base = std::env::temp_dir().join(format!(
            "frametrace-output-policy-inside-test-{}",
            std::process::id()
        ));
        let case_dir = base.join("case");
        fs::create_dir_all(&case_dir).unwrap();
        let inside = case_dir.join("artifacts/out.mp4");
        require_case_output_path(&case_dir, &inside, "test").unwrap();
        let _ = fs::remove_dir_all(base);
    }
}
