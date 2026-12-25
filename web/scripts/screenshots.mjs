// Design-review screenshots of the board with demo data (mock mode, no hub needed),
// taken with the locally installed Microsoft Edge (or Chrome) through playwright-core;
// nothing is downloaded.
//
//   pnpm build:mock && pnpm preview --outDir dist-mock --port 4319 --strictPort
//   pnpm shots -- --base http://localhost:4319 --out ./screenshots
//
// wide-light.png is the image in docs/assets/board-design-mock.png.
//
// Options: --base <url>, --out <dir>, --channel msedge|chrome, --only <name,...>
import { mkdir } from 'node:fs/promises';
import { resolve } from 'node:path';
import { parseArgs } from 'node:util';
import { chromium } from 'playwright-core';

const { values } = parseArgs({
  options: {
    base: { type: 'string', default: 'http://localhost:4319' },
    out: { type: 'string', default: 'screenshots' },
    channel: { type: 'string', default: 'msedge' },
    only: { type: 'string' },
  },
});

const WIDE = { width: 1440, height: 900 };
const NARROW = { width: 400, height: 860 };
const DRAWER_JOB = 1042;

const shots = [
  { name: 'wide-light', viewport: WIDE, query: { theme: 'light' } },
  { name: 'wide-dark', viewport: WIDE, query: { theme: 'dark' } },
  { name: 'drawer-light', viewport: WIDE, query: { theme: 'light', job: DRAWER_JOB } },
  { name: 'drawer-dark', viewport: WIDE, query: { theme: 'dark', job: DRAWER_JOB } },
  { name: 'narrow-light', viewport: NARROW, query: { theme: 'light' }, mobile: true },
  { name: 'narrow-dark', viewport: NARROW, query: { theme: 'dark' }, mobile: true },
  { name: 'checks-light', viewport: WIDE, query: { theme: 'light', job: 1051 } },
  { name: 'checks-dark', viewport: WIDE, query: { theme: 'dark', job: 1051 } },
  { name: 'checks-narrow', viewport: NARROW, query: { theme: 'light', job: 1051 }, mobile: true },
  { name: 'question-light', viewport: WIDE, query: { theme: 'light', job: 1055 } },
  { name: 'rounds-light', viewport: WIDE, query: { theme: 'light' }, rounds: true },
];

const only = values.only ? new Set(values.only.split(',')) : null;
const outDir = resolve(values.out);
await mkdir(outDir, { recursive: true });

const browser = await chromium.launch({ channel: values.channel });
try {
  for (const shot of shots) {
    if (only && !only.has(shot.name)) continue;
    const context = await browser.newContext({
      viewport: shot.viewport,
      deviceScaleFactor: 1,
      isMobile: shot.mobile ?? false,
      hasTouch: shot.mobile ?? false,
      colorScheme: shot.query.theme === 'dark' ? 'dark' : 'light',
    });
    const page = await context.newPage();
    const url = new URL(values.base);
    for (const [key, value] of Object.entries(shot.query)) url.searchParams.set(key, String(value));
    await page.goto(url.href, { waitUntil: 'networkidle' });
    // The demo data arrives through the mock event stream.
    await page.waitForSelector('[data-task-id]');
    if (shot.query.job !== undefined) {
      await page.waitForSelector('.semi-sidesheet-inner');
      // Let the slide-in animation and the async Markdown render settle.
      await page.waitForTimeout(800);
    }
    if (shot.rounds) {
      await page.getByRole('button', { name: 'All rounds' }).click();
      await page.waitForSelector('.semi-sidesheet-inner table');
      await page.waitForTimeout(800);
    }
    // Let the live clock tick once so "updated Ns ago" is realistic.
    await page.waitForTimeout(1200);
    const file = resolve(outDir, `${shot.name}.png`);
    await page.screenshot({ path: file });
    const overflow = await page.evaluate(() => document.documentElement.scrollWidth - window.innerWidth);
    console.log(`${shot.name}: ${file}${overflow > 0 ? `  (horizontal overflow ${overflow}px)` : ''}`);
    await context.close();
  }
} finally {
  await browser.close();
}
