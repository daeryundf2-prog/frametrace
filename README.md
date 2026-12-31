# FrameTrace

블랙박스·CCTV 영상이 든 메모리카드나 폴더를 훑어 목록을 만들고, 영상을 보며 메모와 구간을 남기고, 보고서와 사본 묶음을 만드는 프로그램입니다. 인터넷 없이 이 PC에서만 돌고, 원본은 읽기만 합니다.

## 처음 쓰는 분께

`frametrace-app.exe`를 두 번 누르거나 `frametrace.exe`를 아무 말 없이 실행하면 화면이 열립니다. FFmpeg가 없으면 첫 화면의 설치 단추나 `frametrace tools install ffmpeg`로 먼저 설치하십시오.

1. **카드 넣기** — 첫 화면에 카드나 폴더를 끌어다 놓고 [분석 시작]을 누릅니다. 결과가 담기는 폴더를 '케이스'라고 부릅니다. 원본과 다른 드라이브에 두십시오.
2. **결과 불러오기** — 목록은 바로 나오고 확인은 뒤에서 이어집니다. 위쪽에 '보강 완료'가 나오면 [화면에 불러오기]를 누릅니다. 썸네일과 확인 결과가 채워집니다.
3. **메모와 구간** — 영상을 고르고 `m`으로 메모를, `i`와 `o`로 구간의 시작과 끝을 남깁니다. `1` 판독 완료, `2` 중요, `3` 검증 대기를 누르면 표시하고 다음 영상으로 넘어가므로 메모를 먼저 쓰십시오. 저장은 저절로 됩니다.
4. **구간 꺼내기** — [구간 내보내기]를 누르면 케이스의 `artifacts/clips`에 MP4가 생깁니다.
5. **의뢰인용 요약** — [결과물]의 [의뢰인용 요약 만들기]에서 사고 시각을 넣으면 그 무렵 녹화가 남았는지를 쉬운 말로 적은 한 장이 `exports`에 생깁니다.
6. **두 케이스 합치기** — [결과물] ▸ 고급에 다른 케이스 폴더를 적고 [케이스 합치기]를 누릅니다. 다른 케이스와 원본은 바뀌지 않습니다. 저장 위치가 같은데 내용이 다르거나 비교할 해시가 없는 영상은 가져오지 않고 개수를 알려 줍니다.
7. **보고서와 사본** — 검토자 이름을 적고 [보고서 생성·패키징]을 누르면 `reports/package_…` 폴더가 생깁니다. 이 폴더를 건네면 됩니다. 원본 영상은 들어 있지 않으므로 필요하면 [내보내기·복사] ▸ [선택 영상 추출]로 따로 꺼내십시오.
8. **받은 사본 확인** — `frametrace verify-package <폴더>`가 빠지거나 바뀐 파일을 찾습니다. 누가 만들었는지까지 증명하지는 않습니다.

카드를 뺀 뒤에도 메모와 보고서는 볼 수 있지만 원본 영상을 재생하려면 카드를 다시 꽂아야 합니다.

같은 일을 명령으로 하려면:

```powershell
frametrace init-case C:\Cases\case-001 --title "교차로 사고"
frametrace register-source C:\Cases\case-001 E:\ --kind mounted-volume --write-protect "쓰기 방지 장치"
frametrace scan-folder C:\Cases\case-001 E:\ --hash
frametrace make-review C:\Cases\case-001
frametrace export-video C:\Cases\case-001 vid_000001 --format mp4 --start 10 --duration 30
frametrace client-summary C:\Cases\case-001 --at "2026-01-15 14:30" --minutes 30
frametrace merge-cases C:\Cases\case-001 C:\Cases\case-002
frametrace make-review C:\Cases\case-001
frametrace make-report C:\Cases\case-001
frametrace package-case C:\Cases\case-001
frametrace verify-package C:\Cases\case-001\reports\package_1798715960
```

Windows local workstation concept for reviewing large blackbox, CCTV, SD card, and hard disk video evidence. This is not a server product.

This first implementation is the local core prototype:

- Creates a case folder with a forensic-friendly layout.
- Indexes video candidates from mounted media, copied evidence, or exported disk-image contents.
- Classifies likely manufacturer/source parser lanes such as generic media, dashcam SD-card layouts, and CCTV/NVR exports.
- Collects size, path, modification time, optional SHA-256, and optional `ffprobe` metadata.
- Generates a serverless HTML review dashboard that can be opened directly from disk.
- Generates an HTML case report.
- Exports selected source videos or time ranges as MP4 or AVI deliverables.
- Generates review proxy MP4 files and JPEG thumbnails.
- Inspects/verifies E01/Ex01/S01/L01 evidence containers through libewf tools and exports them to raw images for downstream carving or mounting.
- Lists active/deleted file-system entries from raw images through Sleuth Kit `mmls`/`fls` and recovers examiner-selected inodes through `icat`.
- Carves contiguous MP4/AVI/Dahua-DAV candidates from raw files or forensic image files.
- Validates indexed videos, carved candidates, and inode recoveries with `ffprobe` and records validation audit logs.
- Tracks evidence sources and long-running jobs in SQLite.
- Builds a checksummed report/review package directory.
- Includes a serverless Evidence Viewer GUI prototype for the final viewer-first desktop shell.

## Reviewing and handing over existing cases

- Folder downloads keep occupied filenames and add a numbered suffix. A failed directory lookup stops that copy unless the browser reports that the name is unused.
- After switching cases, reload any older viewer before exporting, joining or requesting media. A failed annotation refresh retains the pending review until the same case can be read.
- The workstation hashes the current clip source before reusing an export. A changed indexed digest requires a new review.
- Single and batch exports use microsecond range values. OUT is exclusive and includes the picture marked by the examiner.
- Join approval covers the case and each source as checked (size, exact time, indexed SHA-256). A changed source requires a new check, and a source that differs from its indexed SHA-256 is not joined. Both the movie and manifest must verify for reuse.
- Rescanning keeps merge provenance, conflict history and earlier file versions in the case index.
- If a previously unhashed recording changes modification time, its marks stay on the earlier version.
- An incomplete DAV reports the channels already observed. When native export fails, a single observed channel can still yield the intact video before the damage. Multiple cameras are exported separately. Incomplete input counts stay unknown.
- Carving checks the source bytes of completed artifacts before resuming. A mismatch restarts automatic scanning and stops a forced resume.
- Video repair walks successive MP4 media payloads and OpenDML AVI movie lists. A new multi-section repair keeps the earlier single-section copy.
- Case packages include frame captures, telemetry and screening results, and the transcode queue log. Missing or changed logged captures produce warnings.
- Image listings reserve paths by card volume and inode before extraction. A volume is recognised by its content, so a moved or copied image keeps its records and marks. Another card with the same file names, or a later image of the same card, gets its own.
- Headerless AVI recovery prefers a header from the same partition. Timing borrowed from a reference is an estimate.
- Incident search uses the picture stream and labels uncertain durations as estimates. Historical rows stay available for review. The client summary leaves out only files proven to hold no picture (sound only); recordings not probed yet or unreadable to ffprobe are counted.
- The selection CSV lists the index hash state in `hash_status` separately from `sha256`. The printable summary reports skipped, failed and interrupted hashing in the warnings column.
- The viewer checks telemetry against the source path, digest and extraction log. Requesting a fresh extraction reads the source again.
- The recording date in a filename takes priority over dates in its parent folders. Both are the device clock and are shown without a time zone.
- Join manifests store measured boundaries in `output_offset_seconds` and `output_end_seconds`. Unavailable measurements are null. The corresponding `planned_output_*` fields preserve the plan.
- Known-hash reports distinguish skipped index rows from ignored hash list lines and accept UTF-8 lists with a BOM.
- A zero-point GPS result includes probe failures and undecoded data streams when extraction is incomplete.
- A completed video index must contain a videos array. Live review identifies rows it could not read.
- Damaged inspection listings retain readable rows with a warning. Deleted files with unreadable headers remain unclassified.

## Tech Stack Direction

- Target OS: Windows 10/11 x64.
- GUI timing: last phase, after the recovery, parsing, indexing, export, and reporting engine is stable.
- Desktop shell: C#/WinUI 3 for the final production Windows app, with Tauri kept only as an optional fallback if the engine contract is already stable.
- Core engine: Rust.
- Video metadata and transcode boundary: FFmpeg / ffprobe.
- Case DB: SQLite for the primary local index, with JSON/JSONL/TSV compatibility artifacts kept for review/export flows.
- Recovery path: libewf CLI tools for E01 evidence import and Sleuth Kit `mmls`/`fls`/`icat` for file-system analysis today; custom carving parsers for DVR/CCTV formats (Dahua DAV next) per `docs/ROADMAP-v3.md`.
- Review UI: local web UI now, desktop webview later.

The product should stay local-first. It should not require a server for evidence processing.
Do not build the final GUI first; the CLI/engine contract is the source of truth until the core forensic workflows are complete.

## Planning Docs

- `docs/TECH_STACK.md` - architecture and implementation direction.
- `docs/WINDOWS_USAGE.md` - Windows setup, build, and field usage notes.
- `docs/WINDOWS_IMPLEMENTATION_HANDOFF.md` - Windows-side continuation checklist for build, real evidence validation, GUI shell, and release packaging.
- `docs/WINDOWS_SMOKE_RECEIPT.md` - latest Windows synthetic + Korean-path smoke receipt.
- `docs/DAV_VALIDATION.md` - DAV format alignment and real-sample intake gate.
- `docs/COMMERCIAL_HANDOFF.md` - Amped FIVE / Magnet DME package handoff procedure.
- `docs/HIKVISION_VALIDATION.md` - Hikvision IMKH remux lane and field intake gate.
- `docs/WINUI_BLOCKER.md` - WinUI shell bootstrap receipt (user-local .NET).
- `gui/winui/README.md` - thin WinUI engine-host shell.
- `docs/WINDOWS_RISK_REVIEW.md` - Windows/GUI operational risks to resolve before production use.
- `docs/ACQUISITION_WORKFLOW.md` - source registration, write-protection, E01, and job tracking workflow.
- `docs/RECOVERY_BOUNDARIES.md` - implemented recovery scope and validation limits.
- `docs/recovery-prd.md` - approved recovery requirements for the current hardening slice.
- `docs/recovery-test-spec.md` - recovery, QA, reproducibility, and scale validation commands.
- `docs/validation-corpus.md` - corpus manifest structure and pass criteria.
- `docs/FILESYSTEM_RECOVERY.md` - Sleuth Kit image inspection and inode recovery workflow.
- `docs/PERFORMANCE_VALIDATION.md` - SQLite scale benchmark and large-media rules.
- `docs/ROADMAP-v3.md` - current roadmap: milestones, score targets, acceptance criteria, and open decisions (v1/v2 live under `docs/archive/`).
- `docs/FORENSIC_HARDENING_PLAN.md` - gated cleanup, DB, provenance, reproducibility, report defensibility, and scale-validation roadmap.
- `docs/WINDOWS_VALIDATION.md` - reproducible Windows validation commands and CI.
- `docs/MVP_STATUS.md` - completed MVP scope and future boundaries.
- `docs/MANUFACTURER_PARSER_RESEARCH.md` - manufacturer-specific parser targets, priority, detection rules, and source links.
- `docs/EVIDENCE_VIEWER_GUI.md` - viewer-first GUI plan, screen model, and production boundary.
- `docs/OPENDESIGN_ADAPTATION.md` - OpenDesign-compatible FrameTrace design-system handoff notes.
- `docs/VIEWER_UX_PLAN.md` - viewer UX plan phases and implementation status.
- `docs/DEEPFAKE_LENS.md` - deepfake-lens sidecar contract and synthetic-media screening lane.
- `docs/schema.md` - SQLite schema audit and migration contract.
- `docs/security-review.md` - security review findings and remediation tracking.
- `docs/static-analysis.md` - static-analysis baseline snapshot.
- `docs/cleanup-review.md` - cleanup decisions and symbol handling rules.

## Viewer

The case-facing viewer is generated per case at
`review/evidence-viewer.html` by `make-review` — a serverless single page with a
left/right split, thumbnail grid, tagging, and marks. (The old
`gui/evidence-viewer/` static mock prototype was removed — it was not the
real viewer and confused contributors.) Docs describing a
"four-pane" layout refer to the prototype; the generated viewer is the product.

## Examiner Workstation (single executable)

Running `frametrace.exe` with no arguments launches the local examiner workstation instead of printing CLI usage:

```powershell
.\target\release\frametrace.exe
```

It binds `http://127.0.0.1:8477/` (next free port if taken), opens the default browser, and walks the examiner flow: INPUT the evidence source path, it then runs the same audited CLI pipeline (init-case → register-source → scan-folder → validate-batch → make-review), serves the evidence viewer and dashboard (with Range-enabled `/media` streaming so videos play in the browser), and finally produces the report + checksummed package (`make-report` + `package-case`). Reads are confined to the case directory and the registered source root; every pipeline step stays in the audit logs.

## Windows Quick Start

For the remaining Windows-only work, start with `docs/WINDOWS_IMPLEMENTATION_HANDOFF.md`. It is the handoff checklist for cloning the repo on Windows, validating the current engine, testing E01/raw-image workflows, and then implementing the production Windows GUI shell.

Install Rust and FFmpeg first. `ffmpeg.exe` and `ffprobe.exe` must be available in `PATH` or in `tools\bin` next to `frametrace.exe`. (or run `frametrace tools install ffmpeg` after building — see below)

### External tools (guided installs; nothing is bundled)

The Windows zip (`scripts/make-portable.ps1`, also a Windows CI artifact)
contains FrameTrace only — **no FFmpeg**. FrameTrace needs `ffmpeg.exe` /
`ffprobe.exe` in `tools\bin` next to the executable or on `PATH`, and it can
fetch a pinned build for you when you ask:

```powershell
.\frametrace.exe tools list                # what is installed, what can be installed here
.\frametrace.exe tools install ffmpeg      # shows file, source, size, SHA-256, licence and notice, then asks
.\frametrace.exe tools install ffmpeg --yes
```

`--yes` never replaces files already in `tools\bin` (a copy you put there
yourself, or an earlier install): the install stops and names them. Add
`--force` to replace them — the previous files are then deleted. A CLI
install also refuses while a FrameTrace workstation is running (`--force`
overrides).

Every tool is pinned in `tools/manifest.json` (version, URL, size and the
publisher's SHA-256, compiled into the binary). The download goes **directly
from the publisher to your machine** — for FFmpeg that is the BtbN
FFmpeg-Builds GitHub release — and FrameTrace is not its distributor; the
confirm step shows a notice saying so, together with the build's licence mix
(the `win64-lgpl` variant mixes GPL-2.0-only (zvbi), LGPL-3.0 and Apache-2.0
code; see `THIRD_PARTY_NOTICES.md`). FrameTrace makes no assurance that the
file may be passed on to others: do not copy `tools\bin\ffmpeg.exe` to other
PCs — let each user install it from BtbN. Downloads use Windows' own
`curl.exe` (HTTPS only, every redirect checked against the manifest's host allowlist) and `tar.exe`; a
size or hash mismatch, or an archive entry that is absolute, climbs with `..`
or is a link, refuses the install and leaves nothing behind. Proxies:
`curl.exe` honours `HTTPS_PROXY` / `ALL_PROXY` / `NO_PROXY`; integrity never
depends on the network path — the file must match the pinned size and SHA-256.
Each attempt (including a refused one) appends one hash-chained line to
`tools\install-audit.jsonl`; a cancel is honoured while downloading, verifying
or extracting and refused (`not_cancellable`) once files are being moved into
place. Tools without a published checksum (libewf, The Sleuth Kit,
deepfake-lens today) show a manual-install hint instead. Binaries the manifest
provides (ffmpeg, ffprobe, the libewf and Sleuth Kit tools) resolve from
FrameTrace's own tools folder first, then `PATH`; a different copy on `PATH` is
reported as ignored by `doctor` and the home screen. Layout: FFmpeg lives in
`tools\bin` (where the installer puts it); libewf and The Sleuth Kit each get
their own folder, `tools\libewf` and `tools\sleuthkit` (searched before
`tools\bin`), because the official Sleuth Kit win32 zip ships 32-bit runtime
DLLs (`ucrtbase.dll`, `vcruntime140.dll`, `zlib.dll`, ...) that must not sit next
to the 64-bit FFmpeg — Windows loads a program's DLLs from its own folder
first. `doctor` warns when such DLLs are found in `tools\bin`
(`src/tool_policy.rs` `ISOLATED_TOOLS`). Licence texts of an installed tool are
copied to `tools\bin\licenses\`.

The BtbN build has no libx264 (GPL). FrameTrace asks the resolved
`ffmpeg -encoders` once, trial-encodes one frame, and encodes proxies and MP4
clips with the best H.264 encoder that build really has — `libx264` →
`h264_mf` (Windows Media Foundation) → `libopenh264` → `mpeg4` as a last resort
(Media Foundation comes before openh264 because BtbN's openh264 is compiled
from source, which Cisco's patent licence does not cover) — with `aac` audio
(AVI clips: `libmp3lame`, else native `mp2`). The chosen encoders are written
to each proxy/export audit line (`video_encoder`, `audio_encoder`), and
`frametrace doctor` / `GET /api/tools` say when the build lacks libx264
("libx264 없음 — H.264는 h264_mf 사용"). `h264_mf` cannot start on Windows N/KN
without the Media Feature Pack, nor on Windows Server without the Media
Foundation feature (`Server-Media-Foundation`); its trial encode then fails,
the next encoder is used and the note says "h264_mf 사용 불가 — Windows
N/KN(Media Feature Pack)·Windows Server(Media Foundation 기능 미설치)". Output
names and containers (`.mp4`, `.avi`) do not change.

```powershell
cargo build --release
.\target\release\frametrace.exe init-case C:\Cases\case-001 --title "Sample CCTV review"
.\target\release\frametrace.exe import-e01 C:\Cases\case-001 D:\Images\blackbox.E01 --output C:\Cases\case-001\evidence\images\blackbox.raw
.\target\release\frametrace.exe inspect-image C:\Cases\case-001 C:\Cases\case-001\evidence\images\blackbox.raw --partition-offset 2048
.\target\release\frametrace.exe recover-inode C:\Cases\case-001 C:\Cases\case-001\evidence\images\blackbox.raw 1304-128-1 --partition-offset 2048 --recover-deleted
.\target\release\frametrace.exe recover-batch C:\Cases\case-001 C:\Cases\case-001\evidence\images\blackbox.raw selection.json --partition-offset 2048
.\target\release\frametrace.exe register-source C:\Cases\case-001 E:\ --kind mounted-volume --write-protect "hardware write blocker"
.\target\release\frametrace.exe scan-folder C:\Cases\case-001 E:\ --no-ffprobe
.\target\release\frametrace.exe scan-folder C:\Cases\case-001 E:\BLACKBOX --hash --max-depth 2
.\target\release\frametrace.exe make-review C:\Cases\case-001
.\target\release\frametrace.exe make-thumbnail C:\Cases\case-001 vid_000001 --time 5
.\target\release\frametrace.exe make-proxy C:\Cases\case-001 vid_000001
.\target\release\frametrace.exe export-video C:\Cases\case-001 vid_000001 --format mp4 --start 10 --duration 30
.\target\release\frametrace.exe validate-artifact C:\Cases\case-001 vid_000001
.\target\release\frametrace.exe make-report C:\Cases\case-001
.\target\release\frametrace.exe qa report-defense C:\Cases\case-001
.\target\release\frametrace.exe package-case C:\Cases\case-001
```

Open `C:\Cases\case-001\review\index.html` in a browser after `make-review`.
Open `C:\Cases\case-001\review\evidence-viewer.html` for the viewer-first real case page after `make-review`.
Open `C:\Cases\case-001\reports\case-report.html` after `make-report`.

For terabyte-scale disks, run a fast first pass with `--no-ffprobe` and without `--hash`, then run deeper analysis only on selected folders or copied evidence. Repeated scans preserve the cumulative case index: `db/case.db` is the primary SQLite index, while `db/video_index.json`, `db/videos.jsonl`, and `db/video_paths.tsv` remain compatibility artifacts for review/export flows. Each scan run is also saved under `db/scan_runs/`.

## Development Commands

```bash
cargo run -- init-case ./case-001 --title "Sample CCTV review"
cargo run -- inspect-e01 ./case-001 /path/to/blackbox.E01
cargo run -- import-e01 ./case-001 /path/to/blackbox.E01 --output ./case-001/evidence/images/blackbox.raw
cargo run -- inspect-image ./case-001 ./case-001/evidence/images/blackbox.raw --partition-offset 2048
cargo run -- recover-inode ./case-001 ./case-001/evidence/images/blackbox.raw 1304-128-1 --partition-offset 2048 --recover-deleted
cargo run -- register-source ./case-001 /path/to/evidence --kind folder --write-protect "copied evidence"
cargo run -- scan-folder ./case-001 /path/to/evidence --no-ffprobe
cargo run -- scan-folder ./case-001 /path/to/evidence/BLACKBOX --hash --max-depth 2
cargo run -- make-review ./case-001
cargo run -- make-thumbnail ./case-001 vid_000001 --time 5
cargo run -- make-proxy ./case-001 vid_000001
cargo run -- export-video ./case-001 vid_000001 --format mp4 --start 10 --duration 30
cargo run -- export-video ./case-001 vid_000001 --format avi
cargo run -- validate-artifact ./case-001 vid_000001
cargo run -- carve-file ./case-001 /path/to/image-or-raw-file.bin --max-bytes 268435456
cargo run -- make-report ./case-001
cargo run -- qa report-defense ./case-001
cargo run -- qa accuracy ./case-001 ./corpus.tsv
cargo run -- qa reproducibility ./case-001 ./case-001
cargo run -- qa performance ./target/frametrace-qa-performance --rows 10000
cargo run -- qa release ./case-001 --corpus-manifest ./corpus.tsv --comparison-case ./case-001 --performance-output-dir ./target/frametrace-release-performance --performance-rows 10000
cargo run -- package-case ./case-001
cargo run -- inspect ./case-001
cargo run -- export-batch ./case-001 ./selection.json --dry-run
cargo run -- validate-batch ./case-001 ./selection.json
cargo run -- import-marks ./case-001 ./marks.json
cargo run -- export-marks ./case-001
cargo run -- list-parsers
cargo run -- benchmark-db ./target/frametrace-db-bench --rows 10000
```

Open `case-001/review/index.html` in a browser after `make-review`.
Open `case-001/review/evidence-viewer.html` to review actual indexed/candidate media in a viewer-first page. The viewer supports responsive/resizable layout (drag the column splitters, double-click to reset), video size modes (fit/50%/100%/200%), theater/fullscreen/picture-in-picture, multi-select with shift-click ranges, bulk examiner marks, and selection list download. Inside the workstation, marks and IN/OUT ranges are saved to the case database (`review_marks`) through the local server; the browser only keeps a per-case draft copy (`localStorage`) so unsent edits survive a reload, and that copy is not the record of truth. A standalone `evidence-viewer.html` opened from a package has no server, so there the browser draft is the only store until you export the marks. Feed a downloaded selection file back to the engine with `export-batch` (add `--dry-run` to preview) or `validate-batch`, and round-trip examiner marks with `import-marks`/`export-marks` (stored in the case SQLite `review_marks` table).
Open `case-001/reports/case-report.html` after `make-report`.

By default, `scan-folder` skips full SHA-256 hashing because terabyte-scale evidence can take hours. Use `--hash` when the evidence workflow requires per-file hashes.
A rescan never drops facts it did not compute: running `scan-folder` without `--hash` (or with `--no-ffprobe`) over an existing index keeps each file's recorded SHA-256 (and ffprobe metadata) as long as its size and mtime are unchanged. Hashes computed by an interrupted run (its `db/scan-progress.jsonl` checkpoint) are likewise reused by the next scan of the same files, even with different options.

Exported clips are written to `case-001/artifacts/clips/` unless `--output` is provided.
Proxy files are written to `case-001/artifacts/proxies/`, thumbnails to `case-001/artifacts/thumbnails/`, and carved recovery candidates to `case-001/artifacts/carved/`.
Filesystem inode recoveries are written to `case-001/artifacts/recovered/filesystem/`.
Default clip/proxy/thumbnail names are made unique when a file already exists. Explicit `--output` paths for derived evidence/recovery artifacts must remain inside the case directory and are never overwritten; choose a new path if the target already exists.

`init-case` can record chain-of-custody context up front:

```bash
cargo run -- init-case ./case-001 --title "Client CCTV review" --operator "Examiner" --device-id "SD-001" --device-serial "SN123" --write-protect "hardware write blocker" --acquisition-tool "FTK Imager" --evidence-hash "<device-or-image-sha256>"
```

Export, proxy, thumbnail, validation, and carve logs include SHA-256 values and tamper-evident hash-chain fields. Carved and inode-recovered files are intentionally labeled as `candidate-unvalidated` until playback/container validation is performed.

E01 images are read and verified by a built-in reader (`inspect-e01 --filesystem`, `verify-e01`). Exporting one to raw requires the libewf command-line tools in `PATH`: `ewfinfo`, `ewfverify`, and `ewfexport`. `import-e01` verifies the E01, exports a raw image, hashes the raw output, and writes `evidence/logs/e01-audit.jsonl`. To inspect file-system contents, mount the E01/raw image read-only with a forensic mounter and run `scan-folder` on the mounted volume. To recover contiguous embedded video candidates directly from the raw image, run `carve-file` against the exported `.raw`.
For file-system-aware deleted-file triage, install Sleuth Kit tools in `PATH` and run `inspect-image`/`recover-inode` against the exported `.raw`. These outputs remain `candidate-unvalidated` until examiner playback/container validation is recorded.

## Deepfake Screening (deepfake-lens sidecar)

FrameTrace can screen evidence for synthetic-media signals through the optional deepfake-lens sidecar. deepfake-lens is **not published on PyPI** (`pip install deepfake-lens` does not work): install the package you were given from its checkout or wheel (`pip install <path-to-deepfake-lens>`, which puts `deepfake-lens` on PATH), point `FRAMETRACE_DEEPFAKE_LENS` at the `deepfake-lens` executable, or set `FRAMETRACE_DEEPFAKE_LENS_HOME=<checkout root>` so FrameTrace can run `python -m deepfake_lens.cli`. It runs as a local subprocess — the same boundary as ffprobe — and its scores are review-priority signals, not authenticity verdicts: `high` means "review first", never "confirmed synthetic".

```bash
cargo run -- scan-folder ./case-001 /path/to/evidence --deepfake
cargo run -- deepfake-screen /path/to/file.mp4
cargo run -- deepfake-scan ./case-001
cargo run -- deepfake-scan ./case-001 --retry-failed
```

`scan-folder --deepfake` screens each indexed file during the scan; `deepfake-screen` prints one file's JSON report (add `--json-out` to save it); `deepfake-scan` covers every case record that lacks an artifact — indexed videos plus carved and filesystem-recovered files from E01 pipelines — and `--force`/`--retry-failed` control re-screening. Reports land in `case-001/artifacts/deepfake/<id>.json` and surface as band-colored badges in the evidence viewer after `make-review`. Full contract, tool resolution order, and framing rules: `docs/DEEPFAKE_LENS.md`.

`deepfake-screen --json-out`은 새 파일에만 기록합니다. `doctor`는 사건 폴더를 명시한 경우에만 그 폴더에서 쓰기와 여유 공간을 확인합니다.

기기 시각 검색과 표시는 달력에 있는 날짜만 사용합니다. 원본 직접 재생은 알려진 양의 시작 PTS를 반영하고 프록시는 0초부터 계산합니다.

각인 내보내기는 원본 해시를 다시 계산하고 색인과 불일치하면 중단합니다. 선택 묶음에서는 SHA-256 불일치 사본을 제외하고 manifest에 사유와 실제 해시를 남깁니다.

증분 스캔과 재개는 크기와 나노초 단위 수정 시각이 일치할 때만 결과를 재사용합니다. 크기나 해시가 바뀌면 이전 행과 검토 기록을 별도로 보존하고 새 ID로 색인합니다. 읽기 실패는 경고하고 마지막 확인 기록을 유지합니다. 초 단위 시각만 있는 구형 색인도 재분석에서 길이와 코덱을 유지합니다. 사건 병합은 손상 행에서 중단하며 동일 경로의 해시가 없으면 크기와 수정 시각이 기록과 일치하는 원본을 읽어 비교합니다. 해시가 다르거나 비교할 수 없으면 출처만 보존하고 주석 이관을 보류합니다.

목록과 메타데이터가 다른 사건 전환 시점에 속하면 다시 조회합니다. 뷰어는 목록에서 받은 caseBinding을 캡처와 클립 요청에 그대로 보내며, 서버에서 사건을 다시 열거나 분석한 뒤 이전 요청은 거부됩니다.

복구 후보는 이미지와 파티션별로 구분합니다. 드라이브 글자나 마운트 위치가 바뀌어도 같은 볼륨으로 확인되면 기존 ID를 유지합니다. 녹화 목록이 불완전한 카드는 일련번호와 이전 삭제 항목을 대조할 수 있을 때 경고와 함께 진행합니다. 미할당 영역 지도나 기존 미리보기의 출처를 확인할 수 없으면 복구를 중단합니다. 기존 파일은 보존합니다. 복구 목록을 읽지 못했다는 경고가 있으면 후보 수를 확정할 수 없습니다.

프록시와 썸네일은 영수증에 입력·출력 SHA-256, 크기, 나노초 수정 시각을 기록합니다. 검토 시 크기와 시각이 그대로면 해시를 다시 계산하지 않습니다. 원본을 분리한 경우에도 색인과 모순되지 않는 검토 사본은 표시합니다. 구형 사본은 기존 색인 정보에 따라 경고와 함께 표시하며 원본 검증을 대신하지 않습니다. 입력 해시가 없는 구형 합성 영상 검사 보고서는 경로가 일치하면 과거 결과임을 표시하고 다음 검사 때 다시 분석합니다. JPEG는 영상 프록시 없이 사진으로 엽니다.

DAV 내보내기 기록의 `video_frames`는 입력 레코드 수이며 `exported_video_frames`는 출력에서 디코드한 프레임 수입니다. 확인하지 못하면 `null`입니다. 일반 클립의 프레임 비교는 도구 출력이 16 MiB를 넘으면 미검증으로 알립니다. 수리한 MP4는 참조 영상의 전체 프레임 수와 총 재생 시간으로 평균 프레임률을 계산합니다. 유효한 시간표가 없으면 30 fps 가정과 길이 불확실성을 표시합니다.

해시 색인이 없는 구형 사건은 출처를 확인하지 못했다는 경고와 함께 예전 프록시 이름을 지원합니다. 원본 일치를 확인하려면 재색인하고 프록시를 다시 만드십시오. 비유니코드 경로를 손실 없이 도구에 전달할 수 없으면 해당 파일은 변환과 선별 내보내기에서 보류합니다.

판독 대기 상태나 충돌 일지를 읽을 수 없으면 패키지 생성을 중단합니다. `package-case --allow-pending`으로 계속하면 해당 사유와 예외 사용을 패키지 README와 manifest에 남깁니다. 검토용 썸네일의 로컬 해시 영수증은 패키지에서 제외합니다.
