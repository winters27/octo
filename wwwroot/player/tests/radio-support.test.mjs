// What the player knows of the server's extra features when a request fails, and the radio mix
// buttons that follow from it.
//   node --test wwwroot/player/tests/radio-support.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const appSrc = readFileSync(new URL('../app.js', import.meta.url), 'utf8');

function appFunction(name) {
  const found = new RegExp(`\\n    (?:async )?function ${name}\\(`).exec(appSrc);
  assert.ok(found, `app.js has ${name}`);
  return appSrc.slice(found.index + 1, appSrc.indexOf('\n    }\n', found.index) + 7);
}

const OFFERS = [{ name: 'octoRadioDiscovery', versions: [1] }, { name: 'octoSongFix', versions: [1] }];
const offline = () => { throw new TypeError('Failed to fetch'); };

function page() {
  const waits = [];
  const drawn = [];
  const p = {
    waits,
    drawn,
    answer: offline,
    ui: { extensions: [], extensionsRead: false, extensionsTries: 0, extensionsTimer: null, supportsRadioDiscovery: false, supportsSongFix: false },
  };
  const scope = {
    ui: p.ui,
    prefs: null,
    $: () => null,
    engine: { getSnapshot: () => 'now' },
    renderPlayerChrome: snap => drawn.push(snap),
    readDashboardPort: async () => null,
    hasRadioDiscoveryExtension: list => list.some(e => e.name === 'octoRadioDiscovery'),
    client: { getSession: () => ({ username: 'sam' }), getUser: async () => null, getOpenSubsonicExtensions: async () => p.answer() },
    setTimeout: (fn, ms) => { waits.push({ fn, ms }); return waits.length; },
    clearTimeout: () => {},
  };
  const context = vm.createContext(scope);
  vm.runInContext(`${['applyExtensions', 'hasNoExtensionsCall', 'askExtensionsAgain', 'hydrateUserProfile'].map(appFunction).join('\n')}\nthis.hydrate = hydrateUserProfile;`, context);
  p.hydrate = () => context.hydrate();
  p.next = async () => { waits.at(-1).fn(); await p.ui.profilePromise; };
  return p;
}

test('a failed request keeps what the server offered before', async () => {
  const p = page();
  p.answer = () => OFFERS;
  await p.hydrate();
  assert.equal(p.ui.supportsRadioDiscovery, true);
  p.answer = offline;
  await p.hydrate();
  assert.equal(p.ui.supportsRadioDiscovery, true);
  assert.equal(p.ui.supportsSongFix, true);
  assert.deepEqual(p.ui.extensions, OFFERS);
  assert.equal(p.waits.length, 0);
});

test('with nothing known yet, a failed request is made again soon, later each time, until one is answered', async () => {
  const p = page();
  await p.hydrate();
  assert.equal(p.ui.extensionsRead, false);
  await p.next();
  await p.next();
  assert.deepEqual(p.waits.map(w => w.ms), [1000, 2000, 4000]);
  p.answer = () => OFFERS;
  await p.next();
  assert.equal(p.waits.length, 3);
  assert.equal(p.ui.supportsRadioDiscovery, true);
  assert.deepEqual(p.drawn, ['now'], 'the mix button comes without waiting for the next song');
  assert.match(appSrc, /addEventListener\('online', \(\) => \{\s*if \(ui\.extensionsTimer\) ui\.profilePromise = hydrateUserProfile\(\);/);
});

test('a real answer without the extension turns it off, and a server without the call is not asked forever', async () => {
  const p = page();
  p.answer = () => OFFERS;
  await p.hydrate();
  p.answer = () => [{ name: 'octoSongFix', versions: [1] }];
  await p.hydrate();
  assert.equal(p.ui.supportsRadioDiscovery, false);
  assert.equal(p.ui.supportsSongFix, true);

  const old = page();
  old.answer = () => { throw new Error('Server returned HTTP 404 for getOpenSubsonicExtensions.'); };
  await old.hydrate();
  assert.equal(old.ui.extensionsRead, true);
  assert.equal(old.waits.length, 0);
});

test('both mix buttons hide when the server has no slider for outside songs', () => {
  const els = new Map(['queue-radio-mix-bar', 'queue-radio-mix-pill', 'queue-radio-mix-label'].map(id => [id, { hidden: false, textContent: '', classList: { toggle() {} }, setAttribute() {} }]));
  const ui = { queueTab: 'upnext', supportsRadioDiscovery: false };
  const scope = { ui, $: id => els.get(id) || null, root: {}, esc: String, artImgTag: () => '', fmtTime: String };
  const context = vm.createContext(scope);
  vm.runInContext(`${['syncQueueRadioBar', 'renderQueueList'].map(appFunction).join('\n')}\nthis.bar = syncQueueRadioBar; this.list = renderQueueList;`, context);
  const snap = { queue: [{ id: 'a', title: 'A' }], index: 0, radioSession: { id: 1, effectivePercent: 0 } };
  const drawer = els.get('queue-radio-mix-bar');
  const panel = { innerHTML: '' };
  context.bar(snap);
  context.list(panel, snap, true);
  assert.equal(drawer.hidden, true);
  assert.doesNotMatch(panel.innerHTML, /radio-mix-pill/);
  ui.supportsRadioDiscovery = true;
  context.bar(snap);
  context.list(panel, snap, true);
  assert.equal(drawer.hidden, false);
  assert.match(panel.innerHTML, /radio-mix-pill[\s\S]*\(0%\)/);
});
