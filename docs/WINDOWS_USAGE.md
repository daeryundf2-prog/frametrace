# FrameTrace Windows Usage Notes

Target environment: Windows 10/11 x64, local examiner PC, attached HDD/SSD/SD card/USB media, no processing server.

## Install Prerequisites

1. Install Node.js 20+ (`https://nodejs.org/`) — required by tests/CI for
   generated-page syntax checks and the CSS gate (`node scripts/check-css.mjs`).
2. Install Rust for Windows with the MSVC toolchain (`https://rustup.rs/`;
   `rust-toolchain.toml` pins the exact toolchain via rustup):
   - Visual Studio Build Tools may be required for the MSVC linker.
3. Install FFmpeg for Windows (`winget install Gyan.FFmpeg` or
   `choco install ffmpeg`) and make sure both tools are in `PATH`:
   - `ffmpeg.exe`
   - `ffprobe.exe`
4. Optional: libewf tools, only to export an E01 to a raw image or for Ex01/L01/S01.
   E01 images are read and verified without them.
   Upstream ships source only for Windows, so use the automated source build:
   - `powershell -ExecutionPolicy Bypass -File scripts/build-libewf-tools.ps1` (installs a per-user
     MSYS2, builds libewf, drops `ewf*.exe` + `libewf-3.dll` and its DLLs into
     `target/release/tools/libewf`; pass `-Destination <FrameTrace folder>\tools\libewf`
     for a portable copy; no admin required)
   - or place a trusted community build (exes + DLLs) into `tools/libewf/`.
5. Optional: The Sleuth Kit tools, for images with NTFS or other file systems
   (FAT32 and exFAT images are read without them)
   (`winget install Sleuthkit.Sleuthkit` or `https://sleuthkit.org`):
   - `mmls.exe`
   - `fls.exe`
   - `icat.exe`
   Portable alternative: copy the zip's `bin` folder contents (the exes AND
   their DLLs) into `tools/sleuthkit/` next to `frametrace-app.exe` — they are
   discovered automatically, no PATH editing required. Do not put them into
   `tools/bin/`: the official win32 build ships 32-bit `ucrtbase.dll` /
   `vcruntime140.dll` / `zlib.dll`, which can break the 64-bit FFmpeg there
   (`frametrace doctor` warns when it finds them). Note: libewf has no
   official Windows build upstream; build from source or use a trusted
   community build.
   Folder layout (one rule, `src/tool_policy.rs`): `tools/bin` = FFmpeg
   (ffmpeg/ffprobe, installed by `frametrace tools install ffmpeg`);
   `tools/libewf` = ewfinfo/ewfverify/ewfexport + DLLs; `tools/sleuthkit` =
   mmls/fls/icat + DLLs. libewf / Sleuth Kit are still found in `tools/bin`
   (older instructions), after their own folder.
6. Use PowerShell or Windows Terminal.

Check the tools:

```powershell
rustc --version
cargo --version
ffmpeg -version
ffprobe -version
ewfinfo -V
ewfverify -V
ewfexport -V
mmls -V
fls -V
icat -V
```

## Build

From the project folder:

```powershell
cargo build --release
```

The executable is:

```text
.\target\release\frametrace.exe
```

## Distribution (Portable / Install / Signing)

Build the portable package:

```powershell
powershell -ExecutionPolicy Bypass -File scripts/make-portable.ps1
```

This produces `dist/FrameTrace-<version>-win64/` + `.zip` + `SHA256SUMS`.
The package contains both executables, docs, `install.ps1`, and an empty
`tools/bin` (with `README-tools.txt`). It bundles **no** third-party tool —
no FFmpeg, libewf or Sleuth Kit: `make-portable.ps1` stops with an error
while the repository's or the build's `tools/bin`, `tools/libewf` or
`tools/sleuthkit` holds any file. Examiners install the tools themselves
into `tools\bin` (FFmpeg), `tools\libewf` or `tools\sleuthkit` next to the
exe, or on `PATH` (see steps 3–5 above).
The package never contains ffmpeg/ffprobe (they are not redistributable by us): run `frametrace.exe tools install ffmpeg` after unzipping (or use the home screen's install button), or keep them on PATH.

**Two ways to run it:**

- *No install*: unzip and double-click `frametrace-app.exe`.
- *Install*: `powershell -ExecutionPolicy Bypass -File install.ps1` from the
  package folder — copies to `%LOCALAPPDATA%\Programs\FrameTrace`, creates a
  Start Menu shortcut (`-DesktopShortcut` for desktop), and unblocks the
  binaries. `-Uninstall` removes everything (it refuses if case data still
  lives under the install dir).

**SmartScreen / signing:** unsigned builds trigger SmartScreen once —
"추가 정보 → 실행" is safe. `scripts/sign-release.ps1` signs the package
binaries two ways:

```powershell
# Real CA certificate (removes SmartScreen reputation warnings for users):
powershell -ExecutionPolicy Bypass -File scripts/sign-release.ps1 -Thumbprint <cert-thumbprint>

# Local self-signed dev cert (signs but does NOT suppress SmartScreen on
# other machines — development/internal use only):
powershell -ExecutionPolicy Bypass -File scripts/sign-release.ps1 -SelfSigned
```

Suppressing SmartScreen reputation prompts for end users requires a real
OV/EV code-signing certificate from a CA — that is a purchase decision and
cannot be scripted.

## Examiner Workstation Lifecycle

`frametrace-app.exe` (windowed, no console) or a bare `frametrace.exe` starts
the local review workstation on `127.0.0.1` and opens it in the browser.

- **Stopping**: use the **종료** button in the page header — there is no
  console window to close, and closing the browser tab alone leaves the
  server running. Shutdown is refused while a job is in progress; cancel
  the job first (the UI offers this).
- **Relaunching**: starting the app again while it is already running
  reuses the live server and just opens a browser tab — no duplicate
  instances stack up on successive ports.
- The server never stops on its own — it only exits via the 종료 button /
  `POST /api/shutdown` or by killing the process.
- **Auth** (optional): `FRAMETRACE_TOKEN` adds a shared-secret gate — see
  `docs/security-review.md`.
- **Previous UI** (rollback, one release only): start with
  `FRAMETRACE_UI=legacy` (PowerShell: `$env:FRAMETRACE_UI="legacy"`) to get
  the pre-rebuild 4-step workstation screen with its embedded viewer frame.

## SD카드로 바로 분석하기

1. FrameTrace를 켜고 첫 화면에서 블랙박스 SD카드를 꽂는다. 이동식 드라이브만 대상이고, FrameTrace나 케이스가 있는 드라이브는 뺀다.
2. 영상이 있으면 5초 뒤 분석이 시작된다. 원하지 않으면 [취소]. 입력란에 무엇이든 적혀 있으면 자동으로 시작하지 않는다.
3. 살아 있는 영상부터 검토 화면에 나온다. 케이스는 `%USERPROFILE%\FrameTrace\<카드> <날짜> <시각>`에 생긴다.
4. 이어서 카드에서 **삭제된 영상**을 찾아 케이스로 꺼낸다. Windows가 관리자 승인을 요구하면 화면 위에 [승인하고 찾기]가 나온다.
   끝날 때까지 카드를 빼지 않는다. 꺼낸 영상은 카드를 뺀 뒤에도 볼 수 있다.

카드를 꽂았는데 **"바로 열 수 없습니다"**가 나오면 Windows가 카드를 오프라인으로 두었거나 드라이브 문자를 주지 않은 것이다. 증거 보호용 PC에서는 정상이다. FrameTrace는 이 설정을 바꾸지 않는다. 이미징 프로그램으로 이미지(E01 또는 raw)를 만들어 그 파일을 넣는다.

같은 카드를 다시 꽂으면 새로 분석하지 않고 [결과 열기]를 보여 준다. 포맷한 카드처럼 보이는 영상이 없으면 [삭제된 영상 찾기]로 직접 시작한다.

- 카드는 읽기만 한다. 관리자 권한은 카드를 읽기 전용으로 여는 과정에만 쓰고, 분석은 일반 권한으로 한다.
- 대상은 FAT32·exFAT 카드다. 이름이 남은 삭제 영상뿐 아니라, 폴더 기록까지 사라졌거나 앞부분이 덮어쓰인 영상도 빈 영역에서 찾는다. 앞부분이 없는 영상은 재생용 파일을 따로 만들며, 프레임레이트를 모르면 그 사실을 적는다. NTFS는 이미지를 만들어 Sleuth Kit으로 찾는다.
- 카드 전체를 한 번 읽으므로 64GB면 대략 읽는 시간(초당 90MB에서 12분쯤)과 꺼내는 시간이 걸린다.
- 케이스를 만든 뒤 다시 녹화한 카드나 다른 카드는 거부한다. 새 케이스로 분석한다.
- 꺼낸 영상은 모두 "후보"다. 일부 덮어쓴 영상은 그 사실을 함께 표시하고, 전부 덮어쓴 영상은 목록에만 남긴다.
- 증거 보전이 우선이면 쓰기 방지 장치를 쓰고, 먼저 전체 이미지를 만든다.

## 이미지 파일로 분석하기

E01(첫 조각 `.E01`)이나 FAT32·exFAT 카드의 raw 이미지(`.dd`, `.raw`, `.img`)를 첫 화면에 넣고 [분석 시작]을 누른다.

- 남은 영상이 이름과 폴더 그대로 바로 나오고, 재생할 때만 이미지에서 읽는다.
- 삭제 영상 찾기가 이어진다. 빈 영역과 함께 남은 파일의 쓰지 않은 뒷부분도 찾는다.
- E01은 마지막에 전체를 다시 읽어 저장된 MD5·SHA-1과 비교한다. raw에는 저장된 해시가 없어 비교하지 않는다.
- 지워진 영상의 상세 정보에 "기록상 이 자리에 나중에 저장된 파일"이 순서대로 나온다. 디렉터리에 남은 기록에서 확인한 것이라 그 전의 기록은 빠져 있을 수 있다.

## 의뢰인에게 줄 요약

결과물 화면(Alt+R)의 [의뢰인용 요약 만들기]에서 사고 시각과 블랙박스 시계의 차이를 넣는다. 그 시간대의 녹화가 남았는지, 지워졌는지, 언제 녹화된 영상이 덮었는지를 쉬운 말로 적은 한 장이 케이스의 `exports` 폴더에 생긴다. 영상의 내용은 적지 않으므로 직접 확인해야 한다.

```powershell
.\target\release\frametrace.exe client-summary C:\Cases\case-001 --at "2026-01-15 14:30" --clock-offset 720 --minutes 30
```

## Recommended Field Workflow

Use a case folder on a fast local SSD when possible:

```powershell
.\target\release\frametrace.exe init-case C:\Cases\case-001 --title "Client CCTV review"
```

When the receiving form has these details, record them in the case manifest immediately:

```powershell
.\target\release\frametrace.exe init-case C:\Cases\case-001 --title "Client CCTV review" --operator "Examiner" --device-id "SD-001" --device-serial "SN123" --write-protect "hardware write blocker" --acquisition-tool "FTK Imager" --evidence-hash "<device-or-image-sha256>"
```

Run a fast inventory pass first. This avoids spending hours hashing or probing every file on a terabyte-scale source.

```powershell
.\target\release\frametrace.exe register-source C:\Cases\case-001 E:\ --kind mounted-volume --write-protect "hardware write blocker"
.\target\release\frametrace.exe scan-folder C:\Cases\case-001 E:\ --no-ffprobe
```

The scan still records likely source/parser lanes from extensions and folder names, even when `ffprobe` is skipped. It also records SQLite evidence-source and job rows.

If the blackbox SD card was acquired as E01, inspect and import it first:

```powershell
.\target\release\frametrace.exe inspect-e01 C:\Cases\case-001 D:\Images\blackbox.E01
.\target\release\frametrace.exe import-e01 C:\Cases\case-001 D:\Images\blackbox.E01 --output C:\Cases\case-001\evidence\images\blackbox.raw
```

`import-e01` uses `ewfinfo`, `ewfverify`, and `ewfexport`. It writes E01 provenance logs under `evidence\logs`, hashes the exported raw image, and appends `evidence\logs\e01-audit.jsonl`.

For normal video-file review, mount the E01 or exported raw image read-only with a forensic mounter and run `scan-folder` on the mounted drive letter. For direct signature recovery from the image, run `carve-file` on the exported raw file.

For file-system-aware triage without mounting, inspect the image (raw or E01; Sleuth Kit is used when installed, otherwise the built-in FAT32/exFAT reader):

```powershell
.\target\release\frametrace.exe inspect-image C:\Cases\case-001 C:\Cases\case-001\evidence\images\blackbox.raw
```

If the correct file-system offset is known or must be selected manually:

```powershell
.\target\release\frametrace.exe inspect-image C:\Cases\case-001 C:\Cases\case-001\evidence\images\blackbox.raw --partition-offset 2048
```

Recover one inode/metadata address from the `fls` listing:

```powershell
.\target\release\frametrace.exe recover-inode C:\Cases\case-001 C:\Cases\case-001\evidence\images\blackbox.raw 1304-128-1 --partition-offset 2048 --recover-deleted
```

`inspect-image` writes `db\filesystem\tsk-files-*.jsonl` and raw tool logs under `evidence\logs`. `recover-inode` writes derived candidates under `artifacts\recovered\filesystem` and appends `evidence\logs\tsk-audit.jsonl`.

After the first inventory, run deeper metadata collection on a narrowed source folder when needed:

```powershell
.\target\release\frametrace.exe scan-folder C:\Cases\case-001 E:\BLACKBOX --hash --max-depth 2
```

Repeated scans are cumulative. `C:\Cases\case-001\db\case.db` is the primary SQLite index, the JSON/JSONL/TSV files remain compatibility artifacts, and every individual scan run is preserved under `C:\Cases\case-001\db\scan_runs`.

Generate the local review page:

```powershell
.\target\release\frametrace.exe make-review C:\Cases\case-001
```

Open:

```text
C:\Cases\case-001\review\index.html
C:\Cases\case-001\review\evidence-viewer.html
```

`evidence-viewer.html` is the viewer-first real case page. It uses the current video index, carving log, and validation log; no server is required.

Export client deliverables:

```powershell
.\target\release\frametrace.exe export-video C:\Cases\case-001 vid_000001 --format mp4 --start 10 --duration 30
.\target\release\frametrace.exe export-video C:\Cases\case-001 vid_000001 --format avi
```

Generate review artifacts:

```powershell
.\target\release\frametrace.exe make-thumbnail C:\Cases\case-001 vid_000001 --time 5
.\target\release\frametrace.exe make-proxy C:\Cases\case-001 vid_000001 --max-width 1280
```

Default export, proxy, and thumbnail names are made unique when a file already exists. When `--output` is provided, FrameTrace refuses to overwrite an existing file.

When a video has several proxies, the newest is used. Proxies made by earlier versions can show the pictures of variable-frame-rate footage at other times than the source; they are not remade automatically. Run `make-proxy` again for such a video, reload the viewer, and mark IN/OUT again. While such a proxy is in the case, exporting a range marked on a proxy prints a warning, also after the proxy was remade: a saved range does not record which proxy it was marked on. Ranges marked after the remake are right.

The derived artifact logs include output SHA-256 values, FFmpeg version text, command arguments, and hash-chain fields so later report review can detect missing or reordered log entries.

Carve contiguous video candidates from an acquired image file or raw export file:

```powershell
.\target\release\frametrace.exe carve-file C:\Cases\case-001 D:\Images\client-sdcard.img --max-bytes 536870912 --max-candidates 128
```

For an imported E01:

```powershell
.\target\release\frametrace.exe carve-file C:\Cases\case-001 C:\Cases\case-001\evidence\images\blackbox.raw --max-bytes 536870912 --max-candidates 128
```

`carve-file` is a candidate-recovery pass, not a full proprietary DVR file-system parser. It preserves offsets, hashes the carved outputs, marks duplicate carved hashes, and writes logs under `artifacts\carved`.
Carved artifacts remain `candidate-unvalidated` or `duplicate-candidate` until playback/container validation is done.

Validate an indexed video, carved candidate ID, recovered inode output path, or direct file path with `ffprobe`:

```powershell
.\target\release\frametrace.exe validate-artifact C:\Cases\case-001 vid_000001
.\target\release\frametrace.exe validate-artifact C:\Cases\case-001 carve_000001
.\target\release\frametrace.exe validate-artifact C:\Cases\case-001 C:\Cases\case-001\artifacts\recovered\filesystem\inode_1304-128-1.bin
```

Validation results are appended to `evidence\logs\validation-log.jsonl` and shown in the HTML report and evidence viewer. `ffprobe-video-stream-confirmed` means `ffprobe` found a video stream; the examiner should still perform playback review before final reporting.

Generate the current HTML report:

```powershell
.\target\release\frametrace.exe make-report C:\Cases\case-001
```

By default `make-report` trusts the SHA-256 hashes stored in the index and only flags index records whose files went missing or whose size/mtime drifted (`index-record-stale` candidate findings); files carved in this case folder are held to their carve log entry the same way (not in a moved or copied case). Pass `--rehash` to re-hash every indexed and carved file for full revalidation:

```powershell
.\target\release\frametrace.exe make-report C:\Cases\case-001 --rehash
```

The anomaly log entry records which mode was used (`"hash_mode":"stored"` or `"rehash"`).

Open:

```text
C:\Cases\case-001\reports\case-report.html
```

Build a checksummed transfer/review package:

```powershell
.\target\release\frametrace.exe package-case C:\Cases\case-001
```

Open `reports\case-report.html` from the package and print to PDF when a PDF deliverable is required.

## Evidence Handling Rules

- Treat source media as read-only.
- Prefer write blockers or forensic images when the workflow requires strict preservation.
- Do not run vendor self-player `.exe` files automatically.
- Keep derived files, logs, reports, and exports inside the case folder.
- Start with mounted volumes and copied evidence folders. Raw `\\.\PhysicalDriveN` access should be added only after imaging and recovery behavior is validated.
- On unstable disks, image first with a dedicated acquisition tool, then scan the mounted image or extracted folder.
- For E01/Ex01 images, keep the original E01 set unchanged. Use `import-e01` only to create a derived raw working image inside the case folder.
- For Sleuth Kit recovery, preserve the selected partition offset and inode value in notes/report review. Inode-recovered files remain candidates until validated.

## FFmpeg Notes

The prototype calls `ffmpeg` and `ffprobe` by name, so Windows must be able to find them through `PATH`.

FrameTrace does not bundle FFmpeg. Every proxy/export audit line records the resolved binary's encoders (`video_encoder`, `audio_encoder`) and the exact arguments; `frametrace doctor` shows which ffmpeg is used and whether another copy on PATH is ignored.
