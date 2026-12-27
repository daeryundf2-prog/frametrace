# FrameTrace 바이블

새 작업을 시작할 때 읽습니다. 결정이나 소유자 취향이 생기면 그 변경과 같은 커밋에서 아래 표를 고칩니다. 작업 방식과 머지 전 게이트의 원본은 [CLAUDE.md](CLAUDE.md), 역할과 하지 말 것의 원본은 [CHARTER.md](CHARTER.md)입니다.

## 목표

블랙박스·CCTV·SD 카드·하드디스크에서 나온 큰 영상 증거를 검토하는 **로컬** 워크스테이션입니다(Rust CLI + 로컬 HTTP 서버 + 단일 페이지 화면). 서버 제품이 아닙니다. 증거 처리에 서버가 필요하지 않아야 합니다(README "Tech Stack Direction"). 상태는 내부 Alpha이며, 여러 사용자에게 노출하는 운영 환경에는 쓰지 않습니다(CHARTER).

## 핵심

- 사건 폴더를 만들고, 마운트한 매체·복사한 증거·디스크 이미지에서 영상 후보를 색인합니다. 크기·경로·수정 시각·선택적 SHA-256·`ffprobe` 메타데이터를 모읍니다.
- 제조사·출처별 파서 경로(일반 미디어, 블랙박스 SD 구조, CCTV/NVR 내보내기, Dahua DAV, Hikvision IMKH)를 고릅니다.
- E01/Ex01/S01/L01은 libewf 도구로 확인·검증·raw 내보내기, 파일 시스템은 Sleuth Kit `mmls`/`fls`/`icat`으로 목록·복구합니다. raw에서 MP4/AVI/DAV 후보를 카빙합니다.
- 서버 없이 여는 증거 뷰어(`review/evidence-viewer.html`)와 HTML 보고서, 체크섬이 붙은 보고·검토 패키지를 만듭니다. 선택 구간을 MP4/AVI로 내보냅니다.
- `frametrace.exe`를 인수 없이 실행하면 `127.0.0.1:8477`에 워크스테이션을 띄우고, 감사 기록이 남는 CLI 파이프라인(init-case → register-source → scan-folder → validate-batch → make-review → make-report → package-case)을 그대로 돌립니다.
- 사건 DB는 SQLite(현재 스키마 v8), 검토·내보내기용 JSON/JSONL/TSV를 함께 남깁니다.

## 참고 자료

| 물어볼 것 | 먼저 볼 곳 |
|---|---|
| 작업 방식, 게이트, 지킬 것 | [CLAUDE.md](CLAUDE.md) |
| 역할, 하지 말 것, 허용 주장 | [CHARTER.md](CHARTER.md) |
| 현재 상태·인수인계 | [docs/HANDOFF-2026-10-11.md](docs/HANDOFF-2026-10-11.md) |
| 이상 상태, 완료·비목표 기록 | [docs/PLAN-v100.md](docs/PLAN-v100.md) §2·§6·§7 |
| 남은 항목과 점수 궤적 | [docs/ROADMAP-v3.md](docs/ROADMAP-v3.md) |
| 화면 구조 계약(파일 소유권, ID, 키맵) | [docs/ui-rebuild-contract.md](docs/ui-rebuild-contract.md) |
| Windows 설치·사용·검증 | [docs/WINDOWS_USAGE.md](docs/WINDOWS_USAGE.md), [docs/WINDOWS_IMPLEMENTATION_HANDOFF.md](docs/WINDOWS_IMPLEMENTATION_HANDOFF.md) |
| 복구 범위와 한계 | [docs/RECOVERY_BOUNDARIES.md](docs/RECOVERY_BOUNDARIES.md), [docs/FILESYSTEM_RECOVERY.md](docs/FILESYSTEM_RECOVERY.md) |
| DB 스키마·마이그레이션 | [docs/schema.md](docs/schema.md) |
| 외부 도구 고지 | [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md), `tools/manifest.json` |
| 바뀐 내용 | [CHANGELOG.md](CHANGELOG.md) |

## 구현·검증 스타일

1. 주석(마크·메모·태그·IN/OUT 구간)은 절대 잃지 않습니다. 조용히 실패하지 않습니다. 보고서는 검증한 것만 주장합니다(CLAUDE.md, PLAN-v100 §2).
2. 허용하는 주장 수준은 `observed`와 `heuristic`뿐입니다(CHARTER). 추정한 값은 추정이라고 적습니다. 예: DAV 대체 경로의 프레임레이트, 클립에 없는 녹화 시간(`missing_seconds`, `missing_at_start_seconds`)(CHANGELOG Unreleased).
3. 출력 경로는 마지막 링크까지 확인합니다. 사건 폴더 밖으로 나가는 링크를 따라 쓰지 않습니다(CHARTER, `tool_policy`).
4. 테스트와 하네스는 사용자의 실제 설정 폴더를 건드리지 않습니다. 서버는 `scripts/lib/isolated-server.mjs`로 띄웁니다.
5. 머지 전에 CLAUDE.md "게이트"를 모두 통과합니다: `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`, `cargo test --locked`, JS·CSS·BOM·계약 핀 검사, 하네스 27종, `FRAMETRACE_IT=1` 통합 시험.
6. 툴체인은 Rust 1.94.0 고정입니다(`rust-toolchain.toml`). `cfg(windows)` 코드는 macOS에서 교차 컴파일되지 않으므로, Mac에서 바꿨다면 Windows CI를 먼저 통과시킵니다.
7. 큰 작업은 병렬 워커(별도 worktree, 파일 소유권 분리) → 하나씩 머지 → 전체 게이트 → 적대적 리뷰 → 수정 순서로 합니다. 큰 변경 뒤 적대적 리뷰에서 매번 차단 문제가 나왔습니다(CLAUDE.md).

## 소유자 취향

- 답은 한국어로 짧고 쉽게. 결과는 표·목록으로 요약하고, 확인하지 못한 것은 숨기지 않고 따로 적습니다(CLAUDE.md).
- 화면 원칙은 **"딱 필요한 설명과 버튼만"**입니다. 누르는 영역 24px 이상(주 버튼 36px 이상), 영역마다 주 버튼 1개, 상태 6가지 구분, 두 테마 AA 대비, 1366×768~1920×1080에서 잘리지 않음(CLAUDE.md).
- 2026-10-11 UI 개편을 소유자가 마음에 들어 하지 않아 전면 재구축했습니다. 지금 화면은 한 화면 통합(단계 위저드·iframe 없음)입니다(HANDOFF-2026-10-11 §2).
- 기계로 확인한 근거 없는 숫자와 가짜 통과를 싫어합니다. 시험은 합성 자료로 합니다.
- "진행해"라고 하면 끝까지 자율로 진행하고, 되돌리기 어려운 외부 동작(force push, 삭제 등)만 확인받습니다(CLAUDE.md).

## 결정

| 주제 | 현재 결정 |
|---|---|
| GUI 순서 | 복구·파싱·색인·내보내기·보고 엔진이 안정된 뒤 마지막에 합니다. 그때까지 CLI/엔진 계약이 기준입니다. 최종 셸은 C#/WinUI 3, Tauri는 예비안입니다(README). 지금은 브라우저 런처의 실무 피드백이 먼저입니다(ROADMAP-v3 §2-7). |
| 증거 뷰어 | 사건마다 `make-review`가 만드는 `review/evidence-viewer.html`이 제품입니다. 옛 `gui/evidence-viewer/` 시안은 지웠습니다(README "Viewer"). 보고서에 들어가는 독립 뷰어는 제출물이므로, 바꾸면 `verify-embed` 동등성 검사로 의도한 변경인지 확인합니다(CLAUDE.md). |
| 외부 도구 | 배포 zip에 FFmpeg를 넣지 않습니다. `tools install`이 `tools/manifest.json`에 고정한 버전·크기·SHA-256으로 게시자에게서 직접 받고, 다른 PC로 복사하지 말라고 안내합니다. 체크섬이 공개되지 않은 도구(libewf, Sleuth Kit, deepfake-lens)는 수동 설치 안내만 합니다(README, PR #5). |
| 단축키 | 뷰어 단축키(j/k/n/x/1/2/3/0/i/o/Space/,/./Shift+J·K·L/Ctrl+Z·Y/Ctrl+B/Ctrl+K)는 보존합니다. Alt+1~4는 폐기하고 Alt+P·Alt+J·Alt+R을 씁니다(CLAUDE.md, CHANGELOG). |
| 구간 기준 | 구간은 원본에서 찍었는지 프록시에서 찍었는지를 함께 저장하고(스키마 v8), 내보낼 때는 이 기준을 씁니다(CHANGELOG). |
| 가변 프레임 영상 | MP4 클립과 프록시는 원본의 프레임을 모두, 원본 시각 그대로 담습니다. 내보낸 뒤 프레임 수·시각을 원본과 대조해 export-log에 남깁니다. AVI는 고른 간격만 담습니다(CHANGELOG, PR #14). |
| 워크스테이션 신뢰 | 인증 없는 `"app":"frametrace"` 문자열로 워크스테이션을 믿지 않습니다(CHARTER). |
| 계약 | `contracts/`는 해시로 고정한 lazy-contracts 사본입니다. 복구 산출물은 `lazy-evidence-case-v1`로 감싸기를 권합니다(CHARTER). |
| LICENSE | 회사 소유 코드, all rights reserved. 소유자가 710f422에서 `LICENSE`를 지웠고, 패키저(make-portable.ps1·build-release.sh)는 #15부터 LICENSE를 넣지 않습니다. `THIRD_PARTY_NOTICES.md`가 같은 문구를 씁니다. |
| 프로덕션 서명 키 | 로컬 키 서명은 검증했고, 키 보관·배포 방식은 결정 대기입니다(ROADMAP-v3 §2-5). |

## 아직 검증하지 않은 것

실물 DAV·Hikvision 코퍼스, 손상·부분 E01과 Ex01, Windows 실기기 전체 경로, 사건급 대용량 실행, 제3자·법정 검증(ROADMAP-v3 §2). 합성 DAV/HIK 샘플은 레코더 산출물이 아니므로 입력·리먹스 경로만 실증했습니다(ROADMAP-v3 §1).

## 현재 위치 (2026-12-27)

- 기본 가지 `main` = `fe096c0`(PR #14 머지, 12-25 블라인드 점검 결함 수정). 패키지 버전 0.5.0.
- 열린 PR: #7(디자인 토큰), #9·#10(결함 수정), #11(CI), #12(리팩터링), #13(SD 카드 삭제 영상 복구·영상 중심 화면).

## 용어집

| 말 | 뜻 |
|---|---|
| 사건 폴더(case) | `init-case`가 만드는 작업 폴더. 읽기와 출력은 이 폴더와 등록한 원본 루트 안으로 제한합니다. |
| 원본(source) | `register-source`로 등록한 증거 위치. |
| 프록시 | 검토용으로 다시 만든 MP4. 원본이 아니며, 구간을 프록시에서 찍으면 `--from-proxy`로 표시합니다. |
| 마크·메모·태그 | 검토자가 영상에 남긴 판독 결과. 판독완료 = 회색 체크, 중요 = 호박색 깃발, 검증대기 = 보라 물음표. |
| IN/OUT 구간 | 내보낼 시작·끝 지점. 화면에 보이는 장면이 확정된 뒤 그 장면의 시각으로 기록합니다. |
| 카빙 후보 | raw에서 시그니처로 찾은 연속 영상 조각. 검증 전에는 `candidate-unvalidated`. |
| export-log | 내보내기 기록(JSONL). 빠진 시간, 프레임 대조, 옛 프록시 경고를 남깁니다. |
| 감사 로그 | 단계마다 남기는 해시 체인 JSONL. `verify-audit`로 확인합니다. |
| DAV / IMKH | Dahua DVR 영상 형식 / Hikvision 파일 머리. |
| `observed` / `heuristic` | 관측한 사실 / 규칙으로 추정한 값. 이 둘만 주장합니다. |
