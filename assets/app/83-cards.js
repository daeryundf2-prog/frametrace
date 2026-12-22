// ---- memory cards (GET /api/cards) ----
// An examiner plugs a dashcam card in and gets the review screen: a card with
// videos that was not analysed yet starts by itself after a short countdown
// ([취소] stops it); one already analysed offers its results instead. Only on
// the start screen, and never while the examiner is filling in the form.
const HC_POLL_MS = 2000, HC_DELAY_S = 5, HC_KEEP = 50;
let hcCards = [];
let hcAuto = null;            // the running countdown: { id, left, timer }
const hcDismissed = new Set(); // cancelled or already tried in this page
let hcTouched = false;         // the examiner typed in the form
let hcStarted = null;          // { id, root, before } of the start awaiting its case folder

function hcResults() {
  const saved = loadPrefs().cardResults;
  return saved && typeof saved === "object" ? saved : {};
}
function hcSaveResult(id, caseDir) {
  const rest = Object.entries(hcResults()).filter(([key]) => key !== id);
  if (caseDir) rest.unshift([id, caseDir]);
  savePrefs({ cardResults: Object.fromEntries(rest.slice(0, HC_KEEP)) });
}
function hcAtHome() { return hStatusSeen && hMode() === "empty" && !FTStore.state.server.lost; }
function hcFree() {
  const dialog = [...document.querySelectorAll('[role="dialog"]')].some(d => d.getClientRects().length);
  return hcAtHome() && !hcTouched && !starting && !dialog && !(lastStatus && lastStatus.busy);
}
function hcStop() {
  if (hcAuto) clearInterval(hcAuto.timer);
  hcAuto = null;
}

async function hcPoll() {
  try {
    if (hcAtHome()) {
      const res = await jgetSoft("/api/cards");
      if (res.ok && Array.isArray(res.cards)) hcSet(res.cards.filter(c => c && c.id && c.root && Number(c.video_files) > 0));
    }
  } finally { setTimeout(hcPoll, HC_POLL_MS); }
}
function hcSet(cards) {
  hcCards = cards;
  if (hcAuto && !cards.some(c => c.id === hcAuto.id)) hcStop(); // pulled out
  const known = hcResults();
  const next = cards.find(c => !known[c.id] && !hcDismissed.has(c.id));
  if (!hcAuto && next && hcFree()) {
    hcAuto = { id: next.id, left: HC_DELAY_S, timer: setInterval(hcTick, 1000) };
    announce(`${hcTitle(next)} — ${HC_DELAY_S}초 뒤 분석을 시작합니다`);
  }
  hcRender();
}
function hcTick() {
  const card = hcAuto && hcCards.find(c => c.id === hcAuto.id);
  if (!card || !hcFree()) { hcStop(); hcRender(); return; }
  hcAuto.left -= 1;
  if (hcAuto.left <= 0) hcStart(card); else hcRender();
}

function hcTitle(card) {
  const drive = String(card.root).replace(/[\\/]+$/, "");
  return `메모리카드 ${drive}${card.label ? ` (${card.label})` : ""}`;
}
function hcRender() {
  const box = $("cardBox");
  box.hidden = !hcCards.length;
  const known = hcResults();
  const html = hcCards.map(card => {
    const count = `영상 ${Number(card.video_files).toLocaleString()}개${card.complete === false ? " 이상" : ""}`;
    const auto = hcAuto && hcAuto.id === card.id;
    const state = auto ? `${hcAuto.left}초 뒤 분석을 시작합니다` : known[card.id] ? "분석한 카드입니다" : "";
    const acts = auto ? [["cancel", "취소"], ["start", "지금 시작"]]
      : known[card.id] ? [["again", "다시 분석"], ["open", "결과 열기"]] : [["start", "이 카드 분석"]];
    return `<li class="hc-row"><span class="hc-main"><b>${esc(hcTitle(card))}</b><span class="hc-meta">${[count, state].filter(Boolean).map(esc).join(" · ")}</span></span>` +
      `<span class="hc-acts">${acts.map(([act, label]) => `<button type="button" data-hc="${act}" data-id="${esc(card.id)}"${act === "again" ? ' class="quiet"' : ""}>${label}</button>`).join("")}</span></li>`;
  }).join("");
  if (box.dataset.html === html) return; // keeps focus on an unchanged row
  const active = document.activeElement;
  const held = active && active.dataset && active.dataset.hc ? [active.dataset.hc, active.dataset.id] : null;
  box.dataset.html = html;
  box.innerHTML = html;
  if (held) {
    const again = [...box.querySelectorAll("[data-hc]")].find(b => b.dataset.hc === held[0] && b.dataset.id === held[1]);
    if (again) again.focus();
  }
}

// The ordinary start with the card as its source and a new case folder, so
// every check of '분석 시작' applies and its errors show in the same place.
function hcStart(card) {
  hcStop();
  hcDismissed.add(card.id);
  hcStarted = { id: card.id, root: card.root, before: FTStore.state.project.caseDir };
  setPathField("caseDir", "");
  setPathField("sourcePath", card.root);
  hcRender();
  $("btnStart").click();
}
// The new case folder is known once the server reports the run.
FTStore.on("change", () => {
  if (!hcStarted || FTStore.state.ui.home) return;
  const dir = FTStore.state.project.caseDir;
  if (!dir || dir === hcStarted.before) return;
  if ($("sourcePath").value.trim() === hcStarted.root) hcSaveResult(hcStarted.id, dir);
  hcStarted = null;
});
$("cardBox").addEventListener("click", async e => {
  const btn = e.target.closest("[data-hc]");
  const card = btn && hcCards.find(c => c.id === btn.dataset.id);
  if (!card) return;
  const act = btn.dataset.hc;
  if (act === "cancel") { hcStop(); hcDismissed.add(card.id); hcRender(); announce("자동 분석을 취소했습니다"); return; }
  if (act !== "open") { hcStart(card); return; }
  setBusy(btn, true, "여는 중…");
  let opened = false;
  try { opened = await hSwitchProject(hcResults()[card.id]); } finally { setBusy(btn, false); }
  // Its folder is gone or holds nothing: the card can be analysed again.
  if (!opened) { hcDismissed.add(card.id); hcSaveResult(card.id, ""); hcRender(); }
});
$("inputCard").addEventListener("input", e => { if (e.isTrusted) { hcTouched = true; hcStarted = null; } });
setTimeout(hcPoll, 0);
