# Changelog

## 0.5.0 — M4 "심화" 1차 (2026-09-06)

- Anomaly findings: `qa anomalies`, auto-scan in `make-report` and examiner pipeline,
  `candidate-finding` report section, hash revalidation flags.
- Evidence viewer: anomaly badge/metric/chip filter, KO/EN chrome i18n,
  j/k same-page partial update, grid event delegation.
- DAV lane aligned to FFmpeg DHAV; Hikvision IMKH lane (`export-hik`, carve/scan).
- Amped FIVE / Magnet DME handoff (`docs/COMMERCIAL_HANDOFF.md`).
- Synthetic DAV/Hik intake harness (`scripts/seed-and-validate-synth-samples.ps1`).
- WinUI thin shell under `gui/winui` (user-local .NET 8, Release x64).

## Unreleased

- 카메라 여러 대가 섞인 DAV: `export-dav`가 채널마다 MP4를 따로 만든다(`<이름>-ch<번호>.mp4`, 내보내기 기록에 채널별 프레임 수).
  ffmpeg가 카메라를 번갈아 섞은 한 영상을 만들던 문제다. 같은 파일로 바로 프록시·클립을 만들려 하면 채널을 알려 주며 거부한다.
- 패키지: 카드에서 꺼낸 영상(extracted·Recovery·recovered·carved)은 이름이 `.`·`package_`로 시작하거나 `.key`로 끝나거나
  `secrets` 폴더 안에 있어도 모두 담는다(맥의 `.Trashes` 포함). 그래도 빠진 것은 README와 `package-manifest.json`에 적고
  `verify-package`가 실패로 알린다.
- 텔레메트리: 위치 문장을 파일 앞 4 MiB만이 아니라 끝까지 읽는다. 추출할 때마다 원본·결과 해시를 감사 레인
  (`evidence/logs/telemetry-log.jsonl`)에 남기고, 기록과 다른 추출은 보고서에 "인증 안 됨"으로 표시한다. 시각 칸이 `-1.00`처럼
  hhmmss가 아니면 시각을 붙이지 않는다.
- 날짜가 깨진 DAV 한 파일이 프레임마다 이상 징후를 하나씩 남기던 문제를 고쳤다(채널마다 한 줄, 개수와 범위).
- 관리 연속성 진술서 4절은 FrameTrace의 감사 레인만 검증한다(카드에서 꺼낸 `*log.jsonl` 제외, `hash-verify.jsonl` 포함).
- Hikvision 내보내기가 실패해도 `artifacts/carved`에 원본 사본이 남지 않는다.
- 이미지: E01(여러 조각 포함)과 FAT32·exFAT raw 이미지를 libewf·Sleuth Kit 없이 바로 연다. 조각마다 든 검사값을 확인하며
  읽고, 전체를 다시 계산한 MD5·SHA-1을 이미지에 저장된 값과 비교한다(`src/ewf.rs`). 남은 영상은 이름과 폴더 그대로 색인하고
  재생할 때 읽는다(`src/native_image.rs`). libewf는 E01을 raw로 추출할 때만, Sleuth Kit은 NTFS 등에만 필요하다.
- 삭제 영상 찾기: 파일을 늘 같은 크기로 만드는 블랙박스는 새 녹화 뒤쪽에 옛 영상이 남는다. 이 부분을 도구 없이도 찾고,
  원래 어느 파일이었는지 기록에서 추정해 적는다. 1초가 안 되는 AVI 조각도 찾는다.
- 새 녹화 안에서 찾은 옛 영상 조각에 새 녹화의 시각이 붙던 문제를 고쳤다. 조각에는 시각을 붙이지 않고 원래 파일을 추정으로 적는다.
- 영상을 재생하지 못하면 회색 화면 대신 이유를 알려 준다.
- 덮어쓴 순서: 지워진 영상마다 그 자리에 나중에 저장된 파일을 기록 순서대로 보여 준다(`src/place_history.rs`).
- 의뢰인용 요약: 결과물 화면의 [의뢰인용 요약 만들기](`frametrace client-summary`)가 사고 시각 앞뒤의 영상 상태를 쉬운 말
  한 장으로 만든다. 블랙박스 시계가 틀리면 차이를 넣어 실제 시각으로 적는다.
- 증거 보호 설정 때문에 Windows가 열지 않은 카드를 꽂으면 이유와 할 일을 알려 준다. 설정은 바꾸지 않는다.
- 다시 묶은 AVI의 소리·센서 자료 길이가 참조 영상의 값으로 표시되던 문제를 고쳤다.
- 화면 개편: 영상이 화면 대부분을 차지하고, 왼쪽은 촬영 시간순 한 줄 목록, 메모는 영상 바로 아래. 필터와 상세 정보는
  버튼으로 연다. 시작 화면과 작업 시트는 필요한 것만 보이고, 보고서를 만들면 "보고서 열기"가 맨 위에 온다. 카드 모양 목록은
  정렬·표시에서 고를 수 있다(`docs/ui-rebuild-contract.md` §31).
- 카드 복구: 폴더 기록까지 사라진 영상과 앞부분이 덮어쓰인 영상도 빈 영역에서 찾아 꺼낸다. 다른 카드이거나 그 뒤에 다시 녹화한
  카드는 거부한다. 꺼낸 영상은 패키지와 보고서에 들어간다.
- 카빙(carve-file): 영상 후보 한도 64 → 50,000개(사진은 따로 셈), Dahua DAV·MPEG-PS를 한 파일로, M2TS(192바이트) 지원, ftyp 없는
  MP4, 헤더 없는 H.264/H.265/AVI 프레임의 재생용 파일 생성, 색인된 영상과 같은 것은 중복으로 표시, 이어하기 기록 경량화.
- SD카드를 꽂으면 자동으로 분석하고, 카드에서 삭제된 영상(FAT32·exFAT)을 찾아 케이스로 꺼낸다(`docs/WINDOWS_USAGE.md`).
- 검토: 사고 시각으로 이동, 재생 위치의 기기 시각, `m` 메모, 키보드로 옮기면 바로 재생, 블랙뷰·한글 채널 이름, 앞뒤 채널 구간 함께 지정, 구간 지정 영상 일괄 내보내기, 점검 목록에서 해당 영상 보기.
- 새 케이스 폴더는 `case-<초>` 대신 증거 이름과 날짜로 짓는다.
- 삭제 영상 찾기(scan-deleted): Sleuth Kit이 없는 PC에서도 FAT32·exFAT 이미지의 삭제 엔트리(삭제된 폴더 안, 빈 클러스터에 남은
  디렉터리 포함)를 내장 리더(`src/fatfs.rs`)로 찾고 도구 없이 읽어낸다. 후보 행의 source는 `fat-entry`. 같은 읽기에서
  빈 영역의 영상(시그니처, 헤더 없는 프레임)도 찾는다. Sleuth Kit이 있으면 그대로 Sleuth Kit을 쓴다(NTFS는 항상).
- 워크스테이션 UI 재구축: 단일 통합 화면(단계 1~4 위저드 폐지). 뷰어는 iframe 없이 같은 문서에서 호스팅되고
  standalone/패키지 뷰어와 같은 조각·번들을 쓴다. 분석 진행은 상단 칩 + 작업 시트(비차단), 결과물은 우측 시트
  (점검표 + "보고서 생성·패키징" 1개 + 접힌 고급). 빈 상태는 "증거 넣기"·"이전 프로젝트" 두 블록.
- 단축키: Alt+1~4 폐기, Alt+P(프로젝트 전환)·Alt+J(작업 시트)·Alt+R(결과물 시트) 추가. 뷰어 단축키는 불변.
- 보고서 머리말에 판독 마크 범례(판독완료 = 회색 체크 · 중요 = 호박색 깃발 · 검증대기 = 보라 물음표).
- 프레임·시각 정확성: 헤더 없는 영상 재구성(`repair-video`, DAV 대체 경로)이 B프레임 영상의 첫 장면들을 잃던 것,
  29.97fps에서 `,`/`.` 이동·IN 지점·캡처 시각이 한 프레임 어긋나던 것, 프레임이 하나도 없는 구간이 클립으로
  나오던 것을 고침. DAV 대체 경로는 25fps 고정 대신
  프레임 카운터로 추정한 프레임레이트를 쓰고, 추정이라는 것과 클립에 없는 녹화 시간을 적는다(export-log `es_frame_rate`).
  가변 프레임 영상에서도 `,`/`.`이 바로 앞뒤 장면으로 간다.
  IN·OUT·캡처는 화면의 장면이 확정된 뒤에 그 장면의 시각으로 기록하고, 확정하지 못하면 기록하지 않고 알린다.
- 구간 내보내기: IN·OUT은 플레이어에 보이는 시각을 따른다(시작 시각이 0이 아닌 MP4·WebM 포함, 프록시로 본 구간은
  `--from-proxy`). OUT 뒤의 프레임이 더 들어가지 않는다. 원본의 영상이 구간 끝보다 먼저 끝나면 알리고 export-log에
  `missing_seconds`를 남긴다.
  파일이 시작되기 전부터 잡은 구간은 빠진 앞부분을 알린다(`missing_at_start_seconds`).
- 구간은 원본에서 찍었는지 프록시에서 찍었는지를 함께 저장한다(사건 DB 스키마 v8, 이력·병합·서명·`export-marks` 포함).
  내보낼 때는 지금 무엇을 재생 중인지가 아니라 이 기준을 쓴다. `export-marks`에서 구간이 빠지던 것도 고침.
  제출용 표기 문구에 `%`가 있으면 표기 전체가 사라지던 것, 출력 이름의 `%`·`'`로 표기·썸네일이 실패하던 것을 고침.
- 간격이 고르지 않은(가변 프레임) 영상: MP4 클립과 프록시가 원본의 프레임을 모두, 원본 시각 그대로 담는다. ffmpeg 기본값은
  고른 간격으로 옮기며, 버전에 따라 프레임을 겹치거나 뺐다. 내보낸 뒤 프레임 수와 시각을 원본과 대조해 export-log에 남기고
  (`source_pictures`, `clip_pictures`, `max_picture_time_error_seconds`) 다르면 알린다. AVI는 고른 간격만 담을 수 있다.
  이전 버전이 만든 프록시는 가변 프레임 영상에서 장면의 시각이 원본과 다를 수 있다. 저절로 다시 만들지 않으므로
  `make-proxy <사건 폴더> <영상 ID>`로 다시 만들고 뷰어를 새로 고친 뒤 구간을 다시 찍는다. 여러 개면 가장 새 프록시를 쓴다.
  시각이 다른 옛 프록시가 사건에 있으면 프록시에서 찍은 구간을 내보낼 때 경고하고 export-log에 남긴다(`outdated_proxies`).
  저장된 구간에는 어느 프록시에서 찍었는지가 없으므로 다시 만든 뒤에도 알린다.
- AVI 원본에서 OUT이 놓인 마지막 장면이 클립에서 빠지던 것을 고침.
- 클립이 구간보다 짧다는 등의 경고가 워크스테이션의 내보내기 완료 창에도 나온다.
- 원본의 시작 시각을 확인할 수 없으면 구간을 0초 기준으로 자르지 않고 거부한다.
- DAV: 녹화 도중 시계가 바뀐 시간을 녹화 시간으로 세지 않고 따로 알린다(`clock_jumps`).
- 헤더 없는 영상 재구성이 옛 ffmpeg(6.0에서 확인)에서 프레임 대부분을 잃던 것을 고침.
- 쓰다 만 사건 DB 백업이나 표기 글꼴이 완성된 파일의 이름으로 남지 않는다.
- GPS: 체크섬이 틀리거나 위성 수신이 없던 NMEA 문장은 위치로 쓰지 않고, 체크섬이 없어 확인할 수 없는 문장은 쓰되 표시하며(개수는 note에 기록), 시각 없는 점이 경로 앞으로 몰리지 않는다.
- 카빙 보고서의 크기 표기를 뷰어·사건 보고서와 같은 기준(1 MB = 1,048,576 B)으로 맞춤.
- 케이스 안의 기록·결과 폴더가 케이스 밖을 가리키는 링크면 명령과 케이스 열기를 거부한다(읽기만 하는 폴더는 링크여도 된다).
- 롤백: `FRAMETRACE_UI=legacy`로 기동하면 1릴리스 동안 이전 화면(iframe 뷰어)을 쓴다.

## 0.4.0 — M3 "제품화" + M2 완료 (2026-08-30)

- 이중 바이너리: `frametrace-app.exe`(콘솔 없는 검수 런처, 시작 실패 시 메시지 박스) + `frametrace.exe`(CLI).
- 휴대용 배포: `scripts/make-portable.ps1` → exe·문서·tools 안내를 포함한 zip.
- 보고서: "인쇄 / PDF로 저장" 버튼, 인쇄 레이아웃 강화(표 머리 반복, 제목-표 페이지 나눔 규칙).
- 런처: 뷰어에서 내려받은 판독 마크 JSON을 업로드해 `import-marks` → 보고서 갱신.
- 접근성: 그리드 카드 키보드 포커스/활성화, 히스토그램 라벨 10px+aria-label,
  `검증 대기` 칩 대비(AA), 태그 칩 팔레트 색(#1c5d8f), 단축키 모달 포커스 이동, 태그 입력 포커스 유지.
- DAV(구현은 0.3.0에서 시작, 본 버전에서 검증 확장): 실 H.264 기반 리먹스 E2E 통합 테스트.

## 0.3.0 — M2 "복원력" (2026-08-30)

- Dahua DAV 1종 파서: DHAV 컨테이너 워커(프레임 타입/채널/페이로드), 비디오 ES 추출,
  ffmpeg h264/hevc 리먹스, `export-dav` 명령(export-log 체인 기록).
  **실장비 샘플 검증은 대기** — 합성 컨테이너 + 실 H.264 ES로 E2E 검증 완료.
- 뷰어: 삭제 영상 후보(kind `candidate`) 레코드·출처 필터·`action: "recover"` 선택 내보내기.
- CLI `recover-batch`: 선택 목록 일괄 inode 복구(개별 tsk-audit + 배치 체인 기록).
- ffprobe JSON 파싱을 serde로 전환(손작성 파서 제거), format.duration 우선 순위 유지.
- libewf 라운드트립 통합 테스트 추가 — libewf 설치 시 CI에서 자동 활성화(현재 skip).

## 0.2.0 — M1 "신뢰성" (2026-08-30)

- 단일 exe 검수 런처(`serve.rs`): INPUT 위저드(폴더/E01), 파이프라인 구동, /media Range 스트리밍,
  경로 컨테인먼트. 결과 보고서 확장(발견·분석 기법, 처리 체인, 판독 마크).
- 테스트 77 → 90+ (serve/report 단위 + 서버 소켓 통합), ffmpeg 실실행 통합 테스트 CI 편입.
- 썸네일/validate-batch 병렬화(워커풀, 감사 append 직렬화로 체인 보존).
- 감사로그: 배타락 + append + fsync 원자화, 불완전 꼬리(중단 쓰기) 거부/별도 보고.
- 프로세스 타임아웃: probe 120초, `import-e01`/`export-video`/`recover-inode --timeout`.
- 케이스 상태파일 원자적 쓰기, `unique_path` 덮어쓰기 버그 수정, ewfexport 부분 raw 정리.
- 뷰어: 썸네일 외부화(1만 건 HTML 195MB→13.5MB), 4~5열 밀도, 좌우 드래그 스플리터, 대형 플레이어,
  강제 다크모드 방어, 대시보드 헤더 버그 수정. CSS 게이트(scripts/check-css.mjs).
- ffprobe `format.duration` 우선, 빈 케이스 make-review 안내, 문서 동기화(스키마 v3, 전제조건 등).
