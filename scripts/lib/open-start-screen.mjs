// These fixtures open a clean project. The host becomes visible before the
// initial queue/conflict check finishes. Leaving while it says "saving"
// would open the unsaved-changes dialog instead of the start screen.
export async function openStartScreen(page) {
  await page.waitForSelector('#hViewerHost:not([hidden]), #inputCard:not([hidden])', { timeout: 20000 });
  if (await page.locator('#hViewerHost').isVisible()) {
    await page.waitForFunction(() => window.FTViewer?.saveState() === 'saved', null, { timeout: 20000 });
    await page.click('#hProjectBtn');
    await page.click('#hProjectNew');
  }
  await page.waitForSelector('#inputCard:not([hidden])');
}
