// Triage shortcuts of the review viewer, in a real browser against the REAL
// server (isolated config, generated clips named like a Korean dashcam's):
//
//   a. 전방/후방 in a file name is its channel; 듀얼 재생 pairs the two
//   b. a card moved to with the keyboard plays; a clicked one does not
//   c. the title shows the device clock at the playhead
//   d. a time in the search box + Enter opens the video of that moment at
//      that moment; hidden by a filter it offers to clear the filters; a
//      file name with digits is still an ordinary search
//   e. m writes the note, Esc returns to the card, and the next mark key
//      keeps the note
//
//   node scripts/verify-triage.mjs [--shots DIR]
import { mkdtempSync, mkdirSync, rmSync } from 'node:fs';
import { join, dirname } from 'node:path';
import { tmpdir } from 'node:os';
import { fileURLToPath } from 'node:url';
import { spawnSync } from 'node:child_process';
import { createRequire } from 'node:module';
import { startIsolatedServer } from './lib/isolated-server.mjs';

const root = join(dirname(fileURLToPath(import.meta.url)), '..');
const at = process.argv.indexOf('--shots');
const shots = at > 0 ? process.argv[at + 1] : '';
const { chromium } = createRequire(import.meta.url)('playwright');
let failed = 0;
const check = (name, ok, detail = '') => { if (!ok) failed++; console.log(`${ok ? 'PASS' : 'FAIL'}  ${name}${detail ? '  — ' + detail : ''}`); };
const until = async (fn, ms = 15000) => { const end = Date.now() + ms; for (;;) { const v = await fn().catch(() => null); if (v) return v; if (Date.now() > end) return null; await new Promise((r) => setTimeout(r, 100)); } };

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
  const video = () => page.evaluate(() => { const v = document.querySelector('#mediaStage video'); return v ? { paused: v.paused, at: v.currentTime, ready: v.readyState, error: v.error && v.error.code } : null; });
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

  await page.locator('#query').fill('14:31:03');
  await page.locator('#queryHint').waitFor({ state: 'visible' });
  check('d. a typed time filters nothing away', (await page.locator('#recordGrid .card').count()) === 4);
  await shot('triage-time-hint');
  await page.keyboard.press('Enter');
  const hit = await until(async () => { const v = await video(); return /143100/.test(await title()) && v && v.at >= 2.5 && v; });
  check('d. Enter opens the video of that moment, at that moment', !!hit && Math.abs(hit.at - 3) < 1.5, `${await title()} ${JSON.stringify(hit)}`);
  check('d. the hint is gone after the jump', await page.locator('#queryHint').isHidden());
  check('d. the other channel of that moment is named', /같은 시각의 다른 영상: .*143100/.test(await toastText()), (await toastText()).replace(/\s+/g, ' '));
  const clock = await page.locator('#playheadClock').textContent();
  check('c. the device clock at the playhead', /^기기 시각 14:31:0[345]$/.test(clock), clock);
  await shot('triage-time-found');

  await page.locator('#query').fill('14:45');
  await page.keyboard.press('Enter');
  check('d. an uncovered time says so and opens the closest', !!(await until(async () => /찍힌 영상이 없습니다/.test(await toastText()))));

  await page.locator('#query').fill('');
  await page.locator('#status').selectOption('validation-failed');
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
