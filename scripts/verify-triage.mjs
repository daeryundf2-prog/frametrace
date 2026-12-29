// Triage shortcuts of the review viewer, in a real browser against the REAL
// server (isolated config, generated clips named like a Korean dashcam's):
//
//   u. (no browser) which video covers a moment: only the device clock in a
//      file's own name, never the timeline of a joined or repaired file
//   a. 전방/후방 in a file name is its channel; 듀얼 재생 pairs the two
//   b. a card moved to with the keyboard plays; a clicked one does not
//   c. the title shows the device clock at the playhead
//   d. a time in the search box + Enter opens the video of that moment at
//      that moment; hidden by a filter it offers to clear the filters; a
//      file name with digits is still an ordinary search
//   e. m writes the note, Esc returns to the card, and the next mark key
//      keeps the note
//   f. i / o during dual playback set both channels in one undoable step;
//      구간 지정 영상 모두 내보내기 writes one clip per range
//   g. a count in the finalize checklist opens exactly those videos
//
//   node scripts/verify-triage.mjs [--shots DIR]
import { mkdtempSync, mkdirSync, readdirSync, readFileSync, rmSync } from 'node:fs';
import { join, dirname } from 'node:path';
import { tmpdir } from 'node:os';
import { fileURLToPath } from 'node:url';
import { spawnSync } from 'node:child_process';
import { createRequire } from 'node:module';
import vm from 'node:vm';
import { startIsolatedServer } from './lib/isolated-server.mjs';

const root = join(dirname(fileURLToPath(import.meta.url)), '..');
const at = process.argv.indexOf('--shots');
const shots = at > 0 ? process.argv[at + 1] : '';
let failed = 0;
const check = (name, ok, detail = '') => { if (!ok) failed++; console.log(`${ok ? 'PASS' : 'FAIL'}  ${name}${detail ? '  — ' + detail : ''}`); };
const until = async (fn, ms = 15000) => { const end = Date.now() + ms; for (;;) { const v = await fn().catch(() => null); if (v) return v; if (Date.now() > end) return null; await new Promise((r) => setTimeout(r, 100)); } };

{
  const record = (id, name, extra = {}) => ({ id, name, originalPath: name, kind: 'video', channelCode: null, dirPath: '', duration: 60, pictureSpan: { start: 0, end: 60, guessed: false }, ...extra });
  const records = [
    record('front', '20261222_143000_F.mp4', { channelCode: 'F' }),
    record('rear', '20261222_143000_R.mp4', { channelCode: 'R' }),
    record('copy', '20261222_143000_F.mp4', { channelCode: 'F', kind: 'filesystem' }),
    record('joined', '20261222_143000_F_joined.mp4', { kind: 'joined', duration: 600 }),
    record('repaired', '20261222_144000_F.mp4', { kind: 'repaired' }),
    record('folder', '20261222_150000_export/ch01.mp4'),
    record('unprobed', '20261222_160000.mp4', { duration: null, pictureSpan: null }),
    record('late', '20261222_235930.mp4'),
    record('nodate', '20260230_100000.mp4'),
  ];
  const src82 = readFileSync(join(root, 'assets/viewer/82-incident.js'), 'utf8');
  const src30 = readFileSync(join(root, 'assets/viewer/30-records.js'), 'utf8').replace(/\r\n/g, '\n');
  const parse = src30.slice(src30.indexOf('const TIME_PATTERNS'), src30.indexOf('function recordingTimeFor'));
  const context = vm.createContext({ records, state: {}, nameCollator: new Intl.Collator('ko'), selectedRecord: () => null });
  vm.runInContext(parse + src82, context);
  const find = (day, time) => { const r = context.findIncident(Date.parse(`${day}T${time}Z`) / 1000); return (r.exact ? '=' : '~') + r.hits.map((h) => h.record.id + (h.guessed ? '?' : '')).join(','); };
  check('u. the live video first, then its channel, then a recovered copy', find('2026-12-22', '14:30:30') === '=front,rear,copy', find('2026-12-22', '14:30:30'));
  check('u. a joined or repaired file covers no moment', find('2026-12-22', '14:33:00').startsWith('~') && find('2026-12-22', '14:40:10').startsWith('~') && context.wallStart(records[3]) === null);
  check('u. the date of a folder is no recording time', find('2026-12-22', '15:00:10').startsWith('~'));
  check('u. an unknown length is marked as a guess', find('2026-12-22', '16:01:00') === '=unprobed?', find('2026-12-22', '16:01:00'));
  check('u. past midnight', find('2026-12-23', '00:00:10') === '=late', find('2026-12-23', '00:00:10'));
  const probe = src30.slice(src30.indexOf('function rawProbe('), src30.indexOf('function streamRate('));
  vm.runInContext(probe, context);
  const audio = { codec_type: 'audio', duration: '60' };
  const span = streams => context.pictureSpan({ ffprobe_ok: true, ffprobe: { streams, format: { start_time: '0', duration: '60' } } });
  context.records = [
    record('tail', '20261222_170000.mp4', { pictureSpan: span([{ codec_type: 'video', start_time: '0', duration: '10' }, audio]) }),
    record('audio', '20261222_170000.wav', { pictureSpan: span([audio]) }),
    record('history', '20261222_170000.mp4', { kind: 'history' }),
    record('stale', '20261222_170000_F.mp4', { indexStatus: 'stale' }),
    record('container', '20261222_180000.mp4', { pictureSpan: null }),
  ];
  check('u. only a current video track confirms a frame', find('2026-12-22', '17:00:09') === '=tail');
  check('u. audio past the last frame gives no coverage', find('2026-12-22', '17:00:10').startsWith('~'));
  check('u. container length alone is a guess', find('2026-12-22', '18:00:09') === '=container?');
  const video = { codec_type: 'video', start_time: '0' };
  const tagged = { ...video, tags: { DURATION: '00:00:10.000000000' } };
  check('u. a Matroska track tag bounds the picture', span([tagged, audio]).end === 10 && !span([tagged, audio]).guessed);
  check('u. the only track is as long as its file', span([video]).end === 60 && !span([video]).guessed);
  check('u. with sound beside it that length is a guess', span([video, audio]).end === null && span([video, audio]).guessed);
  const picture = (start, duration) => ({ ...video, start_time: String(start), duration: String(duration) });
  const cover = { ...picture(0, 60), disposition: { attached_pic: 1 } };
  context.records = [
    record('dual', '20261222_235959.mp4', { pictureSpan: span([cover, picture(0, 1), picture(0, 3), picture(5, 1), audio]) })
  ];
  check('u. overlapping cameras yield one file', find('2026-12-22', '23:59:59') === '=dual');
  check('u. longer camera past midnight', find('2026-12-23', '00:00:01') === '=dual');
  check('u. covers and audio do not fill a gap', find('2026-12-23', '00:00:02') === '~dual');
  check('u. later camera retains its offset', find('2026-12-23', '00:00:04') === '=dual');
  context.records = records;
  const channels = vm.createContext({ t: (k) => k });
  vm.runInContext(src30.slice(src30.indexOf('// BlackVue:'), src30.indexOf('function channelLabel')) + src30.slice(src30.indexOf('function pairKeyOf'), src30.indexOf('// PERF-06: pair key')), channels);
  const channel = (p) => channels.channelCodeOf({ originalPath: p, name: p.split('/').pop() });
  const key = (p) => channels.pairKeyOf({ originalPath: p });
  const named = { 'BlackVue/20260909_083000_NF.mp4': 'F', 'BlackVue/20260909_083000_ER.mp4': 'R', 'a/REC_2026_09_08_23_15_00_F.MP4': 'F', 'DCIM/REAR/REAR_20260908_010000.MP4': 'R', 'x/20261222_143000_전방.mp4': 'F', 'x/cam-r1.mp4': 'R',
    '건물 내부/ch1.mp4': null, 'x/trip_final.mp4': null, 'x/my_backup.mp4': null, 'x/clip.flv': null, 'x/clip.rm': null, 'x/20260909_083000.mp4': null };
  const wrong = Object.entries(named).filter(([p, want]) => channel(p) !== want).map(([p]) => `${p} → ${channel(p)}`);
  check('u. the channel of the names dashcams really write, and of no other name', wrong.length === 0, wrong.join(', '));
  const same = [['BlackVue/20260909_083000_NF.mp4', 'BlackVue/20260909_083000_NR.mp4'], ['DCIM/FRONT/FRONT_1.MP4', 'DCIM/REAR/REAR_1.MP4'], ['c/전방/1200.mp4', 'c/후방/1200.mp4'], ['a/1200_F.mp4', 'a/1200_R.mp4']];
  const apart = [['BlackVue/20260909_083000_NF.mp4', 'BlackVue/20260909_083000_ER.mp4'], ['day1/1200_F.mp4', 'day2/1200_R.mp4'], ['a/1200_F.mp4', 'a/1201_R.mp4']];
  check('u. front and rear of one moment pair, others do not', same.every(([a, b]) => key(a) === key(b)) && apart.every(([a, b]) => key(a) !== key(b)), JSON.stringify([...same, ...apart].map(([a, b]) => [key(a), key(b)])));
  // Older footage found inside a newer recording: that recording's name, time,
  // kind and camera are not the footage's.
  const made = vm.createContext({
    t: (k) => k, tf: (k, v) => `${k} ${v.file || v.at}`, fmtBytes: String, fileUrl: String, normalizePath: String,
    absolutizeArtifactPath: String, extOfPath: () => 'avi', recoveryReadByKey: new Map(), validationsByPath: new Map(),
    untrustedValidationsByPath: new Map(), validationFlagsByPath: new Map(), recordStatusOf: () => ({ status: '' }),
  });
  vm.runInContext(src30.slice(src30.indexOf('const TIME_PATTERNS'), src30.indexOf('function channelLabel')) +
    src30.slice(src30.indexOf('function fitsUnhashed'), src30.indexOf('const validationFlagsByPath')) +
    src30.slice(src30.indexOf('function recoveryKey'), src30.indexOf('const recoveryPreviewKeys')) +
    src30.slice(src30.indexOf('function isDeletedEntry'), src30.indexOf('// A playable derived copy')) + src82, made);
  const row = { id: 'tframes:1', source: 'allocated-tails', stream: 'allocated-tails', grade: 'frames', name: 'tframes_1.avi', preview_path: 'tframes_1.avi', card_path: 'event/20261222_180000_F.avi' };
  const claims = (r) => { const rec = made.recoveryRecord(r); return [made.recordingTimeFor(rec), made.recTypeFor(rec), made.channelCodeOf(rec), made.wallStart(rec), rec.originalPath]; };
  const former = { ...row, former_files: [{ card_path: 'normal/20261222_143000_R.avi' }] };
  check('u. footage inside a newer file takes no time, kind or camera from a name', [row, former].every((r) => claims(r).every((v) => !v)), JSON.stringify([claims(row), claims(former)]));
  check('u. its probable former file is named', made.recoveryName(former) === 'rec.name.former 20261222_143000_R.avi' && made.recoveryName(row) === 'rec.name.tail 20261222_180000_F.avi', made.recoveryName(former));
  const entry = made.recoveryRecord({ ...row, source: 'fat-entry', stream: 'fat', card_path: 'normal/20261222_143000_R.avi', name: '20261222_143000_R.avi' });
  check('u. a deleted file with its entry keeps them', made.channelCodeOf(entry) === 'R' && made.wallStart(entry) !== null);
  check('u. a date that does not exist breaks nothing', context.incidentCandidates().every((i) => Number.isFinite(i.start)));
}

if (process.argv.includes('--unit-only')) process.exit(failed ? 1 : 0);
const { chromium } = createRequire(import.meta.url)('playwright');
const work = mkdtempSync(join(tmpdir(), 'ft-triage-'));
const src = join(work, 'CARD');
mkdirSync(src);
let server, browser;
try {
  // VP8/WebM decodes in every Playwright browser build.
  for (const name of ['20261222_143000_전방', '20261222_143000_후방', '20261222_143100_전방', '20261222_143100_후방']) {
    const r = spawnSync('ffmpeg', ['-v', 'error', '-f', 'lavfi', '-i', 'testsrc2=size=320x180:rate=10:duration=8', '-c:v', 'libvpx', '-b:v', '300k', join(src, name + '.webm')], { encoding: 'utf8' });
    if (r.status !== 0) throw new Error('fixture: ' + r.stderr);
  }
  server = await startIsolatedServer({ root, work });
  const started = await server.postJson('/api/start', { input_kind: 'folder', source_path: src, case_dir: join(work, 'case'), with_hash: true, with_ffprobe: true });
  if (!started.ok) throw new Error('start: ' + JSON.stringify(started));
  if (!(await until(async () => { const s = await server.getJson('/api/status'); return s.phase === 'review-ready' && !s.busy; }, 90000))) throw new Error('analysis did not finish');

  browser = await chromium.launch();
  const page = await (await browser.newContext({ viewport: { width: 1366, height: 768 } })).newPage();
  const errors = [];
  page.on('pageerror', (e) => errors.push(String(e)));
  await page.goto(`${server.base}/?token=${server.token}`);
  const card = (name) => page.locator('#recordGrid .card', { hasText: name });
  if (!(await until(async () => (await page.locator('#recordGrid .card').count()) === 4, 30000))) throw new Error('grid not ready');
  const shot = async (name) => { if (shots) { mkdirSync(shots, { recursive: true }); await page.screenshot({ path: join(shots, name + '.png') }); } };
  const video = () => page.evaluate(() => { const v = document.querySelector('#mediaStage video'); return v ? { paused: v.paused, seeking: v.seeking, at: v.currentTime, ready: v.readyState, error: v.error && v.error.code } : null; });
  const title = () => page.locator('#mediaTitle').textContent();
  const toastText = () => page.locator('#toastHost').innerText().catch(() => '');

  await card('143000_전방').click();
  check('a. the channel badge reads the Korean token', /전방/.test(await card('143000_전방').innerText().then((t) => t.replace('143000_전방', ''))));
  await page.evaluate(() => document.getElementById('btnDual').click());
  check('a. dual playback pairs 전방 and 후방', !!(await until(async () => (await page.locator('#mediaStage video').count()) === 2)), await page.locator('#mediaStage').innerText());
  await shot('triage-dual');
  await page.evaluate(() => document.getElementById('btnDual').click());
  await until(async () => (await page.locator('#mediaStage video').count()) === 1);

  await card('143000_후방').click();
  await until(async () => (await video())?.ready >= 1);
  check('b. a clicked card does not play', (await video()).paused === true);
  const before = await title();
  await page.keyboard.press('j');
  check('b. a card reached with j plays', !!(await until(async () => { const v = await video(); return v && !v.paused && v.at > 0; })), JSON.stringify(await video()));
  check('b. it is another record', (await title()) !== before);

  // Another record than the one now playing, so its position can only come from the jump.
  await page.locator('#query').fill('14:30:05');
  await page.locator('#queryHint').waitFor({ state: 'visible' });
  check('d. a typed time filters nothing away', (await page.locator('#recordGrid .card').count()) === 4);
  await shot('triage-time-hint');
  await page.keyboard.press('Enter');
  // currentTime changes before timeupdate/seeked refresh the device clock.
  const hit = await until(async () => {
    const v = await video();
    return /143000_전방/.test(await title()) && v && v.at > 0 && !v.seeking && v.ready >= 2 && v;
  });
  check('d. Enter opens the video of that moment, at that moment', !!hit && hit.paused && Math.abs(hit.at - 5) < 0.2, `${await title()} ${JSON.stringify(hit)}`);
  check('d. the hint is gone after the jump', await page.locator('#queryHint').isHidden());
  check('d. the other channel of that moment is named', /같은 시각의 다른 영상: .*143000_후방/.test(await toastText()), (await toastText()).replace(/\s+/g, ' '));
  const clock = await page.locator('#playheadClock').textContent();
  check('c. the device clock at the playhead', /^기기 시각 14:30:05$/.test(clock), clock);
  await shot('triage-time-found');

  // Enter before the debounce of the last key: no "hidden by a filter".
  await page.locator('#query').fill('14:3');
  await until(async () => (await page.locator('#recordGrid .card').count()) === 0);
  await page.locator('#query').fill('14:31:02');
  await page.keyboard.press('Enter');
  check('d. a fast Enter is not blocked by the half-typed text', !!(await until(async () => /143100_전방/.test(await title()), 3000)) && !(await page.getByRole('button', { name: '필터 풀고 열기' }).count()));

  await page.locator('#query').fill('14:45');
  await page.keyboard.press('Enter');
  check('d. an uncovered time says so and opens the closest', !!(await until(async () => /찍힌 영상이 없습니다/.test(await toastText()))));

  await page.locator('#query').fill('');
  await page.locator('#btnMoreFilters').click();
  await page.locator('#status').selectOption('validation-failed');
  await page.locator('#status').press('Escape');
  await until(async () => (await page.locator('#recordGrid .card').count()) === 0);
  await page.locator('#query').fill('14:30:02');
  await page.keyboard.press('Enter');
  const clear = page.getByRole('button', { name: '필터 풀고 열기' });
  await clear.waitFor({ timeout: 10000 });
  await clear.click();
  check('d. hidden by a filter: one button clears it and opens the video', !!(await until(async () => /143000/.test(await title()) && (await page.locator('#recordGrid .card').count()) === 4)), await title());

  await page.locator('#query').fill('143100_후방');
  check('d. digits of a file name are still a search', !!(await until(async () => (await page.locator('#recordGrid .card').count()) === 1)));
  await page.locator('#query').fill('');
  await until(async () => (await page.locator('#recordGrid .card').count()) === 4);

  await card('143000_전방').click();
  await page.keyboard.press('m');
  check('e. m puts the cursor in the note', await page.evaluate(() => { const n = document.getElementById('evidenceNote'); const r = n.getBoundingClientRect(); return document.activeElement === n && r.top >= 0 && r.bottom <= innerHeight; }));
  await page.keyboard.insertText('신호 위반 장면');
  await page.keyboard.press('Escape');
  await page.keyboard.press('2');
  const saved = await until(async () => (await server.getJson('/api/records-meta')).annotations.marks.find((m) => m.status === 'important' && m.note === '신호 위반 장면'));
  check('e. Esc, then 2: the mark is stored with the note', !!saved, JSON.stringify(saved && [saved.status, saved.note]));
  await card('143000_전방').click();
  await page.evaluate(() => document.getElementById('btnDual').click());
  await until(async () => page.evaluate(() => { const v = [...document.querySelectorAll('#mediaStage video')]; return v.length === 2 && v.every((x) => x.readyState >= 1); }));
  const seek = async (s) => { await page.evaluate((x) => { document.querySelector('#mediaStage video').currentTime = x; }, s); await until(async () => page.evaluate((x) => [...document.querySelectorAll('#mediaStage video')].every((v) => !v.seeking && Math.abs(v.currentTime - x) < 0.05), s)); };
  const ranges = async () => (await server.getJson('/api/records-meta')).annotations.marks.filter((m) => m.range_in != null || m.range_out != null || (m.range && (m.range.in != null || m.range.out != null)));
  // The seek can finish before the panes report their displayed pictures.
  // Do not supersede the pending IN with another seek or read OUT too early.
  await seek(2); await page.keyboard.press('i');
  await page.locator('#rangeLabel').filter({ hasText: /2\.0s ~ —/ }).waitFor();
  await seek(4); await page.keyboard.press('o');
  await page.locator('#rangeLabel').filter({ hasText: /2\.0s ~ 4\.0s/ }).waitFor();
  check('f. the toast names both channels', /전방\S* 구간 2\.0s ~ 4\.0s · 후방\S* 구간 2\.0s ~ 4\.0s/.test(await toastText()), (await toastText()).replace(/\s+/g, ' ').slice(0, 200));
  const openMenu = async () => { await page.click('#btnExportMenu'); await page.locator('#btnExportRanges').waitFor({ state: 'visible' }); return page.locator('#btnExportRanges').innerText(); };
  check('f. two ranges to export', /\(2\)/.test(await openMenu()));
  await page.keyboard.press('Escape');
  await page.keyboard.press('Control+z');
  await page.keyboard.press('Control+z');
  check('f. undo takes both back', /\(0\)/.test(await openMenu()) && await page.locator('#btnExportRanges').isDisabled());
  await page.keyboard.press('Escape');
  await page.keyboard.press('Control+y');
  await page.keyboard.press('Control+y');
  check('f. redo sets both again', /\(2\)/.test(await openMenu()));
  await page.click('#btnExportRanges');
  const dialog = page.locator('[role="dialog"]:visible, dialog[open]').last();
  await dialog.waitFor();
  check('f. the dialog lists which number each clip gets', /1\. 20261222_143000_전방[\s\S]*2\. 20261222_143000_후방/.test(await dialog.innerText()));
  await shot('triage-ranges');
  await dialog.getByRole('button', { name: '내보내기', exact: true }).click();
  const summary = await until(async () => { const text = await page.locator('[role="dialog"]:visible, dialog[open]').last().innerText(); return /내보내기 결과/.test(text) && text; }, 90000);
  check('f. the summary lists both clips with their hash', !!summary && /2개 중 2개 완료/.test(summary) && (summary.match(/SHA-256: [0-9a-f]{64}/g) || []).length === 2, String(summary).replace(/\s+/g, ' ').slice(0, 500));
  await shot('triage-ranges-done');
  const files = readdirSync(join(work, 'case'), { recursive: true }).map(String).filter((f) => /^artifacts[\\/]clips[\\/].*\.mp4$/i.test(f));
  check('f. two clip files in the case', files.length === 2, files.join(', '));
  await page.keyboard.press('Escape');

  await card('143100_후방').click();
  await page.keyboard.press('2');
  await until(async () => (await server.getJson('/api/records-meta')).annotations.marks.filter((m) => m.status === 'important').length === 2);
  const jump = async (row) => { await page.click('#hBtnFinalize'); const b = page.locator('.h-check', { hasText: row }).getByRole('button', { name: /보기/ }); await b.waitFor({ timeout: 20000 }); if (/메모/.test(row)) await shot('triage-checklist'); await b.click(); await page.locator('#hFinalizeSheet').waitFor({ state: 'hidden' }); return until(async () => { const names = await page.locator('#recordGrid .card').allInnerTexts(); return names.length < 4 && names; }); };
  const noNote = await jump("메모 없는 '중요'");
  check('g. 메모 없는 중요 → that one video', !!noNote && noNote.length === 1 && /143100/.test(noNote[0]), JSON.stringify(noNote));
  const unmarked = await jump('미검토 2건');
  check('g. 미검토 2건 → those two', !!unmarked && unmarked.length === 2, JSON.stringify(unmarked));
  // The last record leaves the filter: nothing is active any more.
  for (let i = 0; i < 2; i++) await page.keyboard.press('1');
  await until(async () => (await page.locator('#recordGrid .card').count()) === 0);
  await page.keyboard.press('m');
  check('h. m without an active record asks for one and edits nothing', /먼저 선택/.test(await toastText()) && !(await page.locator('#evidenceNote').count()), (await toastText()).replace(/\s+/g, ' ').slice(-200));
  await page.evaluate(() => FTViewer.showFilter(''));
  await card('143000_후방').click();
  await until(async () => (await video())?.ready >= 1);
  check('h. a click afterwards still does not play', (await video()).paused === true);
  await page.keyboard.press('t');
  await page.keyboard.press('m');
  check('h. m leaves the theater mode, which hides the note', await page.evaluate(() => document.activeElement === document.getElementById('evidenceNote')));
  check('no page errors', errors.length === 0, errors.join(' | ').slice(0, 300));
} catch (err) {
  failed++;
  console.log('FAIL  ' + (err.stack || err));
} finally {
  if (browser) await browser.close();
  if (server) await server.stop();
  rmSync(work, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 });
}
console.log(failed ? `verify-triage: ${failed} failed` : 'verify-triage: all checks passed');
process.exit(failed ? 1 : 0);
