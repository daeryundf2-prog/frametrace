// --- Incident time: from the search box to the video that shows it, and the
// device's clock at the playhead ---
// Both use only a time written in the file's own name: the device's clock,
// labelled so. A file-modification time is this computer's clock, a folder
// may be named after its export, and the timeline of a joined or repaired
// file is not the device's (gaps, lost heads): none of them count.

// "14:32", "14:32:07", "2026-12-22 14:32:07", "20261222 143207" → {day, sec}
// (seconds of the day; day null when not typed), else null. A name such as
// 20261222_143207 stays an ordinary search.
function parseIncidentInput(text) {
  const value = String(text || "").trim();
  const m = /^(?:(20\d{2})[-./]?(0[1-9]|1[0-2])[-./]?(0[1-9]|[12]\d|3[01])[ T]+)?([01]?\d|2[0-3]):([0-5]\d)(?::([0-5]\d))?$/.exec(value)
    || /^(20\d{2})[-./]?(0[1-9]|1[0-2])[-./]?(0[1-9]|[12]\d|3[01])[ T]+([01]\d|2[0-3])([0-5]\d)([0-5]\d)$/.exec(value);
  if (!m || (m[1] && !validDeviceDay(`${m[1]}-${m[2]}-${m[3]}`))) return null;
  return { day: m[1] ? `${m[1]}-${m[2]}-${m[3]}` : null, sec: Number(m[4]) * 3600 + Number(m[5]) * 60 + Number(m[6] || 0) };
}
// The device clock of a record's first frame as seconds on a zone-free scale
// (never through the browser's time zone: a DST gap must not shift it).
function wallStart(record) {
  if (!record || record.kind === "history" || record.indexStatus === "stale" || record.pictureSpan === false || record.fragment || record.kind === "joined" || record.kind === "repaired") return null;
  const parsed = fileRecordingTime(record);
  const start = parsed && parsed.source === "name" ? Date.parse(parsed.wall + "Z") / 1000 : NaN;
  return Number.isFinite(start) ? start : null;
}
function wallText(seconds) {
  const iso = new Date(Math.floor(seconds) * 1000).toISOString();
  return { day: iso.slice(0, 10), time: iso.slice(11, 19) };
}

// Longest a video of unknown length (before ffprobe ran) is taken to last.
const INCIDENT_MAX_UNKNOWN_S = 180;
let incidentStarts = { of: null, list: [] };
function incidentCandidates() {
  if (incidentStarts.of === records && incidentStarts.list.length) return incidentStarts.list;
  const list = records.map(record => ({ record, start: wallStart(record) })).filter(item => item.start !== null);
  list.sort((a, b) => a.start - b.start);
  const nextOf = new Map(); // folder + channel → start of the following video
  const intervals = [];
  for (let i = list.length - 1; i >= 0; i--) {
    const { record, start: origin } = list[i];
    const lane = JSON.stringify([record.volumeKey || record.imagePath, record.partitionOffset ?? record.offset, record.dirPath, record.channelCode]);
    const next = nextOf.get(lane);
    const fallback = Number.isFinite(record.duration) && record.duration > 0 ? record.duration
      : Math.min(INCIDENT_MAX_UNKNOWN_S, next > origin ? next - origin : INCIDENT_MAX_UNKNOWN_S);
    const spans = Array.isArray(record.pictureSpan) ? record.pictureSpan : [record.pictureSpan];
    for (const span of spans) {
      intervals.push({ record, origin, start: origin + (span?.start ?? 0),
        end: origin + (span?.end ?? fallback), guessed: span?.guessed ?? true });
    }
    nextOf.set(lane, origin);
  }
  intervals.reverse();
  incidentStarts = { of: records, list: intervals };
  return intervals;
}
// The videos covering the moment, else the one that starts closest to it.
function findIncident(at) {
  const channel = selectedRecord()?.channelCode || "F";
  const live = item => item.record.kind === "video"; // before a recovered copy of it
  const order = (a, b) => a.guessed - b.guessed || live(b) - live(a) || (b.record.channelCode === channel) - (a.record.channelCode === channel) || nameCollator.compare(String(a.record.name), String(b.record.name));
  const list = incidentCandidates();
  const covering = list.filter(item => item.start <= at && at < item.end).sort(order);
  if (covering.length) {
    // Overlapping cameras yield one file. The best measured interval
    // sorts first, while disjoint intervals leave their gap uncovered.
    const seen = new Set();
    const hits = covering.filter(({ record }) => !seen.has(record) && seen.add(record));
    return { hits, exact: true };
  }
  let best = null;
  for (const item of list) {
    const gap = at < item.start ? item.start - at : at - item.end;
    if (!best || gap < best.gap || (gap === best.gap && order(item, best) < 0)) best = { ...item, gap };
  }
  return { hits: best ? [best] : [], exact: false };
}

function playerOrigin(record) {
  return record && Number.isFinite(record.sourceStart) && !playsProxy(record)
    ? Math.max(0, record.sourceStart) : 0;
}
function seekWhenReady(video, seconds, record = selectedRecord()) {
  if (!video || !(seconds >= 0)) return;
  const go = () => {
    const target = playerOrigin(record) + seconds;
    video.currentTime = target >= video.duration ? Math.max(0, video.duration - 0.000001) : target;
  };
  if (video.readyState >= 1) go(); else video.addEventListener("loadedmetadata", go, { once: true, signal: ftSignal });
}

// Enter in the search box. Returns false when the text is no time.
function jumpToIncident(text) {
  const typed = parseIncidentInput(text);
  if (!typed) return false;
  const days = new Set(incidentCandidates().flatMap(item => [wallText(item.start).day, wallText(item.end - 0.000001).day]));
  if (!days.size) { toast(t("incident.noTimes")); return true; }
  const day = typed.day || (state.dateFrom && state.dateFrom === state.dateTo ? state.dateFrom : days.size === 1 ? [...days][0] : null);
  if (!day) { toast(tf("incident.needDay", { day: [...days].sort()[0], time: text.trim() })); return true; }
  const at = Date.parse(`${day}T00:00:00Z`) / 1000 + typed.sec;
  const { hits, exact } = findIncident(at);
  const hit = hits[0];
  const nameOf = item => item.record.originalName || item.record.name || item.record.id;
  const show = () => {
    focusRecordId(hit.record.id);
    render();
    // Out of the search box, so i / o / 1 / 2 work on the video right away.
    const card = els.recordGrid.querySelector(`.card[data-id="${CSS.escape(hit.record.id)}"]`);
    card?.focus({ preventScroll: true });
    card?.scrollIntoView({ block: "nearest" });
    if (exact && selectedRecord()?.id === hit.record.id) seekWhenReady(currentVideo(), at - hit.origin, hit.record);
    const time = wallText(at).time;
    toast(exact
      ? tf(hit.guessed ? "incident.maybe" : "incident.found", { time, name: nameOf(hit) }) + (hits.length > 1 ? tf("incident.also", { names: hits.slice(1, 4).map(nameOf).join(", ") }) : "")
      : tf("incident.nearest", { time, name: nameOf(hit), start: wallText(hit.start).time }));
  };
  if (indexInList(filteredRecords(), hit.record.id) >= 0) { show(); return true; }
  const item = toast(tf("incident.hidden", { name: nameOf(hit) }));
  if (item) {
    const btn = document.createElement("button");
    btn.type = "button";
    btn.className = "quiet toast-action";
    btn.textContent = t("incident.clearFilters");
    btn.addEventListener("click", () => { dismissToast(item); clearAllFilters(); show(); });
    item.insertBefore(btn, item.querySelector(".toast-close"));
  }
  return true;
}

// "기기 시각 14:32:07" beside the title while a video with a clock is shown.
function renderPlayheadClock() {
  const el = document.getElementById("playheadClock");
  if (!el) return;
  const video = currentVideo();
  const start = video ? wallStart(selectedRecord()) : null;
  el.hidden = start === null;
  if (start === null) return;
  const text = tf("incident.clock", { time: wallText(start + Math.max(0, (Number(video.currentTime) || 0) - playerOrigin(selectedRecord()))).time });
  if (el.textContent !== text) el.textContent = text;
}
