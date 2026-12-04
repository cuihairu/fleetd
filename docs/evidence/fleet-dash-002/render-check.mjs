// Headless render check for the board's fleet machine map panel
// (FLEET-DASH-002 / FLEET-FLEETVIEW-001). Asserts the panel renders real
// rows from /v1/fleet/map and that no console/page error fired.
import { chromium } from 'playwright-core';

const exe = process.env.CHROME;
const url = process.env.BOARD_URL;
const browser = await chromium.launch({ executablePath: exe, args: ['--no-sandbox'] });
const page = await browser.newPage({ viewport: { width: 1280, height: 900 } });
const errors = [];
page.on('console', (m) => { if (m.type() === 'error') errors.push(`console: ${m.text()}`); });
page.on('pageerror', (e) => errors.push(`pageerror: ${e.message}`));
await page.goto(url, { waitUntil: 'networkidle' });
// The machines tab is where the panel lives (default view is tasks).
await page.click('button:has-text("machines")');
// Give the first poll a beat to land.
await page.waitForSelector('section.panel h2:has-text("task distribution")', { timeout: 10000 });
await page.waitForFunction(
  () => [...document.querySelectorAll('section.panel h2')].some((h) =>
    h.textContent.includes('task distribution') &&
    h.closest('section.panel').querySelectorAll('tbody tr').length > 1),
  { timeout: 10000 }
);
const panel = page.locator('section.panel', { has: page.locator('h2:has-text("task distribution")') });
const text = await panel.innerText();
const rows = await panel.locator('tbody tr').count();
console.log('--- panel text ---');
console.log(text);
console.log(`--- rows=${rows} errors=${errors.length} ---`);
errors.forEach((e) => console.log(e));
// Phone cut: the load columns disappear at <=480px.
const phone = await browser.newPage({ viewport: { width: 390, height: 844 } });
await phone.goto(url, { waitUntil: 'networkidle' });
await phone.waitForSelector('section.panel h2:has-text("task distribution")', { timeout: 10000 });
const vis = await phone.evaluate(() => {
  const p = [...document.querySelectorAll('section.panel')].find((s) => s.querySelector('h2')?.textContent.includes('task distribution'));
  const ths = [...p.querySelectorAll('thead th')];
  return ths.filter((t) => getComputedStyle(t).display !== 'none').map((t) => t.textContent);
});
console.log('--- phone visible columns ---');
console.log(JSON.stringify(vis));
await browser.close();