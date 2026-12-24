// Memory cards on the start screen, in a real browser against the REAL server
// (isolated config). No card reader is needed: only the reply of
// GET /api/cards is scripted (its server side has unit tests); the "card" is
// a folder of demo clips and everything after it is the real analysis.
//
//   a. no card: nothing is shown; one without visible videos is offered for
//      its deleted ones but never starts by itself
//   b. the examiner typed a path: the card is offered, nothing starts
//   c. a card with videos counts down; [취소] stops it for good
//   c2. evidence picked during the countdown stays; the card does not start
//   c3. a refused start is remembered as nothing
//   d. another card starts by itself and ends on its review grid
//   e. back home the same card offers its results: no second analysis, and
//      [결과 열기] reopens that case
//
//   node scripts/verify-cards.mjs [--shots DIR]
import { mkdtempSync, mkdirSync, rmSync, readdirSync, existsSync } from 'node:fs';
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
const until = async (fn, ms) => { const end = Date.now() + ms; for (;;) { const v = await fn().catch(() => null); if (v) return v; if (Date.now() > end) return null; await new Promise((r) => setTimeout(r, 100)); } };

const work = mkdtempSync(join(tmpdir(), 'ft-cards-'));
const cardDir = join(work, 'CARD');
let server, browser;
try {
  const demo = spawnSync(process.execPath, [join(root, 'scripts/make-demo-case.mjs'), cardDir], { stdio: 'inherit' });
  if (demo.status !== 0) throw new Error('demo source generation failed');
  server = await startIsolatedServer({ root, work });
  browser = await chromium.launch();
  const context = await browser.newContext({ viewport: { width: 1366, height: 768 } });
  const errors = [];
  let cards = [];
  let unmounted = [];
  let starts = 0;
  const card = (id, videos = 12) => ({ id, root: cardDir, label: 'BLACKBOX', total_bytes: 64e9, video_files: videos, complete: true });
  const open = async () => {
    const page = await context.newPage();
    page.on('pageerror', (e) => errors.push(String(e)));
    await page.route('**/api/cards', (route) => route.fulfill({ json: { ok: true, cards, unmounted } }));
    page.on('request', (r) => { if (r.url().endsWith('/api/start')) starts++; });
    await page.goto(`${server.base}/?token=${server.token}`);
    await page.waitForSelector('#sourcePath');
    return page;
  };
  const polled = async (page, n = 1) => { for (let i = 0; i < n; i++) await page.waitForResponse((r) => r.url().endsWith('/api/cards')); };
  const box = (page) => page.locator('#cardBox');
  const shot = async (page, name) => { if (shots) { mkdirSync(shots, { recursive: true }); await page.screenshot({ path: join(shots, name + '.png') }); } };

  let page = await open();
  await polled(page);
  check('a. no card: nothing shown', await box(page).isHidden());
  cards = [card('usb', 0)];
  await polled(page, 2);
  await page.waitForTimeout(8000);
  check('a. a card without visible videos is offered, never started', starts === 0 && /보이는 영상 없음/.test(await box(page).innerText()) && await box(page).getByRole('button', { name: '삭제된 영상 찾기' }).isVisible());

  // A PC set up to protect evidence media keeps the card offline.
  cards = [];
  unmounted = [{ disk: 4, total_bytes: 31719424000, offline: true, read_only: true }];
  await box(page).getByRole('button', { name: '이미지 파일 고르기' }).waitFor({ timeout: 10000 });
  const closed = await box(page).innerText();
  check('a2. a card Windows keeps closed is explained and never started', /바로 열 수 없습니다/.test(closed) && /오프라인·읽기 전용/.test(closed) && /이미지 파일/.test(closed) && starts === 0, closed.replace(/\s+/g, ' '));
  await shot(page, 'card-unmounted');
  await box(page).getByRole('button', { name: '이미지 파일 고르기' }).click();
  check('a2. its button opens the file picker', !!(await until(async () => page.locator('[role="dialog"]:visible').count(), 5000)));
  await page.keyboard.press('Escape');
  unmounted = [];
  await polled(page, 2);
  check('a2. gone with the card', await box(page).isHidden());

  await page.locator('#sourcePath').pressSequentially('D');
  cards = [card('one')];
  await box(page).waitFor({ state: 'visible', timeout: 10000 });
  await polled(page);
  check('b. while the examiner types the card is only offered', /이 카드 분석/.test(await box(page).innerText()) && !/초 뒤/.test(await box(page).innerText()));
  await page.close();

  page = await open();
  await box(page).getByRole('button', { name: '취소' }).waitFor({ timeout: 10000 });
  const text = await box(page).innerText();
  check('c. the card is named with its videos and a countdown', /BLACKBOX/.test(text) && /영상 12개/.test(text) && /초 뒤 분석을 시작합니다/.test(text), text.replace(/\s+/g, ' '));
  const fit = await page.evaluate(() => ({ h: document.documentElement.scrollWidth <= innerWidth, small: [...document.querySelectorAll('#cardBox button')].filter((b) => b.getBoundingClientRect().height < 36).length, primary: document.querySelectorAll('#blkEvidence button.primary').length }));
  check('c. fits, buttons >= 36px, one primary in the block', fit.h && !fit.small && fit.primary === 1, JSON.stringify(fit));
  await shot(page, 'card-countdown');
  await box(page).getByRole('button', { name: '취소' }).click();
  check('c. the countdown is gone at once', await page.evaluate(() => hcAuto === null));
  await page.waitForTimeout(8000); // longer than the countdown and the start checks
  check('c. cancelled: nothing starts and it is not offered again by itself', starts === 0 && /이 카드 분석/.test(await box(page).innerText()));

  cards = [card('picked')];
  await box(page).getByRole('button', { name: '취소' }).waitFor({ timeout: 10000 });
  const chosen = join(work, 'chosen.E01');
  await page.evaluate((p) => setPathField('sourcePath', p), chosen); // what the picker, a chip and a drop do
  await page.waitForTimeout(8000);
  check('c2. picked evidence is not replaced by the card', starts === 0 && (await page.inputValue('#sourcePath')) === chosen);

  await page.evaluate(() => setPathField('sourcePath', ''));
  await page.route('**/api/start', (route) => route.fulfill({ json: { ok: false, error: '이미 분석이 진행 중입니다.' } }), { times: 1 });
  cards = [card('refused')];
  await page.locator('#startErr.show').waitFor({ timeout: 20000 });
  check('c3. a refused start shows why and is remembered as nothing', starts === 1 && await page.evaluate(() => !hcResults().refused));
  await page.evaluate(() => setPathField('sourcePath', ''));
  starts = 0;

  cards = [card('two')];
  const grid = await until(async () => (await page.locator('#hViewerHost #recordGrid .card').count()) || null, 90000);
  check('d. a new card alone leads to its review grid', !!grid && starts === 1, `${grid || 0} cards, ${starts} start(s)`);
  const ready = await until(async () => { const s = await server.getJson('/api/status'); return s.phase === 'review-ready' && !s.busy && s; }, 90000);
  check('d. its analysis finishes', !!ready);
  check('d. the case is named after the card', /[\\/]FrameTrace[\\/]CARD \d{4}-\d{2}-\d{2} \d{6}$/.test(ready.case_dir), ready.case_dir);
  check('d. remembered as finished, with the case of the server', !!(await until(async () => page.evaluate((dir) => { const r = hcResults().two; return !!r && r.done && r.dir === dir; }, ready.case_dir), 15000)));
  check('d. nothing was written to the card', !existsSync(join(cardDir, 'case.json')) && !readdirSync(cardDir).some((n) => /case|FrameTrace/i.test(n)));
  await shot(page, 'card-results');

  await page.click('#hProjectBtn');
  await page.click('#hProjectNew');
  await page.waitForSelector('#inputCard:not([hidden])');
  await box(page).getByRole('button', { name: '결과 열기' }).waitFor({ timeout: 10000 });
  await polled(page, 4);
  check('e. the same card offers its results and is not analysed twice', starts === 1);
  await shot(page, 'card-known');
  await box(page).getByRole('button', { name: '결과 열기' }).click();
  const again = await until(async () => (await page.locator('#hViewerHost #recordGrid .card').count()) || null, 30000);
  check('e. [결과 열기] shows that case', !!again && (await server.getJson('/api/status')).case_dir === (ready && ready.case_dir) && starts === 1);
  // f. Windows wants an administrator for the deleted videos: asked in one line.
  let admin = true;
  const asked = [];
  await page.route('**/api/status', async (route) => { const r = await route.fetch(); const json = await r.json(); await route.fulfill({ json: { ...json, card_needs_admin: admin } }); });
  await page.route('**/api/recover-deleted*', (route) => { const url = route.request().url(); if (!/admin=1$/.test(url)) return route.fulfill({ json: { ok: false, needs_admin: true, error: 'Windows 관리자 승인이 필요합니다' } }); asked.push(url); admin = false; return route.fulfill({ json: { ok: false, error: '관리자 승인을 받지 못했습니다' } }); });
  await page.locator('#cardAdminBar').waitFor({ state: 'visible', timeout: 15000 });
  const bar = await page.evaluate(() => { const r = document.getElementById('cardAdminBar').getBoundingClientRect(); const m = document.getElementById('main').getBoundingClientRect(); return { over: r.bottom > m.top + 1, wide: document.documentElement.scrollWidth > innerWidth, foot: document.getElementById('selectionBar').getBoundingClientRect().bottom <= innerHeight + 1 }; });
  check('f. the offer covers nothing and keeps the page in the window', !bar.over && !bar.wide && bar.foot, JSON.stringify(bar));
  await shot(page, 'card-admin');
  await page.click('#btnCardAdminLater');
  check('f. 나중에 hides the offer', await page.locator('#cardAdminBar').isHidden());
  await page.evaluate(() => { runCaseJob('recover'); }); // the jobs menu's 삭제 영상 찾기
  await page.locator('#cardAdminBar').waitFor({ state: 'visible', timeout: 15000 });
  check('f. the menu brings the offer back', true);
  await page.click('#btnCardAdmin');
  await until(async () => asked.length, 10000);
  check('f. approving asks the server with admin=1 and the line goes', asked.length === 1 && /admin=1$/.test(asked[0]) && await page.locator('#cardAdminBar').isHidden(), asked.join());
  await page.unroute('**/api/status');

  // g. A formatted card: nothing visible, still analysed when asked for.
  await page.click('#hProjectBtn');
  await page.click('#hProjectNew');
  await page.waitForSelector('#inputCard:not([hidden])');
  const emptyDir = join(work, 'FORMATTED');
  mkdirSync(emptyDir);
  cards = [{ ...card('formatted', 0), root: emptyDir }];
  await box(page).getByRole('button', { name: '삭제된 영상 찾기' }).click({ timeout: 15000 });
  const empty = await until(async () => { const s = await server.getJson('/api/status'); return /FORMATTED/.test(s.case_dir || '') && !s.busy && s.phase !== 'running' && s; }, 60000);
  check('g. a card without visible videos becomes a case', !!empty && empty.phase === 'review-ready', empty && `${empty.phase} ${empty.error || ''}`);
  check('no page errors', errors.length === 0, errors.join(' | ').slice(0, 300));
} catch (err) {
  failed++;
  console.log('FAIL  ' + (err.stack || err));
} finally {
  if (browser) await browser.close();
  if (server) await server.stop();
  rmSync(work, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 });
}
console.log(failed ? `verify-cards: ${failed} failed` : 'verify-cards: all checks passed');
process.exit(failed ? 1 : 0);
