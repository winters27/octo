// Octo Connect in real browser tabs against a running Octo server (own-server mode, with at
// least one album): two tabs see and steer each other, a tab closing leaves the others
// controllable, a move into a tab that may not play sound recovers with one click, and the
// Devices popover sits above the queue drawer and Now Playing on desktop and phone sizes.
//   OCTO_URL=http://127.0.0.1:5397 OCTO_USER=owner OCTO_PASS=... \
//   PLAYWRIGHT_CORE=/path/to/node_modules/playwright-core node --test tests/e2e/connect.e2e.mjs

import assert from 'node:assert/strict';
import { createRequire } from 'node:module';
import { after, before, test } from 'node:test';

const require = createRequire(import.meta.url);
const { chromium } = require(process.env.PLAYWRIGHT_CORE || 'playwright-core');

const BASE = (process.env.OCTO_URL || 'http://127.0.0.1:5397').replace(/\/+$/, '');
const USER = process.env.OCTO_USER || 'owner';
const PASS = process.env.OCTO_PASS || '';

let browser;

before(async () => {
  assert.ok(PASS, 'OCTO_PASS names the test account password');
  browser = await chromium.launch({ args: ['--autoplay-policy=no-user-gesture-required'] });
});

after(async () => {
  await browser?.close();
});

const devicesShown = page => page.waitForFunction(() => ['dock-devices-btn', 'topbar-devices']
  .some(id => {
    const el = document.getElementById(id);
    return Boolean(el && !el.hidden && el.offsetParent !== null);
  }), null, { timeout: 20000 });

async function signedInContext(viewport = { width: 1280, height: 800 }) {
  const context = await browser.newContext({ viewport, serviceWorkers: 'block' });
  const page = await context.newPage();
  await page.goto(`${BASE}/player/`);
  await page.fill('#auth-user', USER);
  await page.fill('#auth-pass', PASS);
  await page.click('#auth-submit');
  await devicesShown(page);
  return { context, page };
}

async function openTab(context, viewport = null) {
  const page = await context.newPage();
  if (viewport) await page.setViewportSize(viewport);
  await page.goto(`${BASE}/player/#/home`);
  await devicesShown(page);
  return page;
}

const playing = page => page.evaluate(() => {
  const a = document.getElementById('audio-el');
  const b = document.getElementById('audio-deck-b');
  return !(a.paused && b.paused);
});

const title = page => page.textContent('#dock-title');

async function startAlbum(page) {
  const button = page.locator('button[aria-label^="Play "]').first();
  await button.click();
  await page.waitForFunction(() => {
    const a = document.getElementById('audio-el');
    const b = document.getElementById('audio-deck-b');
    return !(a.paused && b.paused);
  }, null, { timeout: 15000 });
}

async function devicesText(page) {
  await page.click('#dock-devices-btn');
  await page.waitForSelector('#connect-popover:not([hidden])');
  const text = await page.innerText('#connect-popover');
  await page.keyboard.press('Escape');
  return text;
}

async function devicesTextUntil(page, pattern, tries = 20) {
  let text = '';
  for (let i = 0; i < tries; i += 1) {
    text = await devicesText(page);
    if (pattern.test(text)) return text;
    await page.waitForTimeout(250);
  }
  return text;
}

async function act(page, action, deviceId = '') {
  await page.click('#dock-devices-btn');
  await page.waitForSelector('#connect-popover:not([hidden])');
  const selector = deviceId
    ? `#connect-popover [data-connect-act="${action}"][data-device="${deviceId}"]`
    : `#connect-popover [data-connect-act="${action}"]`;
  await page.click(selector);
}

test('two tabs see each other, one steers the other, and closing a tab leaves the rest controllable', async () => {
  const { context, page: a } = await signedInContext();
  try {
    await startAlbum(a);
    const b = await openTab(context);
    assert.match(await devicesTextUntil(b, /Playing (on |in your other tab)/), /Playing in your other tab/);

    await act(b, 'control');
    await b.waitForSelector('#connect-banner:not([hidden])');
    const before = await title(a);
    await b.click('#dock-next');
    await a.waitForFunction(was => document.getElementById('dock-title').textContent !== was, before, { timeout: 8000 });
    const now = await title(a);
    await b.waitForFunction(want => document.getElementById('dock-title').textContent === want, now, { timeout: 5000 });
    assert.equal(await title(b), now, 'the controller shows what the other tab plays');

    await b.close();
    const c = await openTab(context);
    assert.match(await devicesTextUntil(c, /Control/), /Control/);
    await act(c, 'control');
    await c.waitForSelector('#connect-banner:not([hidden])');
    await c.click('#dock-play');
    await a.waitForFunction(() => {
      const x = document.getElementById('audio-el');
      const y = document.getElementById('audio-deck-b');
      return x.paused && y.paused;
    }, null, { timeout: 8000 });
    assert.equal(await playing(a), false, 'tab A paused from tab C after tab B closed');
  } finally {
    await context.close();
  }
});

test('a move into a tab that may not play yet keeps the music where it was, and one click starts it', async () => {
  const { context, page: a } = await signedInContext();
  try {
    await startAlbum(a);
    const blocked = await context.newPage();
    await blocked.addInitScript(() => {
      const real = HTMLMediaElement.prototype.play;
      window.__blockPlay = true;
      HTMLMediaElement.prototype.play = function play() {
        if (window.__blockPlay) {
          return Promise.reject(new DOMException("play() failed because the user didn't interact with the document first.", 'NotAllowedError'));
        }
        return real.call(this);
      };
    });
    await blocked.goto(`${BASE}/player/#/home`);
    await devicesShown(blocked);
    assert.match(await devicesTextUntil(a, /Move playback to /), /Move playback to /);

    const answer = a.waitForFunction(() => Array.from(document.querySelectorAll('#toast-host .toast'))
      .some(t => /needs a click before it plays/.test(t.textContent)), null, { timeout: 8000 });
    await act(a, 'moveThere');
    await answer;
    assert.equal(await playing(a), true, 'the music stayed where it was');
    await blocked.waitForSelector('#connect-autoplay:not([hidden])', { timeout: 8000 });
    assert.equal(await blocked.locator('#toast-host .toast.error').count(), 0, 'no generic playback error');

    await blocked.evaluate(() => { window.__blockPlay = false; });
    await blocked.click('#connect-autoplay-play');
    await blocked.waitForFunction(() => {
      const x = document.getElementById('audio-el');
      const y = document.getElementById('audio-deck-b');
      return !(x.paused && y.paused);
    }, null, { timeout: 8000 });
    await a.waitForFunction(() => {
      const x = document.getElementById('audio-el');
      const y = document.getElementById('audio-deck-b');
      return x.paused && y.paused;
    }, null, { timeout: 8000 });
    assert.equal(await blocked.isHidden('#connect-autoplay'), true);
  } finally {
    await context.close();
  }
});

async function onTop(page, selector) {
  return page.evaluate(sel => {
    const el = document.querySelector(sel);
    const r = el.getBoundingClientRect();
    const points = [
      [r.left + r.width / 2, r.top + r.height / 2],
      [r.left + 12, r.top + 12],
      [r.right - 12, r.bottom - 12],
    ];
    const inView = r.left >= 0 && r.top >= 0 && r.right <= innerWidth && r.bottom <= innerHeight;
    const hits = points.map(([x, y]) => document.elementFromPoint(x, y));
    const ok = inView && hits.every(hit => el.contains(hit));
    const name = hit => (hit ? `${hit.tagName.toLowerCase()}#${hit.id}.${String(hit.className).split(' ')[0]}` : 'none');
    return ok ? 'on top' : `rect ${Math.round(r.left)},${Math.round(r.top)} ${Math.round(r.width)}x${Math.round(r.height)} in ${innerWidth}x${innerHeight}; hits ${hits.map(name).join(' | ')}`;
  }, selector);
}

for (const [label, viewport, trigger] of [
  ['desktop', { width: 1280, height: 800 }, '#dock-devices-btn'],
  ['phone', { width: 390, height: 844 }, '#topbar-devices'],
]) {
  test(`the Devices popover sits above the queue drawer and Now Playing on ${label}, and Escape gives focus back`, async () => {
    const { context, page } = await signedInContext(viewport);
    try {
      await startAlbum(page);
      await page.evaluate(() => document.getElementById('dock-queue-btn')?.click());
      await page.waitForTimeout(400);
      assert.equal(await page.isVisible('#queue-drawer-backdrop .queue-drawer'), true, 'the queue drawer is open');
      await page.evaluate(sel => document.querySelector(sel).click(), trigger);
      await page.waitForSelector('#connect-popover:not([hidden])');
      assert.equal(await onTop(page, '#connect-popover'), 'on top', 'above the queue drawer');
      await page.keyboard.press('Escape');
      assert.equal(await page.isHidden('#connect-popover'), true);

      await page.keyboard.press('Escape');
      await page.evaluate(() => document.getElementById('dock-expand')?.click() || document.getElementById('dock-art')?.click());
      await page.waitForSelector('#immersive-view:not([hidden])', { timeout: 5000 });
      await page.click('#imm-devices');
      await page.waitForSelector('#connect-popover:not([hidden])');
      assert.equal(await onTop(page, '#connect-popover'), 'on top', 'above Now Playing');
      const first = await page.evaluate(() => document.activeElement?.closest('#connect-popover') !== null);
      assert.equal(first, true, 'focus moves into the popover');
      await page.keyboard.press('ArrowDown');
      await page.keyboard.press('Escape');
      assert.equal(await page.isHidden('#connect-popover'), true);
      assert.equal(await page.evaluate(() => document.activeElement?.id), 'imm-devices', 'focus returns to the button');
    } finally {
      await context.close();
    }
  });
}

test('media keys while controlling act on the other tab and never start music here', async () => {
  const { context, page: a } = await signedInContext();
  try {
    await startAlbum(a);
    const b = await context.newPage();
    await b.addInitScript(() => {
      const handlers = {};
      const session = navigator.mediaSession;
      const real = session.setActionHandler.bind(session);
      session.setActionHandler = (action, fn) => { handlers[action] = fn; return real(action, fn); };
      window.__mediaHandlers = handlers;
    });
    await b.goto(`${BASE}/player/#/home`);
    await devicesShown(b);
    assert.match(await devicesTextUntil(b, /Control/), /Control/);
    await act(b, 'control');
    await b.waitForSelector('#connect-banner:not([hidden])');
    await b.evaluate(() => window.__mediaHandlers.pause());
    await a.waitForFunction(() => {
      const x = document.getElementById('audio-el');
      const y = document.getElementById('audio-deck-b');
      return x.paused && y.paused;
    }, null, { timeout: 8000 });
    await b.evaluate(() => window.__mediaHandlers.play());
    await a.waitForFunction(() => {
      const x = document.getElementById('audio-el');
      const y = document.getElementById('audio-deck-b');
      return !(x.paused && y.paused);
    }, null, { timeout: 8000 });
    assert.equal(await playing(b), false, 'nothing plays in the controlling tab');
  } finally {
    await context.close();
  }
});

test('with both tabs playing, the other tab offers Control or Move playback there', async () => {
  const { context, page: a } = await signedInContext();
  try {
    await context.addInitScript(() => {
      localStorage.setItem('octo.connect.v1', JSON.stringify({ enabled: true, pauseWhenElsewhere: false }));
    });
    await a.reload();
    await devicesShown(a);
    await startAlbum(a);
    const b = await openTab(context);
    await startAlbum(b);
    assert.equal(await playing(a), true, 'the first tab keeps playing with the setting off');
    const text = await devicesTextUntil(b, /Move playback there/);
    assert.match(text, /Control/);
    assert.match(text, /Move playback there/);
  } finally {
    await context.close();
  }
});
