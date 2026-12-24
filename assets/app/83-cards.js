// ---- memory cards (GET /api/cards) ----
// An examiner plugs a dashcam card in and gets the review screen: a card with
// videos that was not analysed yet starts by itself after a short countdown
// ([취소] stops it); one already analysed offers its results instead. Only on
// the start screen and only while the form is empty: whatever the examiner
// typed, picked or dropped there is never replaced.
const HC_POLL_MS = 2000, HC_POLL_TIMEOUT_MS = 10000, HC_DELAY_S = 5, HC_KEEP = 50;
let hcCards = [];
let hcUnmounted = [];          // cards Windows shows without a drive letter
let hcSeenAt = 0;              // when the server last told what is plugged in
let hcAuto = null;             // the running countdown: { id, left, timer }
const hcDismissed = new Set(); // cancelled or already tried in this page

// Card id → { dir, done }: the case its analysis went into (as the server
// answered the start) and whether that analysis was seen finished.
function hcResults() {
  const saved = loadPrefs().cardResults;
  return saved && typeof saved === "object" ? saved : {};
}
function hcSaveResult(id, result) {
  const rest = Object.entries(hcResults()).filter(([key]) => key !== id);
  if (result) rest.unshift([id, result]);
  savePrefs({ cardResults: Object.fromEntries(rest.slice(0, HC_KEEP)) });
}
function hcNoteFinished() {
  const st = lastStatus;
  if (!st || st.busy || !["review-ready", "done", "finalized"].includes(st.phase)) return;
  for (const [id, result] of Object.entries(hcResults())) {
    if (!result.done && result.dir === st.case_dir) hcSaveResult(id, { dir: result.dir, done: true });
  }
}
function hcAtHome() { return hStatusSeen && hMode() === "empty" && !FTStore.state.server.lost; }
function hcFree() {
  const dialog = [...document.querySelectorAll('[role="dialog"]')].some(d => d.getClientRects().length);
  return hcAtHome() && document.visibilityState === "visible" && !dialog && !starting && !$("btnStart").disabled
    && !$("sourcePath").value.trim() && !$("caseDir").value.trim() && !(lastStatus && lastStatus.busy);
}
function hcStop() {
  if (hcAuto) clearInterval(hcAuto.timer);
  hcAuto = null;
}

// The card of the open case can hold deleted videos Windows shows only to an
// administrator (status.card_needs_admin): asked once, never by surprise.
let hcAdminLater = "";
function hcAdminRender() {
  const st = lastStatus;
  $("cardAdminBar").hidden = !(st && st.card_needs_admin && !st.busy && hMode() === "project" && hcAdminLater !== st.case_dir);
}
$("btnCardAdmin").addEventListener("click", () => { hcAdminLater = lastStatus ? lastStatus.case_dir : ""; hcAdminRender(); runCaseJob("recoverAdmin"); });
$("btnCardAdminLater").addEventListener("click", () => {
  hcAdminLater = lastStatus ? lastStatus.case_dir : "";
  hcAdminRender();
  toast("작업 메뉴의 '삭제 영상 찾기'에서 언제든 다시 할 수 있습니다.");
});

async function hcPoll() {
  try {
    hcNoteFinished();
    hcAdminRender();
    if (hcAtHome()) {
      // A failing card can hold the answer up: no answer, no countdown.
      const res = await Promise.race([jgetSoft("/api/cards"), new Promise(resolve => setTimeout(resolve, HC_POLL_TIMEOUT_MS, null))]);
      if (res && res.ok && Array.isArray(res.cards)) {
        hcSeenAt = Date.now();
        hcUnmounted = Array.isArray(res.unmounted) ? res.unmounted : [];
        hcSet(res.cards.filter(c => c && c.id && c.root));
      }
    }
  } finally { setTimeout(hcPoll, HC_POLL_MS); }
}
function hcSet(cards) {
  hcCards = cards;
  if (hcAuto && !cards.some(c => c.id === hcAuto.id)) hcStop(); // pulled out
  const known = hcResults();
  const next = cards.find(c => Number(c.video_files) > 0 && !known[c.id] && !hcDismissed.has(c.id));
  if (!hcAuto && next && hcFree()) {
    hcAuto = { id: next.id, left: HC_DELAY_S, timer: setInterval(hcTick, 1000) };
    announce(`${hcTitle(next)} — ${HC_DELAY_S}초 뒤 분석을 시작합니다`);
  }
  hcRender();
}
function hcTick() {
  const card = hcAuto && hcCards.find(c => c.id === hcAuto.id);
  if (!card || !hcFree() || Date.now() - hcSeenAt > 3 * HC_POLL_MS) { hcStop(); hcRender(); return; }
  hcAuto.left -= 1;
  if (hcAuto.left <= 0) hcStart(card); else hcRender();
}

function hcTitle(card) {
  const drive = String(card.root).replace(/[\\/]+$/, "");
  return `메모리카드 ${drive}${card.label ? ` (${card.label})` : ""}`;
}
function hcMeta(card, result) {
  const n = Number(card.video_files) || 0;
  const count = card.complete === false ? (n ? `영상 ${n.toLocaleString()}개 이상` : "파일이 많아 영상 수를 다 세지 못했습니다") : n ? `영상 ${n.toLocaleString()}개` : "보이는 영상 없음 — 포맷했거나 삭제한 카드라면 찾아볼 수 있습니다";
  const state = hcAuto && hcAuto.id === card.id ? `${hcAuto.left}초 뒤 분석을 시작합니다`
    : !result ? "" : result.done ? "분석한 카드입니다" : "분석이 끝나지 않은 카드입니다";
  return [count, state].filter(Boolean).join(" · ");
}
function hcActs(card, result) {
  if (hcAuto && hcAuto.id === card.id) return [["cancel", "취소"], ["start", "지금 시작"]];
  if (!result) return [["start", card.complete !== false && !Number(card.video_files) ? "삭제된 영상 찾기" : "이 카드 분석"]];
  return [["start", "새로 분석"], result.done ? ["open", "결과 열기"] : ["resume", "이어서 분석"]];
}
// Windows sees the card but keeps it closed: usual on a PC set up not to touch
// evidence media. FrameTrace leaves that as it is and says what works.
function hcUnmountedRow(card) {
  const why = card.offline ? `Windows가 이 카드를 오프라인${card.read_only ? "·읽기 전용" : ""}으로 두고 있습니다`
    : "드라이브 문자가 없습니다";
  return `<li class="hc-row" data-unmounted="${Number(card.disk)}"><span class="hc-main"><b>메모리카드 ${esc(fmtBytes(card.total_bytes))} — 바로 열 수 없습니다</b>` +
    `<span class="hc-why">${why}. 증거 카드라면 그대로 두고, 이미징 프로그램으로 만든 이미지 파일(E01·raw)을 넣으십시오.</span></span>` +
    `<span class="hc-acts"><button type="button" data-hc="image">이미지 파일 고르기</button></span></li>`;
}
// The rows are rebuilt only when a card or its buttons change; the countdown
// changes its text alone, so a press on [취소] always meets the same button.
function hcRender() {
  const box = $("cardBox");
  box.hidden = !hcCards.length && !hcUnmounted.length;
  const known = hcResults();
  const rows = hcCards.map(card => [card, hcActs(card, known[card.id])]);
  const shape = JSON.stringify([rows.map(([card, acts]) => [card.id, hcTitle(card), acts]), hcUnmounted]);
  if (box.dataset.shape !== shape) {
    box.dataset.shape = shape;
    box.innerHTML = rows.map(([card, acts]) =>
      `<li class="hc-row"><span class="hc-main"><b>${esc(hcTitle(card))}</b><span class="hc-meta"></span></span><span class="hc-acts">` +
      acts.map(([act, label]) => `<button type="button" data-hc="${act}" data-id="${esc(card.id)}"${acts.length > 1 && label === "새로 분석" ? ' class="quiet"' : ""}>${label}</button>`).join("") +
      `</span></li>`).join("") + hcUnmounted.map(hcUnmountedRow).join("");
  }
  box.querySelectorAll(".hc-meta").forEach((el, i) => {
    const text = hcMeta(rows[i][0], known[rows[i][0].id]);
    if (el.textContent !== text) el.textContent = text;
  });
}

// The ordinary start with the card as its source, so every check of '분석
// 시작' applies and its errors show in the same place. `caseDir` resumes that
// case; otherwise the form's folder counts (empty = a new one).
async function hcStart(card, caseDir) {
  hcStop();
  hcDismissed.add(card.id);
  if (caseDir) setPathField("caseDir", caseDir);
  setPathField("sourcePath", card.root);
  hcRender();
  const res = await startAnalysis();
  if (!res || !res.ok || !res.case_dir) return;
  hcSaveResult(card.id, { dir: res.case_dir, done: false });
  // An empty form again, so the next card can start by itself too.
  setPathField("sourcePath", "");
  setPathField("caseDir", "");
}
$("cardBox").addEventListener("click", async e => {
  const btn = e.target.closest("[data-hc]");
  if (btn && btn.dataset.hc === "image") { $("btnBrowseSource").click(); return; }
  const card = btn && hcCards.find(c => c.id === btn.dataset.id);
  if (!card) return;
  const act = btn.dataset.hc;
  const result = hcResults()[card.id];
  if (act === "cancel") { hcStop(); hcDismissed.add(card.id); hcRender(); announce("자동 분석을 취소했습니다"); return; }
  if (act === "start") { hcStart(card); return; }
  if (act === "resume") { hcStart(card, result.dir); return; }
  setBusy(btn, true, "여는 중…");
  let opened = false;
  try { opened = await hSwitchProject(result.dir); } finally { setBusy(btn, false); }
  if (opened) return;
  // Forgotten only when that folder is really no case any more.
  const at = await jgetSoft("/api/browse?path=" + encodeURIComponent(result.dir));
  if (at.ok && (at.exists === false || at.is_case === false)) { hcDismissed.add(card.id); hcSaveResult(card.id, null); hcRender(); }
});
setTimeout(hcPoll, 0);
