// Where pages open and where Back returns to (page-scroll.js and the address functions of app.js),
// over a browser history that behaves like a real one and a stage whose height follows its page.
//   node --test wwwroot/player/tests/page-scroll.test.mjs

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

const tick = () => new Promise(resolve => setTimeout(resolve, 0));

function player(page = browser('#/home'), { storage = null } = {}) {
  const win = page.win;
  const watchers = new Set();
  const classes = new Set();
  const stage = {
    loading: false,
    classList: { add: c => classes.add(c), remove: c => classes.delete(c) },
    querySelector: () => (stage.loading ? {} : null),
  };
  const root = { scrollHeight: 800 };
  const listen = win.addEventListener;
  const own = {};
  Object.assign(win, {
    innerHeight: 800,
    scrollY: 0,
    document: { documentElement: root },
    scrollTo: (_x, y) => { win.scrollY = Math.max(0, Math.min(y, root.scrollHeight - win.innerHeight)); },
    MutationObserver: class {
      constructor(fn) { this.fn = fn; }
      observe() { watchers.add(this.fn); }
      disconnect() { watchers.delete(this.fn); }
    },
    addEventListener: (type, fn) => {
      if (type === 'popstate' || type === 'hashchange') listen(type, fn);
      else (own[type] ||= []).push(fn);
    },
  });
  const sandbox = { window: win, setTimeout, clearTimeout, Date };
  vm.createContext(sandbox);
  vm.runInContext(read('back-layers.js'), sandbox);
  vm.runInContext(read('page-scroll.js'), sandbox);
  const ui = { historyStack: [], forwardStack: [], expectedHash: '', view: '', manage: null };
  ui.backLayers = win.OctoBackLayers.createBackLayers({ win });
  ui.pages = win.OctoPageScroll.createPageScroll({ win, stage: () => stage, storage });

  const shown = [];
  const draw = height => {
    root.scrollHeight = height;
    win.scrollTo(0, win.scrollY);
    for (const fn of [...watchers]) fn();
  };
  const names = ['opensOverPage', 'syncHistoryButtons', 'extractHashFromUrl', 'replaceHashUrl', 'reconcileHistoryOnHashChange', 'pushHash', 'restoreAddress', 'leaveSmartAddress', 'navigateRoute', 'navigateBack', 'navigateForward'];
  const context = vm.createContext({
    ui,
    window: win,
    manage: null,
    $: () => null,
    parseRouteHash: hash => ({ name: hash.slice(2) }),
    openRoute: (route, opts) => {
      if (opts.updateHash) context.fns.pushHash(`#/${route.name}`);
      if (route.name === 'smart/new') return;
      ui.view = route.name;
      shown.push([route.name, win.scrollY, classes.has('is-returning')]);
      stage.loading = true;
      draw(900);
      setTimeout(() => { stage.loading = false; draw(5000); }, 0);
    },
  });
  vm.runInContext(`${names.map(appFunction).join('\n')}\nthis.fns = { ${names.join(', ')} };`, context);
  const start = appSrc.indexOf("window.addEventListener('hashchange', ev => {");
  vm.runInContext(appSrc.slice(start, appSrc.indexOf('\n    });\n', start) + 8), Object.assign(context, { client: { isSignedIn: () => true }, openRoute: context.openRoute, ...context.fns }));
  ui.pages.begin();
  return {
    page, win, ui, app: context.fns, shown, stage, draw, classes,
    fire: (type, ev = {}) => (own[type] || []).forEach(fn => fn(ev)),
    async open(name) {
      context.fns.navigateRoute({ name });
      await page.settle();
    },
    async read(y) {
      win.scrollTo(0, y);
      await tick();
    },
  };
}

function appFunction(name) {
  const start = appSrc.indexOf(`    function ${name}(`);
  assert.ok(start >= 0, `app.js has ${name}`);
  return appSrc.slice(start, appSrc.indexOf('\n    }\n', start) + 7);
}

test('a page opened fresh starts at the top, from a click and from a link', async () => {
  const p = player();
  await p.open('albums');
  await p.read(2400);
  await p.open('album/1');
  assert.equal(p.win.scrollY, 0);
  assert.deepEqual(p.shown.at(-1), ['album/1', 0, false]);
  await p.read(900);
  p.win.location.hash = '#/settings/playback';
  await p.page.settle();
  assert.equal(p.win.scrollY, 0);
  await p.read(700);
  await p.open('settings/playback');
  assert.equal(p.win.scrollY, 0, 'the open page clicked again goes to its top');
});

test('Back and Forward return to where each page was, every visit on its own', async () => {
  const p = player();
  await p.open('albums');
  await p.read(2400);
  await p.open('album/1');
  await p.read(300);
  await p.open('albums');
  assert.equal(p.win.scrollY, 0);
  await p.read(1100);
  await p.page.back();
  assert.deepEqual([p.win.location.hash, p.win.scrollY], ['#/album/1', 300]);
  await p.page.back();
  assert.deepEqual([p.win.location.hash, p.win.scrollY], ['#/albums', 2400]);
  await p.page.forward();
  await p.page.forward();
  assert.deepEqual([p.win.location.hash, p.win.scrollY], ['#/albums', 1100]);
});

test('the page stays unseen until it is tall enough again, then shows in place', async () => {
  const p = player();
  await p.open('albums');
  await p.read(2400);
  await p.open('album/1');
  p.win.history.go(-1);
  while (p.shown.at(-1)[0] !== 'albums') await new Promise(resolve => setImmediate(resolve));
  assert.equal(p.shown.at(-1)[2], true, 'hidden while it loads');
  assert.ok(p.win.scrollY < 2400);
  while (p.stage.loading) await new Promise(resolve => setImmediate(resolve));
  assert.equal(p.win.scrollY, 2400, 'in place in the same task its rows arrive');
  assert.equal(p.classes.has('is-returning'), false);
});

test('the Back and Forward buttons in the page keep the places too', async () => {
  const p = player();
  await p.open('albums');
  await p.read(2400);
  await p.open('album/1');
  await p.read(300);
  await p.open('artist/2');
  p.app.navigateBack('home');
  await p.page.settle();
  assert.deepEqual([p.win.location.hash, p.win.scrollY], ['#/album/1', 300]);
  p.app.navigateBack('home');
  await p.page.settle();
  assert.deepEqual([p.win.location.hash, p.win.scrollY], ['#/albums', 2400]);
  p.app.navigateForward();
  await p.page.settle();
  assert.deepEqual([p.win.location.hash, p.win.scrollY], ['#/album/1', 300]);
});

test('a dialog, Back closing it and a refresh under it never move the page', async () => {
  const p = player();
  await p.open('albums');
  await p.read(2400);
  const moves = [];
  const real = p.win.scrollTo;
  p.win.scrollTo = (x, y) => { moves.push(y); real(x, y); };
  p.ui.backLayers.open('modal', () => {});
  await p.page.back();
  p.ui.backLayers.open('modal', () => {});
  p.ui.backLayers.closed('modal');
  await p.page.settle();
  assert.deepEqual(moves, []);
  assert.equal(p.win.scrollY, 2400);

  p.ui.pages.hold();
  p.stage.loading = true;
  p.draw(900);
  p.stage.loading = false;
  p.draw(5000);
  assert.equal(p.win.scrollY, 2400, 'a page that loads again in place stays where it was');
  assert.match(appFunction('setLoading'), /ui\.pages\?\.hold\(\);/);
});

test('a page opened from a dialog starts at the top, and Back returns under the dialog', async () => {
  const p = player();
  await p.open('albums');
  await p.read(2400);
  p.ui.backLayers.open('modal', () => {});
  p.ui.backLayers.closed('modal');
  await p.open('album/7');
  assert.equal(p.win.scrollY, 0);
  await p.page.back();
  assert.deepEqual([p.win.location.hash, p.win.scrollY], ['#/albums', 2400]);
});

test('the smart playlist builder opens and closes over Playlists without moving it', async () => {
  const p = player();
  await p.open('playlists');
  await p.read(1300);
  p.app.pushHash('#/smart/new');
  await p.page.settle();
  assert.equal(p.win.scrollY, 1300);
  p.app.leaveSmartAddress();
  await p.page.settle();
  assert.equal(p.win.scrollY, 1300);
  p.win.location.hash = '#/smart/new';
  await p.page.settle();
  assert.equal(p.win.scrollY, 1300, 'from the link on the page as well');
  p.ui.view = 'playlists';
  p.app.leaveSmartAddress();
  await p.page.settle();
  assert.deepEqual([p.win.location.hash, p.win.scrollY], ['#/playlists', 1300]);
  await p.open('album/1');
  await p.page.back();
  assert.equal(p.win.scrollY, 1300);
});

test('scrolling while the page comes back wins', async () => {
  const p = player();
  await p.open('albums');
  await p.read(2400);
  await p.open('album/1');
  p.win.history.go(-1);
  while (p.shown.at(-1)[0] !== 'albums') await new Promise(resolve => setImmediate(resolve));
  p.fire('touchmove');
  await p.page.settle();
  assert.ok(p.win.scrollY < 200);
  assert.equal(p.classes.has('is-returning'), false);
});

test('a reload keeps the place, and the places behind it', async () => {
  const kept = new Map();
  const storage = { getItem: k => kept.get(k) ?? null, setItem: (k, v) => kept.set(k, v), removeItem: k => kept.delete(k) };
  const page = browser('#/home');
  const before = player(page, { storage });
  await before.open('albums');
  await before.read(2400);
  await before.open('artist/3');
  await before.read(600);
  before.fire('pagehide');

  const fresh = browser('#/home');
  fresh.win.history.replaceState({ pageAt: 1 }, '', '#/albums');
  fresh.win.history.pushState({ pageAt: 2 }, '', '#/artist/3');
  const after = player(fresh, { storage });
  after.draw(5000);
  assert.equal(after.win.scrollY, 600);
  await fresh.back();
  assert.deepEqual([after.win.location.hash, after.win.scrollY], ['#/albums', 2400]);
  after.ui.pages.forget();
  assert.equal(kept.size, 0);
  assert.match(appFunction('signOutUser'), /ui\.pages\?\.forget\(\);/);
});

test('the module is in the page before the app, and kept for offline', () => {
  const html = read('index.html');
  assert.ok(html.indexOf('/player/page-scroll.js') > 0);
  assert.ok(html.indexOf('/player/page-scroll.js') < html.indexOf('/player/app.js'));
  assert.match(read('sw.js'), /'\/player\/page-scroll\.js'/);
  assert.match(read('player.css'), /#main-stage\.is-returning \{ visibility: hidden; \}/);
});
