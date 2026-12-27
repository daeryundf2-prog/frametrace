# Windows Validation

FrameTrace targets Windows 10/11 x64 with the MSVC Rust toolchain.

## Local Windows Commands

Run these from the repository root on Windows:

```powershell
rustup component add clippy rustfmt
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release
.\target\release\frametrace.exe benchmark-db C:\Temp\frametrace-db-bench --rows 1000000
```

Then run a smoke case with a small sample video:

```powershell
.\target\release\frametrace.exe init-case C:\Temp\frametrace-case --title "Windows smoke"
.\target\release\frametrace.exe register-source C:\Temp\frametrace-case C:\Temp\sample-media --kind folder --write-protect "copied evidence"
.\target\release\frametrace.exe scan-folder C:\Temp\frametrace-case C:\Temp\sample-media --no-ffprobe
.\target\release\frametrace.exe make-review C:\Temp\frametrace-case
.\target\release\frametrace.exe make-report C:\Temp\frametrace-case
.\target\release\frametrace.exe package-case C:\Temp\frametrace-case
.\target\release\frametrace.exe inspect C:\Temp\frametrace-case
```

## CI

Pull requests from branches in this repository run lint and tests automatically.
The macOS job skips PRs limited to `docs/**` and root-level Markdown files.

If `gh pr checks <number>` shows no checks, run
`gh run list --event pull_request --commit <head-sha>` in the base repository.
If a fork PR shows `action_required`, a maintainer with write access can
[approve the workflows](https://docs.github.com/en/actions/how-tos/manage-workflow-runs/approve-runs-from-forks)
after reviewing the changes.

The repository includes `.github/workflows/windows-ci.yml`, which runs format, clippy, tests, and a release build on `windows-latest`.

The current macOS validation can prove Rust behavior and command contracts, but the Windows MSVC release build is only fully closed when the workflow or a local Windows machine passes.

## 2026-10-12 수정 후 수동 확인

Windows 실기에서 아래 항목을 직접 확인하고 결과를 `docs/HANDOFF-2026-10-11.md` 검증 기록에 남긴다.

- [ ] 분석·도구 실행 중 콘솔(cmd) 창이 뜨지 않음
- [ ] 작업 중 창 닫기 → 확인창 표시 (예 = 취소 후 종료, 아니오 = 계속). 종료 후 작업 관리자에 `frametrace`/`ffmpeg` 프로세스 잔존 없음
- [ ] 스캔 중에도 그리드가 채워짐
- [ ] Edge를 미리 열어 둔 채 워크스테이션을 종료해도 Edge 창이 유지됨
- [ ] UNC 경로(`\\server\share`)는 미디어/찾아보기에서 거부됨

## 실제 SD카드 확인 (2026-12-22 추가)

자동 검사는 가짜 카드 목록과 만들어 낸 FAT32·exFAT 이미지로만 한다. 아래는 실제 카드와 리더로 확인해야 한다.
중요한 증거가 아닌 카드로 한다.

| # | 할 일 | 기대 결과 |
|---|---|---|
| 1 | 영상이 있는 카드를 첫 화면에서 꽂기 | 카드 이름과 영상 수, 5초 안내가 나오고 검토 화면까지 간다 |
| 2 | [취소] 누르기 | 시작하지 않고 [이 카드 분석]만 남는다 |
| 3 | 카드에서 영상 하나를 삭제하고 분석하기 | 검토 화면 위에 관리자 승인 안내가 나오거나, 안내 없이 바로 삭제 영상을 찾는다 |
| 4 | [승인하고 찾기] → Windows 승인 창에서 "예" | 삭제한 영상이 원래 이름의 후보로 나오고 재생된다 |
| 5 | 4에서 "아니요" | "관리자 승인을 받지 못했습니다"가 나오고, 작업 메뉴에서 다시 할 수 있다 |
| 6 | 카드를 뺀 뒤 4의 영상 재생 | 재생된다 |
| 7 | 다른 카드를, 또는 같은 카드에 새로 녹화한 뒤 꽂고 작업 메뉴의 [삭제 영상 찾기] | 케이스를 만들 때의 카드와 다르다고 거부하고 새 케이스를 권한다 |
| 7-1 | 카드를 디스크 관리에서 오프라인으로 두고 꽂기 | 자동으로 시작하지 않고 "바로 열 수 없습니다"와 [이미지 파일 고르기]가 나온다 |
| 8 | 카드 리더에 내장 슬롯이 있으면 거기에 꽂기 | 1과 같다. 고정 디스크로 잡히는 리더면 안내가 나오지 않으니 드라이브 경로를 직접 넣는다 |
