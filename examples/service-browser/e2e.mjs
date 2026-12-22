import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import { createRequire } from 'node:module';
import path from 'node:path';

const appUrl = process.env.APP_URL;
assert.ok(appUrl, 'APP_URL must be exported by //:web');
assert.equal(process.env.PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD, '1');
assert.equal(process.env.ANNEAL_BROWSER_TEST, '1');

const launchArgs = (
  process.env.ANNEAL_BROWSER_SANDBOX_ARGS || '--no-sandbox --disable-dev-shm-usage'
)
  .split(/\s+/)
  .filter(Boolean);

async function loadPlaywright() {
  if (process.env.ANNEAL_PLAYWRIGHT_CORE) {
    return createRequire(import.meta.url)(process.env.ANNEAL_PLAYWRIGHT_CORE);
  }
  for (const mod of ['playwright', 'playwright-core']) {
    try {
      return await import(mod);
    } catch {
      // Try next candidate.
    }
  }
  return null;
}

function findPinnedChromium() {
  if (process.env.PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH) {
    return process.env.PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH;
  }
  const browsersDir = process.env.PLAYWRIGHT_BROWSERS_PATH;
  if (!browsersDir || !fs.existsSync(browsersDir)) {
    return null;
  }
  for (const entry of fs.readdirSync(browsersDir)) {
    if (!entry.startsWith('chromium')) continue;
    for (const rel of [
      path.join(entry, 'chrome-linux', 'chrome'),
      path.join(entry, 'chrome-linux', 'headless_shell'),
    ]) {
      const candidate = path.join(browsersDir, rel);
      if (fs.existsSync(candidate)) return candidate;
    }
  }
  return null;
}

const pw = await loadPlaywright();
if (pw?.chromium) {
  const browser = await pw.chromium.launch({
    headless: true,
    args: launchArgs,
    executablePath: process.env.ANNEAL_CHROMIUM || process.env.PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH,
  });
  try {
    const page = await browser.newPage();
    await page.goto(appUrl, { waitUntil: 'networkidle' });
    assert.equal(await page.locator('#count').textContent(), '0');

    await page.click('#inc');
    await page.waitForFunction(
      () => document.getElementById('count')?.textContent === '1',
    );

    await page.reload({ waitUntil: 'networkidle' });
    assert.equal(await page.locator('#count').textContent(), '1');
  } finally {
    await browser.close();
  }
  console.log('1..1');
  console.log('ok 1 - playwright browser e2e passed');
} else {
  const chromium = findPinnedChromium();
  assert.ok(
    chromium,
    'expected playwright/playwright-core (via deps/NODE_PATH) or pinned Chromium under PLAYWRIGHT_BROWSERS_PATH',
  );
  const dom = execFileSync(
    chromium,
    ['--headless', ...launchArgs, '--dump-dom', appUrl],
    { encoding: 'utf8' },
  );
  assert.match(dom, /<p id="count">0<\/p>/);
  console.log('1..1');
  console.log('ok 1 - pinned headless chromium dom check passed');
}
