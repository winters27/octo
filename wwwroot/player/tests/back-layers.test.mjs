// Back with a dialog open (back-layers.js and the address functions of app.js), over a browser
// history that behaves like a real one: pushed entries, traversals that land later, popstate and
// hashchange.
//   node --test wwwroot/player/tests/back-layers.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const read = name => readFileSync(new URL(`../${name}`, import.meta.url), 'utf8');
const appSrc = read('app.js');
const BASE = 'https://octo.test/player/';

function browser(hash = '#/home') {
  const listeners = { popstate: [], hashchange: [] };
  const entries = [{ state: null, url: BASE + hash }];
  let index = 0;
  const hashOf = url => (url.includes('#') ? url.slice(url.indexOf('#')) : '');
  const fire = (type, ev = {}) => listeners[type].forEach(fn => fn(ev));
  const moved = (from, to) => {
    if (from !== to) setImmediate(() => fire('hashchange', { oldURL: from, newURL: to }));
  };
  const history = {
    scrollRestoration: 'auto',
    get state() { return entries[index].state; },
    pushState(state, _title, url) {
      entries.splice(index + 1);
      entries.push({ state, url: url ? BASE + url : entries[index].url });
      index += 1;
    },
    replaceState(state, _title, url) {
      entries[index] = { state, url: url ? (url.startsWith('#') ? BASE + url : url) : entries[index].url };
    },
    go(delta) {
      setImmediate(() => {
        const to = index + delta;
        if (to < 0 || to >= entries.length) return;
        const from = entries[index].url;
        index = to;
        fire('popstate', { state: entries[index].state });
        moved(from, entries[index].url);
      });
    },
  };
  const win = {
    history,
    location: {
      get href() { return entries[index].url; },
      get hash() { return hashOf(entries[index].url); },
      set hash(next) {
        const from = entries[index].url;
        history.pushState(null, '', next);
        fire('popstate', { state: null });
        moved(from, entries[index].url);
      },
    },
    addEventListener: (type, fn) => listeners[type].push(fn),
  };
  return {
    win,
    hashes: () => entries.map(e => hashOf(e.url)),
    at: () => index,
    async settle() {
      for (let i = 0; i < 12; i += 1) await new Promise(resolve => setTimeout(resolve, 0));
    },
    async back() {
      history.go(-1);
      await this.settle();
    },
    async forward() {
      history.go(1);
      await this.settle();
    },
  };
}

function layersFor(page) {
  const sandbox = { window: page.win, setTimeout, clearTimeout, Date };
  vm.createContext(sandbox);
  vm.runInContext(read('back-layers.js'), sandbox);
  return sandbox.window.OctoBackLayers.createBackLayers({ win: page.win });
}

// A dialog as app.js opens and closes one
function dialog(layers, key, log) {
  const it = {
    open() { layers.open(key, reason => { log.push([key, reason]); it.close(); }); },
    close() { layers.closed(key); },
  };
  return it;
}

test('Back closes the dialog and stays on the page; the next Back leaves the page', async () => {
  const page = browser('#/home');
  page.win.location.hash = '#/shares';
  const layers = layersFor(page);
  const log = [];
  dialog(layers, 'modal', log).open();
  await page.back();
  assert.equal(page.win.location.hash, '#/shares');
  assert.deepEqual(log, [['modal', 'back']]);
  assert.equal(layers.isOpen('modal'), false);
  await page.back();
  assert.equal(page.win.location.hash, '#/home');
  assert.equal(log.length, 1);
});

test('closing the dialog any other way leaves no extra Back press behind', async () => {
  const page = browser('#/home');
  page.win.location.hash = '#/shares';
  const layers = layersFor(page);
  const log = [];
  const modal = dialog(layers, 'modal', log);
  for (let i = 0; i < 3; i += 1) {
    modal.open();
    modal.close();
    await page.settle();
  }
  assert.equal(page.at(), 1, 'the page is the current entry again');
  assert.deepEqual(log, []);
  await page.back();
  assert.equal(page.win.location.hash, '#/home');
  assert.equal(page.win.history.scrollRestoration, 'auto');
});

test('nested layers close one at a time, the top one first', async () => {
  const page = browser('#/home');
  const layers = layersFor(page);
  const log = [];
  dialog(layers, 'player', log).open();
  dialog(layers, 'modal', log).open();
  await page.back();
  assert.deepEqual(log, [['modal', 'back']]);
  assert.equal(layers.isOpen('player'), true);
  await page.back();
  assert.deepEqual(log, [['modal', 'back'], ['player', 'back']]);
  assert.equal(page.at(), 0);
});

test('a menu that opens a dialog hands its entry over', async () => {
  const page = browser('#/home');
  const layers = layersFor(page);
  const log = [];
  const menu = dialog(layers, 'menu', log);
  menu.open();
  menu.close();
  dialog(layers, 'modal', log).open();
  await page.settle();
  assert.equal(page.at(), 1);
  await page.back();
  assert.deepEqual(log, [['modal', 'back']]);
  assert.equal(page.at(), 0);
});

test('a page opened from a dialog is one Back press away from the page under the dialog', async () => {
  const page = browser('#/home');
  const layers = layersFor(page);
  const modal = dialog(layers, 'modal', []);
  const native = hash => () => { page.win.location.hash = hash; };
  modal.open();
  modal.close();
  layers.go('#/album/1', native('#/album/1'));
  await page.settle();
  assert.deepEqual(page.hashes(), ['#/home', '#/album/1']);

  modal.open();
  modal.close();
  await new Promise(resolve => setTimeout(resolve, 0));
  layers.go('#/album/2', native('#/album/2'));
  await page.settle();
  assert.equal(page.win.location.hash, '#/album/2', 'a page asked for while an entry is being left still opens');
  await page.back();
  assert.equal(page.win.location.hash, '#/album/1');
});

test('a layer that asks about unsaved changes stays, under what it asks with', async () => {
  const page = browser('#/songs');
  const layers = layersFor(page);
  const log = [];
  const ask = dialog(layers, 'ask', log);
  const sheet = () => layers.open('sheet', () => { ask.open(); return false; });
  sheet();
  await page.back();
  assert.equal(layers.isOpen('sheet'), true);
  assert.equal(layers.isOpen('ask'), true);
  await page.back();
  assert.deepEqual(log, [['ask', 'back']], 'the second Back answers the question first');
  assert.equal(layers.isOpen('sheet'), true);
  assert.equal(page.win.location.hash, '#/songs');
});

test('Forward onto a closed dialog and a reload with one open both end on the page itself', async () => {
  const page = browser('#/home');
  page.win.location.hash = '#/shares';
  dialog(layersFor(page), 'modal', []).open();
  await page.back();
  await page.forward();
  assert.equal(page.at(), 1);

  const other = browser('#/home');
  other.win.location.hash = '#/shares';
  other.win.history.pushState({ backChain: 'before-reload', backDepth: 1 }, '');
  layersFor(other);
  await other.settle();
  assert.equal(other.at(), 1);
  await other.back();
  assert.equal(other.win.location.hash, '#/home');
});

test('an address that changed under an open layer is kept when the layer closes', async () => {
  const page = browser('#/songs');
  const layers = layersFor(page);
  const modal = dialog(layers, 'modal', []);
  modal.open();
  page.win.history.replaceState(page.win.history.state, '', '#/songs?s=abc');
  modal.close();
  await page.settle();
  assert.equal(page.at(), 0);
  assert.equal(page.win.location.hash, '#/songs?s=abc');
});

function appFunction(name) {
  const start = appSrc.indexOf(`    function ${name}(`);
  assert.ok(start >= 0, `app.js has ${name}`);
  return appSrc.slice(start, appSrc.indexOf('\n    }\n', start) + 7);
}

function addressFunctions(page, ui) {
  const names = ['syncHistoryButtons', 'replaceHashUrl', 'reconcileHistoryOnHashChange', 'pushHash', 'restoreAddress', 'leaveSmartAddress'];
  const context = vm.createContext({ ui, window: page.win, $: () => null });
  vm.runInContext(`${names.map(appFunction).join('\n')}\nthis.fns = { ${names.join(', ')} };`, context);
  return context.fns;
}

test('the smart playlist builder closes back onto Playlists, with no second Playlists behind it', async () => {
  const page = browser('#/home');
  const ui = { historyStack: [], forwardStack: [], expectedHash: '', backLayers: layersFor(page) };
  const app = addressFunctions(page, ui);
  app.pushHash('#/playlists');
  app.pushHash('#/smart/new');
  await page.settle();
  app.leaveSmartAddress();
  app.pushHash('#/album/9');
  await page.settle();
  assert.deepEqual(page.hashes(), ['#/home', '#/playlists', '#/album/9']);
  assert.deepEqual([...ui.historyStack], ['#/home', '#/playlists']);

  app.pushHash('#/playlists');
  app.pushHash('#/smart/new');
  await page.settle();
  app.leaveSmartAddress();
  await page.settle();
  assert.equal(page.win.location.hash, '#/playlists');
  assert.equal(page.at(), 3);
});

test('Keep editing after Back puts the builder back, and the next Back leads to Playlists again', async () => {
  const page = browser('#/home');
  const ui = { historyStack: [], forwardStack: [], expectedHash: '', backLayers: layersFor(page) };
  const app = addressFunctions(page, ui);
  app.pushHash('#/playlists');
  app.pushHash('#/smart/new');
  await page.settle();
  await page.back();
  const ask = dialog(ui.backLayers, 'modal-backdrop', []);
  ask.open();
  ask.close();
  app.restoreAddress('#/smart/new');
  await page.settle();
  assert.equal(page.win.location.hash, '#/smart/new');
  await page.back();
  assert.equal(page.win.location.hash, '#/playlists');
});

test('every overlay the player opens is one Back closes, and the script is in the page', () => {
  const opened = [...appSrc.matchAll(/openOverlay\((\w+)\)/g)].length;
  assert.ok(opened >= 7);
  const closes = appSrc.slice(appSrc.indexOf('const BACK_CLOSES = {'), appSrc.indexOf('const BACK_TOUCH_ONLY'));
  for (const id of ['modal-backdrop', 'immersive-view', 'queue-drawer-backdrop', 'command-palette', 'account-menu', 'track-menu', 'item-context-menu']) {
    assert.ok(closes.includes(`'${id}':`), id);
  }
  const html = read('index.html');
  assert.ok(html.indexOf('/player/back-layers.js') > 0);
  assert.ok(html.indexOf('/player/back-layers.js') < html.indexOf('/player/app.js'));
  assert.match(read('sw.js'), /'\/player\/back-layers\.js'/);
});
