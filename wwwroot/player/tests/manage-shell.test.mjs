// Library tools wiring in the player shell (app.js, index.html, sw.js, player.css, manage.css):
//   node --test octo/wwwroot/player/tests/manage-shell.test.mjs

import assert from 'node:assert/strict';
import { readFileSync, readdirSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const dir = new URL('../', import.meta.url);
const read = name => readFileSync(new URL(name, dir), 'utf8');
const appSrc = read('app.js');
const indexHtml = read('index.html');
const swSrc = read('sw.js');
const playerCss = read('player.css');
const manageCss = read('manage.css');
const manageFiles = ['manage-core.js', 'manage.js', 'manage-inspector.js', 'manage-smart.js'];

function loadApp() {
  const sandbox = { window: {}, URLSearchParams, setTimeout, clearTimeout };
  vm.createContext(sandbox);
  vm.runInContext(appSrc, sandbox, { filename: 'app.js' });
  return sandbox.window.OctoWebPlayer;
}

const plain = v => JSON.parse(JSON.stringify(v));

test('every library route parses, and a list keeps its state only when ?s= is there', () => {
  const App = loadApp();
  assert.deepEqual(plain(App.parseRouteHash('#/songs')), { name: 'songs' });
  assert.deepEqual(plain(App.parseRouteHash('#/songs?s=eyJ2Ijoi')), { name: 'songs', state: 'eyJ2Ijoi' });
  assert.deepEqual(plain(App.parseRouteHash('#/albums')), { name: 'albums', sort: '' });
  assert.deepEqual(plain(App.parseRouteHash('#/albums?s=abc_-')), { name: 'albums', sort: '', state: 'abc_-' });
  assert.deepEqual(plain(App.parseRouteHash('#/artists?s=xyz')), { name: 'artists', state: 'xyz' });
  assert.deepEqual(plain(App.parseRouteHash('#/wanted')), { name: 'wanted' });
  assert.deepEqual(plain(App.parseRouteHash('#/attention')), { name: 'attention' });
  assert.deepEqual(plain(App.parseRouteHash('#/attention/covers')), { name: 'attention', kind: 'covers' });
  // The dashboard's links into the player
  assert.deepEqual(plain(App.parseRouteHash('#/attention/better-copy')), { name: 'attention', kind: 'better-copy' });
  assert.deepEqual(plain(App.parseRouteHash('#/trash')), { name: 'trash' });
  assert.deepEqual(plain(App.parseRouteHash('#/smart/new')), { name: 'smart', id: 'new' });
  assert.deepEqual(plain(App.parseRouteHash('#/smart/pl%2F7')), { name: 'smart', id: 'pl/7' });
  assert.deepEqual(plain(App.parseRouteHash('#/smart')), { name: 'home' });
});

test('the library hosts sit directly under body, outside the shell, before the toasts', () => {
  const start = indexHtml.indexOf('id="app-shell"');
  assert.ok(start > 0);
  // Walk the div nesting from the shell's own tag to find where it closes
  const open = indexHtml.lastIndexOf('<div', start);
  const tags = /<div\b|<\/div>/g;
  tags.lastIndex = open;
  let depth = 0;
  let end = -1;
  for (let m = tags.exec(indexHtml); m; m = tags.exec(indexHtml)) {
    depth += m[0] === '</div>' ? -1 : 1;
    if (depth === 0) {
      end = m.index;
      break;
    }
  }
  assert.ok(end > open, 'the shell closes');
  const toastAt = indexHtml.indexOf('id="toast-host"');
  for (const id of ['manage-bar-host', 'manage-inspector-host', 'manage-sheet-host', 'manage-pop-host']) {
    const at = indexHtml.indexOf(`id="${id}"`);
    assert.ok(at > end, `${id} is outside the shell`);
    assert.ok(at < toastAt, `${id} comes before the toast stack`);
  }
  assert.match(indexHtml, /href="\/player\/manage\.css"/);
});

test('one layer scale: the panel layer sits between the Lens and the drawer', () => {
  const z = name => Number((playerCss.match(new RegExp(`--z-${name}:\\s*(\\d+)`)) || [])[1]);
  assert.equal(z('panel'), 35);
  assert.ok(z('dock') < z('panel') && z('panel') < z('drawer'));
  assert.match(manageCss, /\.m-bar-host\s*\{[^}]*z-index:\s*var\(--z-panel\)/);
  assert.match(manageCss, /\.m-inspector\.is-docked\s*\{[^}]*z-index:\s*var\(--z-panel\)/);
  assert.match(manageCss, /\.m-inspector\.is-sheet\s*\{[^}]*z-index:\s*var\(--z-drawer\)/);
  assert.match(manageCss, /\.m-sheet-backdrop\s*\{[^}]*z-index:\s*var\(--z-drawer\)/);
  assert.match(manageCss, /\.m-pop\s*\{[^}]*z-index:\s*var\(--z-menu\)/);
  // Only small local stacking numbers; every real layer comes from the scale
  for (const m of manageCss.matchAll(/z-index:\s*(-?\d+)/g)) assert.ok(Math.abs(Number(m[1])) <= 2, m[0]);
  assert.match(playerCss, /\.dock\s*\{[^}]*container:\s*dock \/ inline-size/);
  assert.match(playerCss, /body\.inspector-open \.dock\s*\{/);
  assert.match(manageCss, /body\.is-selecting \.mobile-tabs\s*\{\s*display:\s*none/);
});

test('library tools never reuse the classic rows or their click hooks', () => {
  for (const name of manageFiles) {
    const src = read(name);
    for (const banned of ['track-row', 'album-card', 'artist-card', 'data-play-album', 'data-play-next', 'data-toggle-star', 'data-add-to-pl']) {
      assert.equal(src.includes(banned), false, `${name} uses ${banned}`);
    }
  }
});

test('brand guards hold in every player script and the library stylesheet', () => {
  const scripts = readdirSync(dir).filter(f => f.endsWith('.js'));
  assert.ok(manageFiles.every(f => scripts.includes(f)));
  const allowedAppUrls = new Set([
    'https://github.com/winters27/octo-player/releases/latest',
    'https://octoplayer.app/testflight/',
    'https://winters27.github.io/octo/fdroid/',
    'https://github.com/winters27/octo-player',
  ]);
  for (const name of [...scripts, 'manage.css', 'index.html']) {
    const src = read(name);
    assert.equal(src.includes(String.fromCharCode(0x2014)), false, `${name} has an em dash`);
    if (name === 'app.js') {
      const urls = src.match(/https?:\/\/[^\s'"<>]+/g) || [];
      for (const url of urls) {
        assert.ok(allowedAppUrls.has(url), `${name} has unverified external URL: ${url}`);
      }
    } else {
      assert.doesNotMatch(src, /https?:\/\//, `${name} loads from outside`);
    }
    assert.doesNotMatch(src, /\bteal\b|#14b8a6|#2dd4bf/i, `${name} uses teal`);
  }
  // The word guard covers the library tools' own files only (manage*.js and manage.css); the
  // older player files keep their own wording rules
  const libraryOwn = [...scripts.filter(f => /^manage.*\.js$/.test(f)), 'manage.css'];
  assert.ok(manageFiles.every(f => libraryOwn.includes(f)));
  for (const name of libraryOwn) {
    assert.doesNotMatch(read(name), /lossless/i, `${name} says lossless`);
  }
});

test('list rows grow with a wrapped title; no title is clamped, clipped or cut with an ellipsis', () => {
  const rule = sel => (manageCss.match(new RegExp(`(?:^|\\n)${sel.replace(/[.]/g, '\\.')}\\s*\\{([^}]*)\\}`)) || [])[1] || '';
  const row = rule('.m-row');
  assert.ok(row, 'the .m-row rule is there');
  assert.match(row, /min-height:\s*var\(--m-row-h\)/);
  assert.doesNotMatch(row, /(^|[^-])height:/, 'a row has no fixed height');
  assert.match(rule('.m-gridrow'), /padding-bottom:\s*26px/, 'the space under a card row is part of its measured height');
  for (const sel of ['.m-row .m-c-title', '.m-two-title', '.m-card-title', '.m-insp-title']) {
    const body = rule(sel);
    assert.ok(body, `${sel} has a rule`);
    assert.doesNotMatch(body, /white-space:\s*nowrap|line-clamp|text-overflow|max-height/, `${sel} can cut a title short`);
  }
  assert.doesNotMatch(manageCss, /line-clamp|text-overflow:\s*ellipsis/);
});

test('the shell cache holds every library file and moved to a new name', () => {
  assert.match(swSrc, /const CACHE_NAME = 'octo-afterglow-shell-v15';/);
  for (const f of [...manageFiles, 'manage.css']) assert.match(swSrc, new RegExp(`'/player/${f.replace('.', '\\.')}'`));
  for (const m of indexHtml.matchAll(/<script src="([^"]+)"/g)) assert.ok(swSrc.includes(`'${m[1]}'`), `${m[1]} is cached`);
  const order = ['subsonic.js', 'manage-core.js', 'manage-inspector.js', 'manage-smart.js', 'manage.js', 'app.js']
    .map(f => indexHtml.indexOf(`src="/player/${f}"`));
  assert.ok(order.every(i => i > 0));
  assert.deepEqual(order, [...order].sort((a, b) => a - b), 'scripts load core first and app last');
});

test('every icon the library tools draw is in the sprite', () => {
  const have = new Set([...indexHtml.matchAll(/<symbol id="(pi-[a-z-]+)"/g)].map(m => m[1]));
  const used = new Set();
  for (const name of [...manageFiles, 'manage-attention.js']) {
    for (const m of read(name).matchAll(/['"#](pi-[a-z][a-z-]*[a-z])['"]/g)) used.add(m[1]);
  }
  assert.ok(used.size > 10);
  for (const id of used) assert.ok(have.has(id), `${id} is missing from the sprite`);
});

test('the app starts without the library tools and never waits on them to open a page', () => {
  assert.match(appSrc, /if \(!Manage\?\.createManage \|\| !core\?\.createCapabilityGate\) return;/);
  const enter = appSrc.slice(appSrc.indexOf('async function enterApp()'), appSrc.indexOf('// ── Event Wiring'));
  assert.ok(enter.indexOf('startLibraryTools();') > 0);
  assert.ok(enter.indexOf('startLibraryTools();') < enter.indexOf('await ui.profilePromise'));
  assert.doesNotMatch(enter, /await\s+(capabilities|startLibraryTools|loadCapabilities)/);
  const signOut = appSrc.slice(appSrc.indexOf('function signOutUser()'), appSrc.indexOf('// ── Auth & Session Lifecycle'));
  assert.match(signOut, /manage\.destroy\(\)/);
  assert.match(signOut, /capabilities\.reset\(\)/);
  assert.ok(signOut.indexOf('manage.destroy()') < signOut.indexOf('client.signOut()'));
});

test('list filters replace the address; they never add history or set the hash', () => {
  const src = read('manage.js');
  assert.match(src, /history\.replaceState\(/);
  assert.doesNotMatch(src, /pushState\(|location\.hash\s*=[^=]|pushHash\(/);
});

// ── app.js functions run on their own ───────────────────────────────
// Takes one `function name(...) {...}` out of app.js by matching its braces, so a test can run
// the real code with stand-ins for what it calls
function appFunction(name) {
  const rawStart = appSrc.indexOf(`function ${name}(`);
  assert.ok(rawStart >= 0, `app.js has ${name}`);
  const start = appSrc.slice(Math.max(0, rawStart - 6), rawStart) === 'async ' ? rawStart - 6 : rawStart;
  let i = appSrc.indexOf('(', start);
  let depth = 0;
  for (; i < appSrc.length; i += 1) {
    if (appSrc[i] === '(') depth += 1;
    else if (appSrc[i] === ')' && --depth === 0) break;
  }
  i = appSrc.indexOf('{', i);
  depth = 0;
  for (let j = i; j < appSrc.length; j += 1) {
    if (appSrc[j] === '{') depth += 1;
    else if (appSrc[j] === '}' && --depth === 0) return appSrc.slice(start, j + 1);
  }
  throw new Error(`${name} does not close`);
}

// Runs the named app.js functions in one context with the given stand-ins
function runApp(names, scope) {
  const context = vm.createContext({ ...scope });
  vm.runInContext(`${names.map(appFunction).join('\n')}\nthis.fns = { ${names.join(', ')} };`, context);
  return context.fns;
}

// A small page for the real library tools (manage-core.js and manage.js)
function fakeEl(tag = 'div') {
  const set = new Set();
  const listeners = new Map();
  const el = {
    tagName: tag.toUpperCase(),
    children: [],
    parentNode: null,
    dataset: {},
    style: { setProperty() {} },
    attrs: {},
    innerHTML: '',
    classes: set,
    listeners,
    classList: {
      add: (...c) => c.forEach(x => set.add(x)),
      remove: (...c) => c.forEach(x => set.delete(x)),
      toggle: (c, on) => {
        const want = on === undefined ? !set.has(c) : Boolean(on);
        if (want) set.add(c);
        else set.delete(c);
        return want;
      },
      contains: c => set.has(c),
    },
    appendChild(child) {
      if (child.parentNode) child.remove();
      child.parentNode = el;
      el.children.push(child);
      return child;
    },
    remove() {
      if (!el.parentNode) return;
      el.parentNode.children = el.parentNode.children.filter(c => c !== el);
      el.parentNode = null;
    },
    replaceChildren() { for (const c of el.children.slice()) c.remove(); },
    setAttribute(k, v) { el.attrs[k] = String(v); },
    removeAttribute(k) { delete el.attrs[k]; },
    addEventListener(type, fn) {
      if (!listeners.has(type)) listeners.set(type, new Set());
      listeners.get(type).add(fn);
    },
    removeEventListener(type, fn) { listeners.get(type)?.delete(fn); },
    getBoundingClientRect: () => ({ top: 200, height: 0 }),
    querySelector: () => null,
    querySelectorAll: () => [],
    contains: () => false,
    closest: () => null,
    focus() {},
  };
  return el;
}

function libraryTools({ answers = {}, inspector = null } = {}) {
  const sandbox = { window: {}, console, AbortController, setTimeout, clearTimeout, TextEncoder, TextDecoder };
  vm.createContext(sandbox);
  for (const file of ['manage-core.js', 'manage.js']) vm.runInContext(read(file), sandbox, { filename: file });
  const win = sandbox.window;
  if (inspector) win.OctoManageInspector = { createInspector: () => inspector };
  const body = fakeEl('body');
  const doc = fakeEl('document');
  doc.body = body;
  doc.createElement = tag => fakeEl(tag);
  const page = fakeEl('window');
  Object.assign(page, { innerHeight: 800, innerWidth: 1280, scrollY: 0, location: { hash: '#/songs', href: 'http://octo/player/#/songs' }, history: { state: null, replaceState() {} } });
  const hosts = { bar: fakeEl(), inspector: fakeEl(), sheet: fakeEl(), pop: fakeEl(), slab: fakeEl(), toast: fakeEl() };
  const stage = fakeEl('main');
  const parts = {};
  for (const sel of ['[data-m-list]', '[data-m-grid]', '[data-m-headrow]', '[data-m-spacer]', '[data-m-status]', '[data-m-empty]', '[data-m-controls]', '[data-m-mount]']) parts[sel] = fakeEl();
  stage.querySelector = sel => parts[sel] || null;
  const reply = (endpoint, params) => {
    const a = answers[endpoint];
    return typeof a === 'function' ? a(params) : Promise.resolve(a || {});
  };
  const client = { call: reply, post: reply, callRules: reply, upload: reply, restUrl: e => `/rest/${e}` };
  const manage = win.OctoManage.createManage({
    doc,
    win: page,
    client,
    hosts,
    esc: s => String(s ?? ''),
    fmtTime: s => String(s),
    toast: () => {},
    announce: () => {},
    openModal: () => {},
    closeModal: () => {},
    libraryTabs: () => '',
    stageEl: () => stage,
    playTracks: () => {},
    playItems: () => {},
    openAlbum: () => {},
    openArtist: () => {},
    openRoute: () => {},
    navigate: () => {},
    coverArtUrl: () => '',
    playlists: () => [],
    username: () => 'sam',
  });
  return { win, manage, body, hosts, page, parts, core: win.OctoManageCore };
}

async function settle() {
  for (let i = 0; i < 5; i += 1) await new Promise(resolve => setImmediate(resolve));
}

// The real navigateRoute and openRoute over the real library tools; each page opener records
// what opened
function shell(tools) {
  const opened = [];
  const opener = name => (...args) => opened.push([name, ...JSON.parse(JSON.stringify(args))]);
  const scope = {
    manage: tools.manage,
    window: tools.page,
    MANAGE_ONLY: new Set(['wanted', 'attention', 'trash']),
    ui: { albumSort: 'newest', favTab: 'songs', historyStack: [] },
    $: () => null,
    pushHash: hash => opened.push(['pushHash', hash]),
  };
  for (const name of ['showSongs', 'showAlbums', 'showAlbumDetail', 'showArtists', 'showManaged', 'showSmart', 'showArtistDetail', 'showPlaylists', 'showPlaylistDetail', 'showFavorites', 'showExplore', 'showGenreDetail', 'showSearch', 'showHome']) {
    scope[name] = opener(name);
  }
  return { ...runApp(['navigateRoute', 'openRoute', 'drawRoute'], scope), opened };
}

test('a click away from the library tools drops the selection bar, ends a mounted view and asks about unsaved tags', async () => {
  // 1. A selection in the Songs list: the bar is up and the phone tabs are hidden
  const items = Array.from({ length: 20 }, (_, i) => ({ id: `s${i}`, title: `Song ${i}`, stamp: `v${i}` }));
  let answer = 'keep';
  const asked = [];
  let unsaved = false;
  const inspector = {
    open: () => { unsaved = true; },
    isOpen: () => unsaved,
    hasUnsaved: () => unsaved,
    isSheetOpen: () => false,
    ask: () => {
      asked.push(answer);
      return Promise.resolve(answer);
    },
    save: () => Promise.resolve(true),
    discard: () => { unsaved = false; },
    close: () => { unsaved = false; },
    refresh() {},
    follow() {},
    destroy() {},
    handleEscape: () => false,
  };
  const tools = libraryTools({
    answers: { getLibraryList: { libraryList: { total: 20, items, next: null } } },
    inspector,
  });
  const app = shell(tools);
  tools.manage.renderRoute({ name: 'songs' });
  await settle();
  const grid = tools.parts['[data-m-grid]'];
  const key = { key: 'a', ctrlKey: true, metaKey: false, altKey: false, shiftKey: false, target: grid, preventDefault() {}, stopPropagation() {} };
  for (const fn of grid.listeners.get('keydown')) fn(key);
  assert.equal(tools.manage.selectionCount(), 20);
  assert.equal(tools.body.classes.has('is-selecting'), true);
  assert.equal(tools.hosts.bar.children.length, 1);

  // The nav's Home button
  app.navigateRoute({ name: 'home' });
  assert.deepEqual(app.opened.pop(), ['showHome', { updateHash: true }]);
  assert.equal(tools.body.classes.has('is-selecting'), false, 'the phone tabs come back');
  assert.equal(tools.hosts.bar.children.length, 0, 'the selection bar is gone');
  assert.equal(tools.manage.selectionCount(), 0);

  // 2. A mounted view with unsaved tags in the inspector
  let ctx = null;
  tools.win.OctoManage.registerView('attention', {
    render(c) {
      ctx = c;
      return () => {};
    },
  });
  tools.manage.renderRoute({ name: 'attention' });
  ctx.openInspector({ kind: 'song', ids: ['s1'], count: 1 });
  assert.equal(tools.manage.hasUnsaved(), true);

  // An album card: Keep editing stays on the page and keeps the view
  app.opened.length = 0;
  answer = 'keep';
  app.navigateRoute({ name: 'album', id: 'a1' });
  await settle();
  assert.deepEqual(asked, ['keep'], 'the person is asked first');
  assert.deepEqual(app.opened, [], 'nothing opened');
  assert.equal(ctx.signal.aborted, false, 'the view is still there');

  // Discard goes on to the album, and the view's requests stop
  answer = 'discard';
  app.navigateRoute({ name: 'album', id: 'a1' });
  await settle();
  assert.deepEqual(app.opened, [['showAlbumDetail', 'a1', { updateHash: true }]]);
  assert.equal(ctx.signal.aborted, true, "the view's requests were stopped");
  assert.equal(unsaved, false);
  tools.manage.destroy();
});

test('ctx.navigate opens the exact address through the same path as a click', async () => {
  const tools = libraryTools();
  const app = shell(tools);
  app.navigateRoute({ name: 'attention', kind: 'better-copy' }, { hash: '#/attention/better-copy' });
  assert.deepEqual(app.opened, [
    ['pushHash', '#/attention/better-copy'],
    ['showManaged', { name: 'attention', kind: 'better-copy' }, { updateHash: false }],
  ]);
  const deps = appSrc.slice(appSrc.indexOf('manage = Manage.createManage({'), appSrc.indexOf('loadCapabilities();', appSrc.indexOf('manage = Manage.createManage({')));
  assert.match(deps, /navigate: hash => navigateRoute\(parseRouteHash\(hash\), \{ hash \}\)/);
  assert.match(deps, /openAlbum: id => navigateRoute\(\{ name: 'album', id \}\)/);
  assert.match(deps, /openArtist: id => navigateRoute\(\{ name: 'artist', id \}\)/);
  tools.manage.destroy();
});

test('every page change a person starts goes through navigateRoute; Back asks first too', () => {
  const wiring = appSrc.slice(appSrc.indexOf('// ── Event Wiring'));
  const direct = /\bshow(Home|Albums|Artists|Playlists|PlaylistDetail|AlbumDetail|ArtistDetail|Favorites|Explore|Search|GenreDetail|Managed|Smart)\(([^)]*)\)/g;
  const left = [...wiring.matchAll(direct)].map(m => m[0])
    // Load more adds to the page already open
    .filter(call => call !== 'showAlbums(ui.albumSort, { updateHash: false, append: true })');
  assert.deepEqual(left, [], 'click handlers open pages only through navigateRoute');
  const back = appFunction('navigateBack');
  assert.match(back, /manage\.holdsRoute\(route, window\.location\.href, go\)/);
  assert.doesNotMatch(back, /\bshow[A-Z]\w*\(/);
  const mobileMenu = appSrc.slice(appSrc.indexOf("data-mob-action"), appSrc.indexOf('// ── Star & Rating Mutations'));
  assert.match(mobileMenu, /if \(act === 'artists'\) navigateRoute\(\{ name: 'artists' \}\);/);
  const del = appFunction('openDeletePlaylistModal');
  assert.match(del, /navigateRoute\(\{ name: 'playlists' \}\);/);
});

// The tab and route pieces of app.js over stand-in capabilities
function tabsAndRoutes(tools, caps) {
  const pushed = [];
  const stage = { innerHTML: '' };
  const scope = {
    manage: tools.manage,
    capabilities: { current: () => caps, status: () => 'ready', ready: () => Promise.resolve(caps) },
    root: { OctoManageCore: tools.core },
    MANAGE_ONLY: new Set(['wanted', 'attention', 'trash']),
    ui: { viewNonce: 0, view: '' },
    esc: s => String(s ?? ''),
    pushHash: hash => pushed.push(hash),
    setNavActive: () => {},
    setLoading: () => {},
    $: id => (id === 'main-stage' ? stage : null),
    client: { getSession: () => ({ username: 'sam' }) },
    openRoute: () => {},
  };
  const fns = runApp(['libraryTabs', 'wantedOffered', 'routeHash', 'stateCard', 'showToolsCard', 'dashboardHref', 'adminHref', 'manageTakesRoute'], scope);
  return { ...fns, stage, pushed };
}

test('Songs and Wanted show in Navidrome mode; Needs attention and Trash stay Octo only', () => {
  const tools = libraryTools();
  let mounted = 0;
  tools.win.OctoManage.registerView('wanted', {
    render() {
      mounted += 1;
      return () => {};
    },
  });
  tools.win.OctoManage.registerView('attention', { render: () => () => {} });
  const navidrome = { state: 'ok', octoMode: false, canManage: false, hasWanted: true, isAdmin: false };
  tools.manage.setCapabilities(navidrome);
  const app = tabsAndRoutes(tools, navidrome);
  const tabs = app.libraryTabs('albums');
  assert.match(tabs, /data-lib-view="songs"/, 'the Songs tab is present in Navidrome mode');
  assert.ok(tabs.indexOf('data-lib-view="songs"') < tabs.indexOf('data-lib-view="albums"'), 'Songs leads before Albums');
  assert.match(tabs, /data-lib-view="wanted"/, 'the Wanted tab is there for a signed-in listener');
  assert.doesNotMatch(tabs, /data-lib-view="attention"/);

  assert.equal(app.manageTakesRoute({ name: 'wanted' }), true);
  assert.equal(mounted, 1, '#/wanted mounts the Wanted view');
  assert.deepEqual(app.pushed, ['#/wanted']);

  assert.equal(app.manageTakesRoute({ name: 'songs' }), false, 'Songs falls through to classic showSongs in Navidrome mode');
  assert.equal(app.manageTakesRoute({ name: 'albums' }), false, 'Albums keeps its classic page');

  assert.equal(app.manageTakesRoute({ name: 'attention' }), true);
  assert.match(app.stage.innerHTML, new RegExp(tools.core.WORDS.navidromeLine.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')));
  assert.equal(app.manageTakesRoute({ name: 'trash' }), true);
  assert.match(app.stage.innerHTML, new RegExp(tools.core.WORDS.navidromeLine.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')));

  const octoNoWanted = { state: 'ok', octoMode: true, canManage: true, hasWanted: false, isAdmin: true };
  tools.manage.setCapabilities(octoNoWanted);
  const octo = tabsAndRoutes(tools, octoNoWanted);
  const octoTabs = octo.libraryTabs('songs');
  assert.match(octoTabs, /data-lib-view="songs"/);
  assert.match(octoTabs, /data-lib-view="attention"/);
  assert.doesNotMatch(octoTabs, /data-lib-view="wanted"/);
  assert.equal(octo.manageTakesRoute({ name: 'songs' }), true, 'Songs opens Octo manage list in Octo mode');
  assert.equal(octo.manageTakesRoute({ name: 'wanted' }), true);
  assert.equal(mounted, 1, 'not mounted');
  assert.match(octo.stage.innerHTML, /This part of the library is on its way/);
  tools.manage.destroy();
});

test('classic showSongs paginates 500-song search3 pages, deduplicates IDs, defaults to Recently added DESC, windows rows, and falls back on error', async () => {
  const searchCalls = [];
  let randomCalls = 0;
  let shouldFailSearch = false;
  const page0 = Array.from({ length: 500 }, (_, idx) => ({
    id: `s-${idx}`,
    title: idx === 10 ? 'Paranoid Android' : `Old Track ${idx}`,
    artist: idx === 10 ? 'Radiohead' : 'Archive Artist',
    album: 'Old Album',
    discNumber: 1,
    track: idx + 1,
    duration: 240,
    created: '2025-01-01T00:00:00.000000000Z',
  }));
  const page1 = [
    ...page0.slice(495, 500),
    {
      id: 's-tie-2',
      title: 'Tie Track Two',
      artist: 'Tie Artist',
      album: 'Fresh LP',
      discNumber: 1,
      track: 2,
      duration: 200,
      created: '2026-11-20T12:00:00.123456789Z',
    },
    {
      id: 's-tie-1',
      title: 'Tie Track One',
      artist: 'Tie Artist',
      album: 'Fresh LP',
      discNumber: 1,
      track: 1,
      duration: 200,
      created: '2026-11-20T12:00:00.123456789Z',
    },
    {
      id: 's-newest',
      title: 'Brand New Arrival',
      artist: 'New Artist',
      album: 'Latest Drop',
      discNumber: 1,
      track: 1,
      duration: 180,
      created: '2026-11-22T04:06:25.307227235Z',
    },
    ...Array.from({ length: 112 }, (_, idx) => ({
      id: `s-p2-${idx}`,
      title: `Page Two Track ${idx}`,
      artist: 'Later Artist',
      album: 'Later Album',
      discNumber: 1,
      track: idx + 1,
      duration: 240,
      created: '2025-06-01T00:00:00.000000000Z',
    })),
  ];

  const makeEl = () => {
    const listeners = new Map();
    return {
      innerHTML: '',
      textContent: '',
      value: '',
      hidden: false,
      disabled: false,
      title: '',
      attrs: {},
      setAttribute(k, v) { this.attrs[k] = String(v); },
      addEventListener: (ev, fn) => listeners.set(ev, fn),
      emit: (ev, arg = {}) => listeners.get(ev)?.(arg),
    };
  };

  const playDetailBtn = makeEl();
  const shuffleDetailBtn = makeEl();
  const mainStageEl = makeEl();
  mainStageEl.querySelector = sel => (
    sel === '[data-play-detail]'
      ? playDetailBtn
      : sel === '[data-shuffle-detail]'
        ? shuffleDetailBtn
        : null
  );

  const els = new Map([
    ['main-stage', mainStageEl],
    ['songs-count', makeEl()],
    ['songs-table', makeEl()],
    ['songs-load-more', makeEl()],
    ['songs-filter-input', makeEl()],
    ['songs-sort-dir', makeEl()],
    ['songs-loading-status', makeEl()],
  ]);
  const ui = { viewNonce: 0, view: '', detailSongs: [] };
  const viewCache = {
    home: null,
    songs: null,
    albums: new Map(),
    artists: null,
    playlists: null,
    favorites: null,
    songsInFlight: null,
    homePrewarmTimer: null,
  };
  const App = loadApp();
  const scope = {
    SONGS_PAGE_SIZE: 500,
    SONGS_MAX_CATALOG: 50000,
    SONGS_RENDER_STEP: 150,
    CACHE_TTL: { songs: 180000 },
    AbortController,
    ui,
    viewCache,
    esc: s => String(s ?? ''),
    sortClassicSongs: App.sortClassicSongs,
    fmtCompactDuration: App.fmtCompactDuration,
    manageTakesRoute: () => false,
    pushHash: () => {},
    setNavActive: () => {},
    setLoading: () => {},
    setError: () => {},
    toast: () => {},
    isSubsonicAuthError: () => false,
    libraryTabs: active => `<nav data-active="${active}"></nav>`,
    trackRowHtml: (s, i, opts) => `<div data-id="${s.id}" data-idx="${i}" data-thumb="${opts.showThumb}">${s.title}</div>`,
    stateCard: title => `<div class="state-card">${title}</div>`,
    $: id => els.get(id) || null,
    client: {
      isSignedIn: () => true,
      search3: async (q, opts) => {
        searchCalls.push({ q, opts });
        if (shouldFailSearch) throw new Error('search3 unavailable');
        if (opts.songOffset === 0) return { songs: page0, albums: [], artists: [] };
        if (opts.songOffset === 500) return { songs: page1, albums: [], artists: [] };
        return { songs: [], albums: [], artists: [] };
      },
      getRandomSongs: async n => {
        randomCalls += 1;
        return page0.slice(0, Math.min(n, 3));
      },
    },
  };

  const { showSongs } = runApp(['beginViewLoad', 'loadClassicSongsCatalog', 'showSongs'], scope);
  await showSongs({ updateHash: true });
  assert.ok(searchCalls.length >= 2);
  assert.equal(searchCalls[0].q, '');
  assert.equal(searchCalls[0].opts.songCount, 500);
  assert.equal(searchCalls[0].opts.songOffset, 0);
  assert.ok(searchCalls.some(c => c.opts.songOffset === 500));
  assert.equal(ui.songsSort, 'created');
  assert.equal(ui.songsDir, 'desc');
  assert.equal(ui.detailSongs.length, 615);
  assert.equal(ui.detailSongs[0].id, 's-newest');
  assert.equal(ui.detailSongs[1].id, 's-tie-1');
  assert.equal(ui.detailSongs[2].id, 's-tie-2');
  assert.equal(els.get('songs-sort-dir').hidden, false);
  assert.equal(els.get('songs-sort-dir').title, 'Newest first (click to reverse)');
  assert.match(els.get('songs-sort-dir').innerHTML, /pi-chev-down/);
  assert.match(els.get('songs-count').textContent, /^615 songs · /);
  assert.match(els.get('songs-table').innerHTML, /data-idx="0"/);
  assert.match(els.get('songs-table').innerHTML, /data-idx="149"/);
  assert.doesNotMatch(els.get('songs-table').innerHTML, /data-idx="150"/);
  assert.match(els.get('songs-load-more').innerHTML, /Show more songs \(150 of 615\)/);

  const callsAfterCold = searchCalls.length;
  els.get('songs-load-more').emit('click', { target: { closest: sel => (sel === '#btn-load-more-songs' ? {} : null) } });
  assert.equal(searchCalls.length, callsAfterCold);
  assert.match(els.get('songs-table').innerHTML, /data-idx="299"/);
  assert.doesNotMatch(els.get('songs-table').innerHTML, /data-idx="300"/);
  assert.match(els.get('songs-load-more').innerHTML, /Show more songs \(300 of 615\)/);

  els.get('songs-filter-input').value = 'radiohead';
  els.get('songs-filter-input').emit('input');
  assert.equal(ui.detailSongs.length, 1);
  assert.equal(els.get('songs-count').textContent, '1 of 615 songs · 4m');
  assert.equal(playDetailBtn.disabled, false);
  assert.equal(shuffleDetailBtn.disabled, false);

  els.get('songs-filter-input').value = 'zzzz-no-match';
  els.get('songs-filter-input').emit('input');
  assert.equal(ui.detailSongs.length, 0);
  assert.equal(playDetailBtn.disabled, true);
  assert.equal(shuffleDetailBtn.disabled, true);

  els.get('songs-filter-input').value = '';
  els.get('songs-filter-input').emit('input');
  assert.equal(ui.detailSongs.length, 615);
  assert.equal(playDetailBtn.disabled, false);
  assert.equal(shuffleDetailBtn.disabled, false);

  await showSongs({ updateHash: false });
  assert.equal(searchCalls.length, callsAfterCold);

  shouldFailSearch = true;
  await showSongs({ updateHash: false, forceRefresh: true });
  assert.equal(randomCalls, 1);
  assert.equal(ui.detailSongs.length, 3);
});

test('Try again and a page back from the cache read the profile again', async () => {
  const started = [];
  let reads = 0;
  const ui = { view: 'albums', profilePromise: Promise.resolve(null) };
  const stale = ui.profilePromise;
  const scope = {
    manage: { setCapabilities() {} },
    capabilities: { start: () => { started.push(ui.profilePromise); return Promise.resolve(null); } },
    ui,
    hydrateUserProfile: () => {
      reads += 1;
      return Promise.resolve({ adminRole: true });
    },
    refreshLibraryTabs: () => {},
    showPlaylists: () => {},
  };
  const { loadCapabilities } = runApp(['loadCapabilities'], scope);
  loadCapabilities();
  assert.equal(reads, 0, 'the first load uses the profile enterApp already asked for');
  loadCapabilities(true);
  assert.equal(reads, 1);
  assert.notEqual(started[1], stale, 'a profile that timed out is not reused');
  assert.match(appSrc, /if \(ev\.target\.closest\('\[data-caps-retry\]'\)\) \{\n\s+const route = parseRouteHash\(window\.location\.hash\);\n\s+loadCapabilities\(true\);/);
  assert.match(appSrc, /if \(ev\.persisted && client\.isSignedIn\(\)\) loadCapabilities\(true\);/);
});

test("a smart playlist's page adds Edit rules once the server's answer is in, and Add to playlist leaves smart ones out", () => {
  const detail = appFunction('showPlaylistDetail');
  assert.match(detail, /capabilities\.ready\(\)\.then\(\(\) => \{\n\s+if \(manage !== mine \|\| nonce !== ui\.viewNonce\) return;\n\s+mine\.decoratePlaylistDetail\(/);

  let html = '';
  const scope = {
    ui: { playlists: [{ id: 'p1', name: 'Road trip', songCount: 3 }, { id: 'p2', name: 'Recent loves', songCount: 40, octoSmart: true }] },
    esc: s => String(s ?? ''),
    openModal: (title, body) => { html = body; },
    client: {},
    closeModal: () => {},
    toast: () => {},
  };
  runApp(['openAddToPlaylistModal'], scope).openAddToPlaylistModal('s1');
  assert.match(html, /data-pick-pl="p1"/);
  assert.doesNotMatch(html, /data-pick-pl="p2"/, 'a smart playlist fills itself from its rules');
});

test('inspector fields draw one box each, the Comment box included, and a sheet dims with a real backdrop', () => {
  assert.doesNotMatch(manageCss, /\.m-field input/, 'a descendant rule would box the input inside a multi-value field');
  assert.match(manageCss, /\.m-field > input:not\(\[type="checkbox"\]\),\n\.m-field > select,\n\.m-field > textarea,/);
  assert.match(manageCss, /\.m-field > textarea \{[^}]*min-height:\s*84px[^}]*resize:\s*vertical/);
  assert.match(manageCss, /\.m-tokens input \{[^}]*background:\s*transparent[^}]*box-shadow:\s*none/);
  assert.match(manageCss, /\.m-inspector-host\.is-sheet-open \{[^}]*position:\s*fixed[^}]*inset:\s*0[^}]*z-index:\s*var\(--z-drawer\)[^}]*background:/);
  assert.doesNotMatch(manageCss, /100vmax/, 'no painted dim that clicks pass through');
});

test('the toast cap keeps two and never pushes out a running change', () => {
  assert.match(appSrc, /host\.children\.length >= 2/);
  assert.match(appSrc, /while \(host\.children\.length >= 2 && host\.querySelector\('\.toast:not\(\[data-pinned\]\)'\)\)/);
  assert.match(read('manage.js'), /el\.dataset\.pinned = 'true';/);
});

test('Escape closes the top layer first and the library tools last', () => {
  const block = appSrc.slice(appSrc.indexOf("if (ev.key === 'Escape') {"), appSrc.indexOf('if (typing) return;'));
  const order = ["$('account-menu').hidden", "$('modal-backdrop').hidden", "$('immersive-view').hidden", "$('queue-drawer-backdrop').hidden", 'manage.handleEscape(ev)']
    .map(s => block.indexOf(s));
  assert.ok(order.every(i => i >= 0), JSON.stringify(order));
  assert.deepEqual(order, [...order].sort((a, b) => a - b));
  const keys = appSrc.slice(appSrc.indexOf('if (typing) return;'), appSrc.indexOf('if (ev.ctrlKey || ev.metaKey || ev.altKey) return;'));
  assert.ok(keys.indexOf('manage.handleUndoKey(ev)') < keys.indexOf('runUndo()'));
  assert.match(keys, /manage\.ownsKeys\(ev\.target\)/);
});

test('opening modal, immersive player, or queue drawer auto-closes open manage popover and card check has 44px hit box', () => {
  for (const name of ['openModal', 'toggleQueueDrawer', 'setImmersiveOpen']) {
    const fnSrc = appFunction(name);
    assert.match(fnSrc, /manage\?\.closePop\)\s*manage\.closePop\(\)/, `${name} closes open popover`);
  }
  const toastSrc = appFunction('toast');
  assert.match(toastSrc, /pointerenter/);
  assert.match(toastSrc, /focusin/);
  assert.match(toastSrc, /graceMs = 3000/);
  assert.match(manageCss, /\.m-card-art \.m-check::before\s*\{[^}]*width:\s*44px[^}]*height:\s*44px/);
  assert.match(manageCss, /\.m-c-check\[data-m-check\]\s*\{\s*cursor:\s*pointer;\s*\}/);
});

test('paused Undo toast still runs after 10s expiry while Ctrl+Z keeps the expiry check', () => {
  let restored = 0;
  const toasts = [];
  const scope = {
    ui: { lastUndo: { label: 'cleared queue', restore: () => { restored += 1; }, expiresAt: Date.now() - 5000 } },
    toast: msg => toasts.push(msg),
  };
  const { runUndo } = runApp(['runUndo'], scope);
  assert.equal(runUndo(), false);
  assert.equal(restored, 0);
  assert.equal(runUndo({ ignoreExpiry: true }), true);
  assert.equal(restored, 1);
  assert.deepEqual(toasts, ['Restored cleared queue.']);
  const matches = appSrc.match(/onAction:\s*\(\)\s*=>\s*runUndo\(\{\s*ignoreExpiry:\s*true\s*\}\)/g) || [];
  assert.equal(matches.length, 3);
});

test('phone selection bar wraps cleanly when .m-bar-all or non-empty status is present', () => {
  assert.match(manageCss, /\.slab\s*>\s*\.m-bar:has\([^)]*\.m-bar-status:not\(:empty\)[^)]*\.m-bar-all[^)]*\)\s*\{[^}]*flex-wrap:\s*wrap/);
  assert.match(manageCss, /\.slab\s*>\s*\.m-bar\s+\.m-bar-all\s*\{[^}]*flex-basis:\s*100%/);
});

test('inspector .m-field > select preserves custom chevron and shrinks inside half-columns', () => {
  const blocks = [...manageCss.matchAll(/([^{}]*\.m-field\s*>\s*select[^{}]*)\{([^}]*)\}/g)];
  assert.ok(blocks.length >= 1);
  for (const [, , body] of blocks) {
    assert.doesNotMatch(body, /(?:^|[;\s])background\s*:/);
  }
  assert.ok(blocks.some(([, , body]) => /min-width:\s*0\b/.test(body)));
  assert.ok(blocks.some(([, , body]) => /padding:\s*0\s+32px\s+0\s+12px/.test(body)));
});

test('external-server Move to Octo upgrade promo wires home and library slots, dismissal key, deep link, and all themes', () => {
  assert.match(appSrc, /octo-upgrade-slot/);
  assert.match(appSrc, /octo\.player\.dismissMoveToOcto/);
  assert.match(appSrc, /\/admin#migration/);
  assert.doesNotMatch(appSrc, /\/admin#subsonic\/move-to-octo-hub/);
  assert.match(appFunction('showHome'), /id="octo-upgrade-slot" data-upgrade-variant="home"/);
  assert.match(appFunction('showSongs'), /id="octo-upgrade-slot" data-upgrade-variant="compact"/);
  assert.match(appFunction('showAlbums'), /id="octo-upgrade-slot" data-upgrade-variant="compact"/);
  assert.match(appFunction('showArtists'), /id="octo-upgrade-slot" data-upgrade-variant="compact"/);
  assert.match(appFunction('manageTakesRoute'), /\/admin#migration/);

  assert.match(playerCss, /\.octo-upgrade-card\s*\{/);
  assert.match(playerCss, /\.octo-upgrade-strip\s*\{/);
  assert.match(playerCss, /html\[data-theme="oled"\]\s+\.octo-upgrade-card\s*\{/);
  assert.match(playerCss, /html\[data-theme="oled"\]\s+\.octo-upgrade-strip\s*\{/);
  assert.match(playerCss, /html\[data-theme="daylight"\]\s+\.octo-upgrade-card\s*\{/);
  assert.match(playerCss, /html\[data-theme="daylight"\]\s+\.octo-upgrade-strip\s*\{/);

  const store = new Map();
  const slot = { innerHTML: '', hidden: true, dataset: { upgradeVariant: 'home' } };
  let caps = { state: 'ok', octoMode: false };
  const ui = { userProfile: { adminRole: true } };
  const scope = {
    PLAYER_UPGRADE_DISMISS_KEY: 'octo.player.dismissMoveToOcto',
    window: {
      localStorage: {
        getItem: k => (store.has(k) ? store.get(k) : null),
        setItem: (k, v) => store.set(k, String(v)),
      },
    },
    capabilities: { current: () => caps },
    ui,
    $: id => (id === 'octo-upgrade-slot' ? slot : null),
  };
  const { syncUpgradePromo } = runApp(['esc', 'dashboardHref', 'adminHref', 'isPlayerUpgradeDismissed', 'shouldShowUpgradePromo', 'renderUpgradePromoMarkup', 'syncUpgradePromo'], scope);

  syncUpgradePromo();
  assert.equal(slot.hidden, false);
  assert.match(slot.innerHTML, /Unlock full library control in Octo/);
  assert.match(slot.innerHTML, /\/admin#migration/);

  slot.dataset.upgradeVariant = 'compact';
  syncUpgradePromo();
  assert.equal(slot.hidden, false);
  assert.match(slot.innerHTML, /octo-upgrade-strip/);

  caps = { state: 'ok', octoMode: true };
  syncUpgradePromo();
  assert.equal(slot.hidden, true);
  assert.equal(slot.innerHTML, '');

  caps = { state: 'ok', octoMode: false };
  ui.userProfile = { adminRole: false };
  syncUpgradePromo();
  assert.equal(slot.hidden, true);

  ui.userProfile = { adminRole: true };
  store.set('octo.player.dismissMoveToOcto', '1');
  syncUpgradePromo();
  assert.equal(slot.hidden, true);
});

test('openOverlay and closeOverlay hide immediately under reduced motion and cancel pending closes on reopen', () => {
  const makeOverlay = id => {
    const el = fakeEl('div');
    el.id = id;
    el.hidden = true;
    el.offsetWidth = 100;
    return el;
  };
  let motion = 'reduced';
  const ui = { overlayTimers: new Map() };
  const scope = {
    ui,
    doc: { documentElement: { dataset: { get motion() { return motion; } } } },
    window: { matchMedia: () => ({ matches: false }) },
    setTimeout,
    clearTimeout,
  };
  const { openOverlay, closeOverlay } = runApp(
    ['prefersReducedMotion', 'clearOverlayTimer', 'openOverlay', 'closeOverlay'],
    scope,
  );

  const el = makeOverlay('immersive-view');
  let doneCount = 0;
  openOverlay(el);
  assert.equal(el.hidden, false);
  assert.equal(el.classList.contains('is-open'), true);
  closeOverlay(el, 220, () => { doneCount += 1; });
  assert.equal(el.hidden, true);
  assert.equal(el.classList.contains('is-closing'), false);
  assert.equal(doneCount, 1);

  motion = 'full';
  openOverlay(el);
  assert.equal(el.hidden, false);
  assert.equal(el.classList.contains('is-open'), true);
  closeOverlay(el, 220, () => { doneCount += 1; });
  assert.equal(el.hidden, false);
  assert.equal(el.classList.contains('is-closing'), true);
  openOverlay(el);
  assert.equal(el.classList.contains('is-closing'), false);
  assert.equal(el.classList.contains('is-open'), true);
  assert.equal(ui.overlayTimers.size, 0);
  assert.equal(doneCount, 1);
});

test('classic Songs controls sort, filter via filter menu with keyboard nav and Escape self-clear, clear filters, and shuffle library', async () => {
  const randomPlayed = [];
  const sampleSongs = [
    { id: 's1', title: 'Zebra', artist: 'Artist B', album: 'Album 2', genre: 'Rock', year: 2022, duration: 200, playCount: 4, starred: '2025-01-01T00:00:00Z' },
    { id: 's2', title: 'Alpha', artist: 'Artist A', album: 'Album 1', genre: 'Jazz', year: 1996, duration: 300, playCount: 25 },
    { id: 's3', title: 'Middle', artist: 'Artist C', album: 'Album 3', genre: 'Rock', year: 2024, duration: 100, playCount: 12, starred: '2025-02-01T00:00:00Z' },
  ];
  const makeEl = () => {
    const listeners = new Map();
    return {
      innerHTML: '',
      textContent: '',
      value: '',
      hidden: false,
      disabled: false,
      attrs: {},
      style: {},
      focused: false,
      focus() { this.focused = true; doc.activeElement = this; },
      setAttribute(k, v) { this.attrs[k] = String(v); },
      getAttribute(k) { return this.attrs[k] ?? null; },
      getBoundingClientRect: () => ({ left: 40, top: 180, right: 140, bottom: 212, width: 100, height: 32 }),
      contains(node) { return node === this; },
      addEventListener(ev, fn) { listeners.set(ev, fn); },
      removeEventListener(ev, fn) { if (listeners.get(ev) === fn) listeners.delete(ev); },
      emit(ev, arg = {}) { return listeners.get(ev)?.(arg); },
    };
  };
  let mountedMenu = null;
  const docListeners = new Map();
  const winListeners = new Map();
  const parseMenuRows = html => {
    const rows = [];
    const re = /<button[^>]*class="filter-menu-row"([^>]*)>([\s\S]*?)<\/button>/g;
    let m;
    while ((m = re.exec(html)) !== null) {
      const attrsStr = m[1];
      const dataset = {};
      const pageM = attrsStr.match(/data-fm-page="([^"]*)"/);
      if (pageM) dataset.fmPage = pageM[1];
      const keyM = attrsStr.match(/data-fm-key="([^"]*)"/);
      if (keyM) dataset.fmKey = keyM[1];
      const valM = attrsStr.match(/data-fm-val="([^"]*)"/);
      if (valM) dataset.fmVal = valM[1];
      const row = {
        dataset,
        disabled: /\bdisabled\b/.test(attrsStr),
        text: m[2].replace(/<[^>]+>/g, ''),
        closest: sel => (sel === '.filter-menu-row' ? row : null),
        focus() { doc.activeElement = row; },
      };
      rows.push(row);
    }
    return rows;
  };
  const doc = {
    activeElement: null,
    body: {
      appendChild(node) {
        node.parentNode = this;
        node.isConnected = true;
        mountedMenu = node;
        els.set(node.id, node);
      },
    },
    createElement() {
      const listeners = new Map();
      let html = '';
      let rows = [];
      const el = {
        id: '',
        className: '',
        attrs: {},
        style: {},
        offsetWidth: 236,
        offsetHeight: 300,
        scrollHeight: 300,
        parentNode: null,
        isConnected: false,
        set innerHTML(v) {
          html = String(v || '');
          rows = parseMenuRows(html);
        },
        get innerHTML() { return html; },
        setAttribute(k, v) { this.attrs[k] = String(v); },
        querySelector(sel) {
          if (sel === '.filter-menu-row:not(:disabled)') return rows.find(r => !r.disabled) || null;
          const pm = sel.match(/\[data-fm-page="([^"]+)"\]/);
          if (pm) return rows.find(r => !r.disabled && r.dataset.fmPage === pm[1]) || null;
          return null;
        },
        querySelectorAll(sel) {
          if (sel === '.filter-menu-row:not(:disabled)') return rows.filter(r => !r.disabled);
          return rows;
        },
        contains(node) { return node === el || rows.includes(node); },
        addEventListener(ev, fn) { listeners.set(ev, fn); },
        emit(ev, arg = {}) { return listeners.get(ev)?.(arg); },
        remove() {
          this.parentNode = null;
          this.isConnected = false;
          if (mountedMenu === el) mountedMenu = null;
          els.delete(this.id);
        },
      };
      return el;
    },
    addEventListener(ev, fn) {
      if (!docListeners.has(ev)) docListeners.set(ev, new Set());
      docListeners.get(ev).add(fn);
    },
    removeEventListener(ev, fn) { docListeners.get(ev)?.delete(fn); },
  };
  const win = {
    innerWidth: 1200,
    innerHeight: 500,
    addEventListener(ev, fn) {
      if (!winListeners.has(ev)) winListeners.set(ev, new Set());
      winListeners.get(ev).add(fn);
    },
    removeEventListener(ev, fn) { winListeners.get(ev)?.delete(fn); },
  };
  const els = new Map([
    ['main-stage', makeEl()],
    ['songs-count', makeEl()],
    ['songs-table', makeEl()],
    ['songs-load-more', makeEl()],
    ['songs-filter-input', makeEl()],
    ['songs-filter-pills', makeEl()],
    ['songs-add-filter', makeEl()],
    ['songs-sort-select', makeEl()],
    ['songs-sort-dir', makeEl()],
    ['songs-clear-filters', makeEl()],
    ['songs-col-head', makeEl()],
    ['btn-shuffle-library', makeEl()],
  ]);
  const ui = { viewNonce: 0, view: '', detailSongs: [], songsSort: 'default', songsDir: 'asc', closeSongsFilterMenu: null };
  const App = loadApp();
  const scope = {
    SONGS_PAGE_SIZE: 200,
    ui,
    doc,
    window: win,
    esc: s => String(s ?? ''),
    sortClassicSongs: App.sortClassicSongs,
    fmtCompactDuration: App.fmtCompactDuration,
    applySongFilterRules: App.applySongFilterRules,
    describeSongFilterRules: App.describeSongFilterRules,
    extractSongFilterFacets: App.extractSongFilterFacets,
    manageTakesRoute: () => false,
    pushHash: () => {},
    setNavActive: () => {},
    setLoading: () => {},
    setError: () => {},
    toast: () => {},
    playTracksWithUndo: (tracks, idx) => { randomPlayed.push({ count: tracks.length, idx }); return true; },
    isSubsonicAuthError: () => false,
    libraryTabs: active => `<nav data-active="${active}"></nav>`,
    trackRowHtml: (s, i, opts) => `<div data-id="${s.id}" data-cols="${opts.showColumns}">${s.title}</div>`,
    stateCard: title => `<div class="state-card">${title}</div>`,
    $: id => els.get(id) || null,
    client: {
      search3: async () => ({ songs: sampleSongs, albums: [], artists: [] }),
      getRandomSongs: async n => sampleSongs.slice(0, Math.min(n, sampleSongs.length)),
    },
  };

  const { showSongs } = runApp(['loadClassicSongsCatalog', 'showSongs'], scope);
  await showSongs({ updateHash: false });
  assert.deepEqual(plain(ui.detailSongs.map(s => s.id)), ['s1', 's2', 's3']);
  assert.equal(els.get('songs-count').textContent, '3 songs · 10m');
  assert.equal(els.get('songs-sort-dir').hidden, true);

  els.get('songs-sort-select').value = 'title';
  els.get('songs-sort-select').emit('change');
  assert.deepEqual(plain(ui.detailSongs.map(s => s.id)), ['s2', 's3', 's1']);
  assert.equal(els.get('songs-sort-dir').hidden, false);

  els.get('songs-sort-dir').emit('click');
  assert.deepEqual(plain(ui.detailSongs.map(s => s.id)), ['s1', 's3', 's2']);

  els.get('songs-col-head').emit('click', { target: { closest: () => ({ dataset: { songsCol: 'default' } }) } });
  assert.equal(ui.songsSort, 'created');
  assert.equal(ui.songsDir, 'desc');

  els.get('songs-col-head').emit('click', { target: { closest: () => ({ dataset: { songsCol: 'playCount' } }) } });
  assert.deepEqual(plain(ui.detailSongs.map(s => s.id)), ['s2', 's3', 's1']);

  els.get('songs-add-filter').emit('click', { stopPropagation() {} });
  assert.ok(mountedMenu);
  assert.equal(els.get('songs-add-filter').attrs['aria-expanded'], 'true');
  assert.equal(typeof ui.closeSongsFilterMenu, 'function');
  assert.match(mountedMenu.style.maxHeight, /^\d+px$/);
  assert.ok(parseInt(mountedMenu.style.maxHeight, 10) <= 500 - 212);

  const mainRows = mountedMenu.querySelectorAll('.filter-menu-row:not(:disabled)');
  assert.equal(doc.activeElement, mainRows[0]);
  let prevented = 0;
  let stopped = 0;
  const keyEv = key => ({
    key,
    target: doc.activeElement,
    preventDefault() { prevented += 1; },
    stopPropagation() { stopped += 1; },
  });
  mountedMenu.emit('keydown', keyEv('ArrowDown'));
  assert.equal(doc.activeElement, mainRows[1]);
  mountedMenu.emit('keydown', keyEv('ArrowUp'));
  assert.equal(doc.activeElement, mainRows[0]);
  mountedMenu.emit('keydown', keyEv('End'));
  assert.equal(doc.activeElement, mainRows[mainRows.length - 1]);
  mountedMenu.emit('keydown', keyEv('ArrowUp'));
  assert.equal(doc.activeElement.dataset.fmPage, 'genre');
  mountedMenu.emit('keydown', keyEv('ArrowRight'));
  assert.match(mountedMenu.innerHTML, /Jazz/);
  assert.match(mountedMenu.innerHTML, /Rock/);
  mountedMenu.emit('keydown', keyEv('ArrowLeft'));
  assert.equal(doc.activeElement.dataset.fmPage, 'genre');
  assert.ok(prevented >= 6 && stopped >= 6);

  ui.closeSongsFilterMenu();
  assert.equal(ui.closeSongsFilterMenu, null);
  assert.equal(mountedMenu, null);
  assert.equal(els.get('songs-add-filter').attrs['aria-expanded'], 'false');
  assert.equal(docListeners.get('click')?.size || 0, 0);
  assert.equal(winListeners.get('resize')?.size || 0, 0);

  els.get('songs-add-filter').emit('click', { stopPropagation() {} });
  const favRow = mountedMenu.querySelectorAll('.filter-menu-row:not(:disabled)').find(r => r.dataset.fmKey === 'favorites');
  mountedMenu.emit('click', { target: favRow, stopPropagation() {} });
  assert.deepEqual(plain(ui.detailSongs.map(s => s.id)), ['s3', 's1']);
  assert.equal(els.get('songs-clear-filters').hidden, false);
  assert.equal(els.get('songs-count').textContent, '2 of 3 songs · 5m');
  assert.match(els.get('songs-filter-pills').innerHTML, /Favorites/);

  els.get('songs-add-filter').emit('click', { stopPropagation() {} });
  const genreRow = mountedMenu.querySelectorAll('.filter-menu-row:not(:disabled)').find(r => r.dataset.fmPage === 'genre');
  mountedMenu.emit('click', { target: genreRow, stopPropagation() {} });
  const jazzRow = mountedMenu.querySelectorAll('.filter-menu-row:not(:disabled)').find(r => r.dataset.fmVal === 'Jazz');
  mountedMenu.emit('click', { target: jazzRow, stopPropagation() {} });
  assert.equal(ui.detailSongs.length, 0);

  els.get('songs-clear-filters').emit('click');
  assert.equal(ui.detailSongs.length, 3);
  assert.equal(els.get('songs-clear-filters').hidden, true);

  await els.get('btn-shuffle-library').emit('click');
  assert.deepEqual(randomPlayed, [{ count: 3, idx: 0 }]);
});

test('classic Artists and Albums support sorting and live inline filtering without refetching', async () => {
  const makeEl = () => {
    const listeners = new Map();
    return {
      innerHTML: '',
      textContent: '',
      value: '',
      hidden: false,
      addEventListener(ev, fn) { listeners.set(ev, fn); },
      emit(ev, arg = {}) { return listeners.get(ev)?.(arg); },
    };
  };
  const App = loadApp();

  const artistEls = new Map([
    ['main-stage', makeEl()],
    ['artists-sort-bar', makeEl()],
    ['artists-sort-select', makeEl()],
    ['artists-filter-input', makeEl()],
    ['artists-count', makeEl()],
    ['artists-grid-host', makeEl()],
  ]);
  const artistUi = { viewNonce: 0, view: '', artistSort: 'az' };
  const artistScope = {
    ui: artistUi,
    esc: s => String(s ?? ''),
    sortClassicArtists: App.sortClassicArtists,
    manageTakesRoute: () => false,
    pushHash: () => {},
    setNavActive: () => {},
    setLoading: () => {},
    setError: () => {},
    libraryTabs: active => `<nav data-active="${active}"></nav>`,
    artistCardHtml: a => `<article data-artist="${a.id}">${a.name}</article>`,
    stateCard: title => `<div class="state-card">${title}</div>`,
    $: id => artistEls.get(id) || null,
    client: {
      getArtists: async () => [
        { id: 'ar1', name: 'Radiohead', albumCount: 9, starred: '2025-01-01T00:00:00Z' },
        { id: 'ar2', name: 'Boards of Canada', albumCount: 4 },
        { id: 'ar3', name: 'Aphex Twin', albumCount: 12 },
      ],
    },
  };
  const { showArtists } = runApp(['showArtists'], artistScope);
  await showArtists({ updateHash: false });
  assert.equal(artistEls.get('artists-count').textContent, '3 artists');
  assert.ok(artistEls.get('artists-grid-host').innerHTML.indexOf('Aphex Twin') < artistEls.get('artists-grid-host').innerHTML.indexOf('Radiohead'));

  artistEls.get('artists-sort-select').value = 'albums';
  artistEls.get('artists-sort-select').emit('change');
  assert.ok(artistEls.get('artists-grid-host').innerHTML.indexOf('Aphex Twin') < artistEls.get('artists-grid-host').innerHTML.indexOf('Radiohead'));

  artistEls.get('artists-filter-input').value = 'canada';
  artistEls.get('artists-filter-input').emit('input');
  assert.equal(artistEls.get('artists-count').textContent, '1 of 3 artists');
  assert.match(artistEls.get('artists-grid-host').innerHTML, /Boards of Canada/);

  const albumEls = new Map([
    ['main-stage', makeEl()],
    ['albums-filter-input', makeEl()],
    ['albums-count', makeEl()],
    ['albums-grid-host', makeEl()],
  ]);
  let albumFetches = 0;
  const albumUi = { viewNonce: 0, view: '', albumSort: 'newest', albumOffset: 0, albumsLoaded: [], albumsFilter: '' };
  const albumScope = {
    ALBUMS_PAGE_SIZE: 60,
    ui: albumUi,
    esc: s => String(s ?? ''),
    manageTakesRoute: () => false,
    pushHash: () => {},
    setNavActive: () => {},
    setLoading: () => {},
    setError: () => {},
    libraryTabs: active => `<nav data-active="${active}"></nav>`,
    albumCardHtml: a => `<article data-album="${a.id}">${a.name}</article>`,
    stateCard: title => `<div class="state-card">${title}</div>`,
    $: id => albumEls.get(id) || null,
    client: {
      getAlbumList2: async () => {
        albumFetches += 1;
        return [
          { id: 'al1', name: 'OK Computer', artist: 'Radiohead', genre: 'Alternative', year: 1997 },
          { id: 'al2', name: 'Kind of Blue', artist: 'Miles Davis', genre: 'Jazz', year: 1959 },
        ];
      },
    },
  };
  const { showAlbums } = runApp(['showAlbums'], albumScope);
  await showAlbums('alphabeticalByArtist', { updateHash: false });
  assert.equal(albumFetches, 1);
  assert.match(albumEls.get('main-stage').innerHTML, /alphabeticalByArtist/);
  assert.equal(albumEls.get('albums-count').textContent, '2 albums');

  albumEls.get('albums-filter-input').value = 'miles';
  albumEls.get('albums-filter-input').emit('input');
  assert.equal(albumFetches, 1);
  assert.equal(albumEls.get('albums-count').textContent, '1 of 2 albums');
  assert.match(albumEls.get('albums-grid-host').innerHTML, /Kind of Blue/);
});

test('SWR view cache serves Home immediately across Home -> Settings -> Home, revalidates after TTL, shares in-flight songs walk, and clears on signOutUser', async () => {
  let albumCalls = 0;
  let loadingCalls = 0;
  let animateCalls = 0;
  let newestVersion = 1;
  const stage = { innerHTML: '' };
  const ui = { viewNonce: 0, view: '', userProfile: null, profilePromise: null, viewAbort: null, songsObserver: null };
  const viewCache = {
    home: null,
    songs: null,
    albums: new Map([['newest', { items: [{ id: 'al-1' }], hasMore: false, ts: Date.now() }]]),
    artists: { items: [{ id: 'ar-1' }], ts: Date.now() },
    playlists: { items: [{ id: 'pl-1' }], ts: Date.now() },
    favorites: { data: { songs: [], albums: [], artists: [] }, ts: Date.now() },
    songsInFlight: null,
    homePrewarmTimer: null,
  };

  let signedIn = true;
  let releasePage0;
  const searchCalls = [];
  const scope = {
    SONGS_PAGE_SIZE: 500,
    SONGS_MAX_CATALOG: 50000,
    CACHE_TTL: { home: 45000, songs: 180000, albums: 60000, artists: 120000, playlists: 60000, favorites: 60000 },
    AbortController,
    setTimeout,
    clearTimeout,
    ui,
    viewCache,
    manage: null,
    capabilities: { reset() {}, current: () => ({ state: 'ok', octoMode: true }) },
    lastLiveSig: '',
    liveChannel: null,
    faviconState: { lastUrl: null, seq: 0 },
    doc: {},
    window: { localStorage: null },
    esc: s => String(s ?? ''),
    greetingForHour: () => 'Good afternoon',
    artImgTag: id => `<img data-art="${id}" />`,
    albumCardHtml: a => `<article data-album="${a.id}">${a.name}</article>`,
    stateCard: title => `<div class="state-card">${title}</div>`,
    pushHash: () => {},
    setNavActive: () => {},
    setLoading: () => { loadingCalls += 1; },
    setError: () => {},
    syncUpgradePromo: () => {},
    animateStage: () => { animateCalls += 1; },
    publishLiveState: () => {},
    updateDynamicFavicon: () => {},
    syncBufferingVisual: () => {},
    isSubsonicAuthError: () => false,
    showAuthScreen: () => {},
    engine: { clearQueue() {} },
    $: id => (id === 'main-stage' ? stage : null),
    client: {
      isSignedIn: () => signedIn,
      getSession: () => ({ username: 'brandon' }),
      signOut: () => { signedIn = false; },
      getAlbumList2: async type => {
        albumCalls += 1;
        if (type === 'newest') return [{ id: `new-${newestVersion}`, name: `Newest ${newestVersion}`, artist: 'Artist' }];
        return [];
      },
      search3: async (q, opts) => {
        searchCalls.push(opts);
        if (opts.songOffset === 0) {
          await new Promise(resolve => { releasePage0 = resolve; });
          return { songs: [{ id: 's-1', title: 'One' }], albums: [], artists: [] };
        }
        return { songs: [], albums: [], artists: [] };
      },
      getRandomSongs: async () => [],
    },
  };

  const { beginViewLoad, clearViewCache, loadClassicSongsCatalog, showHome, signOutUser } = runApp(
    ['beginViewLoad', 'clearViewCache', 'loadClassicSongsCatalog', 'showHome', 'signOutUser'],
    scope,
  );

  await showHome({ updateHash: false });
  assert.equal(albumCalls, 3);
  assert.equal(loadingCalls, 1);
  assert.equal(animateCalls, 1);
  assert.ok(viewCache.home);
  assert.match(stage.innerHTML, /Newest 1/);

  const homeSignal = ui.viewAbort.signal;
  beginViewLoad();
  assert.equal(homeSignal.aborted, true);
  ui.view = 'settings';

  await showHome({ updateHash: false });
  assert.equal(albumCalls, 3);
  assert.equal(loadingCalls, 1);
  assert.equal(animateCalls, 2);
  assert.match(stage.innerHTML, /Newest 1/);

  viewCache.home.ts = Date.now() - 60000;
  newestVersion = 2;
  await showHome({ updateHash: false });
  assert.equal(loadingCalls, 1);
  assert.equal(animateCalls, 3);
  await settle();
  assert.equal(albumCalls, 6);
  assert.equal(animateCalls, 3);
  assert.match(stage.innerHTML, /Newest 2/);

  const bgWalk = loadClassicSongsCatalog({ concurrency: 1 });
  const fgCtl = new AbortController();
  const fgWalk = loadClassicSongsCatalog({ concurrency: 2, signal: fgCtl.signal });
  assert.equal(searchCalls.length, 1);
  releasePage0();
  const [bgRes, fgRes] = await Promise.all([bgWalk, fgWalk]);
  assert.equal(bgRes.songs.length, 1);
  assert.equal(fgRes.songs.length, 1);
  assert.equal(searchCalls.length, 1);
  assert.ok(viewCache.songs);

  signOutUser();
  assert.equal(viewCache.home, null);
  assert.equal(viewCache.songs, null);
  assert.equal(viewCache.albums.size, 0);
  assert.equal(viewCache.artists, null);
  assert.equal(viewCache.playlists, null);
  assert.equal(viewCache.favorites, null);
  assert.equal(signedIn, false);
});

test('closeOverlay finishes on animationend, syncSlidingThumb tracks active nav item, and topbar admin button respects adminRole and signOut', async () => {
  const listeners = new Map();
  const overlay = fakeEl('div');
  overlay.id = 'immersive-view';
  overlay.hidden = false;
  overlay.offsetWidth = 100;
  overlay.addEventListener = (type, fn) => {
    if (!listeners.has(type)) listeners.set(type, new Set());
    listeners.get(type).add(fn);
  };
  overlay.removeEventListener = (type, fn) => {
    listeners.get(type)?.delete(fn);
  };
  const emitOverlay = (type, target) => {
    for (const fn of [...(listeners.get(type) || [])]) fn({ target });
  };

  let motion = 'full';
  const ui = { overlayTimers: new Map(), userProfile: null, profilePromise: null };
  const adminLink = { hidden: false };
  const topbarAdmin = { hidden: true };
  const roleEl = { textContent: '' };
  const immShare = { hidden: false };
  const els = new Map([
    ['sidebar-admin-link', adminLink],
    ['btn-topbar-admin', topbarAdmin],
    ['sidebar-role', roleEl],
    ['imm-share', immShare],
  ]);
  let profileReply = { adminRole: true, shareRole: true };
  const scope = {
    ui,
    doc: { documentElement: { dataset: { get motion() { return motion; } } } },
    window: { matchMedia: () => ({ matches: false }), localStorage: null },
    setTimeout,
    clearTimeout,
    $: id => els.get(id) || null,
    prefs: { setActiveUser() {} },
    manage: null,
    capabilities: { reset() {} },
    lastLiveSig: '',
    liveChannel: null,
    faviconState: { lastUrl: null, seq: 0 },
    publishLiveState: () => {},
    updateDynamicFavicon: () => {},
    syncBufferingVisual: () => {},
    syncUpgradePromo: () => {},
    showAuthScreen: () => {},
    engine: { clearQueue() {} },
    client: {
      getSession: () => ({ username: 'brandon' }),
      getUser: async () => profileReply,
      signOut: () => {},
    },
  };
  const { closeOverlay, syncSlidingThumb, hydrateUserProfile, signOutUser } = runApp(
    ['prefersReducedMotion', 'clearOverlayTimer', 'closeOverlay', 'syncSlidingThumb', 'dashboardHref', 'adminHref', 'readDashboardPort', 'applyExtensions', 'hydrateUserProfile', 'signOutUser'],
    scope,
  );

  let closed = 0;
  closeOverlay(overlay, 230, () => { closed += 1; });
  assert.equal(overlay.classList.contains('is-closing'), true);
  assert.equal(listeners.get('animationend')?.size, 1);
  assert.equal(listeners.get('transitionend')?.size, 1);
  emitOverlay('animationend', {});
  assert.equal(closed, 0);
  assert.equal(overlay.hidden, false);
  emitOverlay('animationend', overlay);
  assert.equal(closed, 1);
  assert.equal(overlay.hidden, true);
  assert.equal(overlay.classList.contains('is-closing'), false);
  assert.equal(listeners.get('animationend')?.size, 0);
  assert.equal(listeners.get('transitionend')?.size, 0);

  let activeItem = { offsetLeft: 96, offsetWidth: 84 };
  const nav = fakeEl('nav');
  nav.querySelector = () => activeItem;
  const thumb = fakeEl('span');
  thumb.offsetWidth = 84;

  syncSlidingThumb(nav, thumb, '.nav-item.active', false);
  assert.equal(nav.classList.contains('has-thumb'), true);
  assert.equal(thumb.style.opacity, '1');
  assert.equal(thumb.style.width, '84px');
  assert.equal(thumb.style.transform, 'translateX(96px)');

  activeItem = { offsetLeft: 184, offsetWidth: 102 };
  syncSlidingThumb(nav, thumb, '.nav-item.active', false);
  assert.equal(thumb.style.width, '102px');
  assert.equal(thumb.style.transform, 'translateX(184px)');

  activeItem = null;
  syncSlidingThumb(nav, thumb, '.nav-item.active', false);
  assert.equal(thumb.style.opacity, '0');

  motion = 'reduced';
  activeItem = { offsetLeft: 5, offsetWidth: 80 };
  syncSlidingThumb(nav, thumb, '.nav-item.active', false);
  assert.equal(nav.classList.contains('has-thumb'), false);
  assert.equal(thumb.style.opacity, '0');

  await hydrateUserProfile();
  assert.equal(adminLink.hidden, false);
  assert.equal(topbarAdmin.hidden, false);

  profileReply = { adminRole: false, shareRole: false };
  await hydrateUserProfile();
  assert.equal(adminLink.hidden, true);
  assert.equal(topbarAdmin.hidden, true);

  profileReply = { adminRole: true, shareRole: true };
  await hydrateUserProfile();
  assert.equal(topbarAdmin.hidden, false);
  signOutUser();
  assert.equal(topbarAdmin.hidden, true);
});

test('loadClassicSongsCatalog propagates out-of-order page 2 HTTP 500 error instead of AbortError', async () => {
  const page0 = Array.from({ length: 500 }, (_, i) => ({ id: `p0-${i}`, title: `Track ${i}` }));
  const viewCache = { songs: null, songsInFlight: null };
  const scope = {
    SONGS_PAGE_SIZE: 500,
    SONGS_MAX_CATALOG: 50000,
    AbortController,
    viewCache,
    isSubsonicAuthError: () => false,
    client: {
      isSignedIn: () => true,
      search3: (q, opts) => {
        if (opts.songOffset === 0) return Promise.resolve({ songs: page0 });
        if (opts.songOffset === 500) {
          return new Promise((_, reject) => {
            opts.signal?.addEventListener('abort', () => {
              const abortErr = new Error('Request cancelled.');
              abortErr.name = 'AbortError';
              abortErr.aborted = true;
              reject(abortErr);
            }, { once: true });
          });
        }
        return Promise.reject(new Error('HTTP 500 Internal Server Error'));
      },
      getRandomSongs: async () => [],
    },
  };
  const { loadClassicSongsCatalog } = runApp(['loadClassicSongsCatalog'], scope);
  await assert.rejects(
    loadClassicSongsCatalog({ concurrency: 2 }),
    err => {
      assert.equal(err.message, 'HTTP 500 Internal Server Error');
      assert.notEqual(err.name, 'AbortError');
      assert.notEqual(err.aborted, true);
      return true;
    },
  );
  assert.equal(viewCache.songs, null);
  assert.equal(viewCache.songsInFlight, null);
});

test('search3 fallback is never cached in viewCache.songs and labels the count honestly', async () => {
  const randomList = Array.from({ length: 3 }, (_, i) => ({
    id: `rnd-${i}`,
    title: `Random ${i}`,
    artist: 'Artist',
    album: 'Album',
    duration: 180,
  }));
  const makeEl = () => ({
    innerHTML: '',
    textContent: '',
    value: '',
    hidden: false,
    disabled: false,
    attrs: {},
    setAttribute(k, v) { this.attrs[k] = String(v); },
    addEventListener() {},
    querySelector() { return null; },
  });
  const els = new Map([
    ['main-stage', makeEl()],
    ['songs-count', makeEl()],
    ['songs-table', makeEl()],
    ['songs-load-more', makeEl()],
    ['songs-loading-status', makeEl()],
  ]);
  const ui = { viewNonce: 0, view: '', detailSongs: [] };
  const viewCache = { songs: null, songsInFlight: null };
  const App = loadApp();
  const scope = {
    SONGS_PAGE_SIZE: 500,
    SONGS_MAX_CATALOG: 50000,
    SONGS_RENDER_STEP: 150,
    CACHE_TTL: { songs: 180000 },
    AbortController,
    ui,
    viewCache,
    esc: s => String(s ?? ''),
    sortClassicSongs: App.sortClassicSongs,
    fmtCompactDuration: App.fmtCompactDuration,
    manageTakesRoute: () => false,
    pushHash: () => {},
    setNavActive: () => {},
    setLoading: () => {},
    setError: () => {},
    toast: () => {},
    isSubsonicAuthError: () => false,
    libraryTabs: active => `<nav data-active="${active}"></nav>`,
    trackRowHtml: s => `<div data-id="${s.id}">${s.title}</div>`,
    stateCard: title => `<div class="state-card">${title}</div>`,
    $: id => els.get(id) || null,
    client: {
      isSignedIn: () => true,
      search3: async () => { throw new Error('search3 failed'); },
      getRandomSongs: async () => randomList,
    },
  };
  const { beginViewLoad, loadClassicSongsCatalog, showSongs } = runApp(
    ['beginViewLoad', 'loadClassicSongsCatalog', 'showSongs'],
    scope,
  );
  const direct = await loadClassicSongsCatalog({ concurrency: 1 });
  assert.equal(direct.fallback, true);
  assert.equal(direct.songs.length, 3);
  assert.equal(viewCache.songs, null);

  await showSongs({ updateHash: false });
  assert.equal(viewCache.songs, null);
  assert.match(els.get('songs-count').textContent, /^3 random songs \(fallback\)/);

  viewCache.songs = { songs: [{ id: 'real-1', title: 'Real', duration: 120 }], complete: true, fallback: false, ts: Date.now() - 300000 };
  await showSongs({ updateHash: false });
  await settle();
  assert.equal(viewCache.songs.songs[0].id, 'real-1');
  assert.equal(ui.detailSongs[0].id, 'real-1');
  assert.match(els.get('songs-count').textContent, /^1 song/);
});

test('loadClassicSongsCatalog stops early when a server ignores songOffset and repeats identical IDs', async () => {
  const repeatedPage = Array.from({ length: 500 }, (_, i) => ({ id: `dup-${i}`, title: `Dup ${i}` }));
  let searchCalls = 0;
  const viewCache = { songs: null, songsInFlight: null };
  const scope = {
    SONGS_PAGE_SIZE: 500,
    SONGS_MAX_CATALOG: 50000,
    AbortController,
    viewCache,
    isSubsonicAuthError: () => false,
    client: {
      isSignedIn: () => true,
      search3: async () => {
        searchCalls += 1;
        return { songs: repeatedPage };
      },
      getRandomSongs: async () => [],
    },
  };
  const { loadClassicSongsCatalog } = runApp(['loadClassicSongsCatalog'], scope);
  const result = await loadClassicSongsCatalog({ concurrency: 2 });
  assert.ok(searchCalls <= 3, `expected at most 3 search3 calls, got ${searchCalls}`);
  assert.equal(result.songs.length, 500);
  assert.equal(result.fallback, false);
});

test('refreshSidebarPlaylists guards cross-user races, showAlbums SWR preserves expanded page size, manageTakesRoute aborts prior loads, and boot syncs nav thumb on font ready', async () => {
  let currentUser = 'alice';
  let signedIn = true;
  let releasePlaylists;
  let rendered = null;
  const viewCache = { playlists: null, albums: new Map() };
  const playlistScope = {
    viewCache,
    renderSidebarPlaylists: list => { rendered = list; },
    client: {
      isSignedIn: () => signedIn,
      getSession: () => ({ username: currentUser }),
      getPlaylists: () => new Promise(resolve => { releasePlaylists = resolve; }),
    },
  };
  const { refreshSidebarPlaylists } = runApp(['refreshSidebarPlaylists'], playlistScope);
  const pending = refreshSidebarPlaylists();
  currentUser = 'bob';
  releasePlaylists([{ id: 'p-alice', name: 'Alice Mix' }]);
  const result = await pending;
  assert.deepEqual(plain(result), []);
  assert.equal(viewCache.playlists, null);
  assert.equal(rendered, null);

  const albumSizes = [];
  const cachedAlbums = Array.from({ length: 120 }, (_, i) => ({ id: `al-${i}`, name: `Album ${i}` }));
  viewCache.albums.set('newest', { items: cachedAlbums, hasMore: true, ts: Date.now() - 120000 });
  const stage = { innerHTML: '' };
  const albumScope = {
    ALBUMS_PAGE_SIZE: 60,
    CACHE_TTL: { albums: 60000 },
    AbortController,
    ui: { viewNonce: 0, view: '', albumSort: 'newest', albumOffset: 0, albumsLoaded: [], albumsFilter: '' },
    viewCache,
    esc: s => String(s ?? ''),
    manageTakesRoute: () => false,
    pushHash: () => {},
    setNavActive: () => {},
    setLoading: () => {},
    setError: () => {},
    libraryTabs: () => '',
    albumCardHtml: a => `<article>${a.name}</article>`,
    stateCard: t => `<div>${t}</div>`,
    $: id => (id === 'main-stage' ? stage : null),
    client: {
      isSignedIn: () => true,
      getAlbumList2: async (sort, size) => {
        albumSizes.push(size);
        return cachedAlbums;
      },
    },
  };
  const { beginViewLoad, showAlbums } = runApp(['beginViewLoad', 'showAlbums'], albumScope);
  await showAlbums('newest', { updateHash: false });
  await settle();
  assert.deepEqual(albumSizes, [120]);

  let abortedCount = 0;
  const routeScope = {
    manage: {},
    capabilities: { status: () => 'loading', ready: () => new Promise(() => {}) },
    root: { OctoManageCore: {} },
    MANAGE_ONLY: new Set(['wanted', 'attention', 'trash']),
    ui: { viewNonce: 0, view: '' },
    beginViewLoad: () => { abortedCount += 1; },
    pushHash: () => {},
    setNavActive: () => {},
    setLoading: () => {},
    openRoute: () => {},
  };
  const { manageTakesRoute } = runApp(['routeHash', 'manageTakesRoute'], routeScope);
  assert.equal(manageTakesRoute({ name: 'songs' }), true);
  assert.equal(abortedCount, 1);
  assert.match(appSrc, /doc\.fonts\?\.ready\?\.then\?\.\(\(\)\s*=>\s*syncNavThumb\(true\)\)/);
});

test('showAlbums validates sortKey against the 7 known sorts and caps cached album arrays per sort', async () => {
  const viewCache = { albums: new Map() };
  const requestedSorts = [];
  const bigBatch = Array.from({ length: 60 }, (_, i) => ({ id: `al-${i}`, name: `Album ${i}` }));
  const stage = { innerHTML: '' };
  const ui = { viewNonce: 0, view: '', albumSort: 'newest', albumOffset: 0, albumsLoaded: [], albumsFilter: '' };
  const scope = {
    ALBUMS_PAGE_SIZE: 60,
    ALBUMS_CACHE_CAP: 100,
    CACHE_TTL: { albums: 60000 },
    AbortController,
    ui,
    viewCache,
    esc: s => String(s ?? ''),
    manageTakesRoute: () => false,
    pushHash: () => {},
    setNavActive: () => {},
    setLoading: () => {},
    setError: () => {},
    libraryTabs: () => '',
    albumCardHtml: a => `<article>${a.name}</article>`,
    stateCard: t => `<div>${t}</div>`,
    $: id => (id === 'main-stage' ? stage : null),
    client: {
      isSignedIn: () => true,
      getAlbumList2: async (sort, size, offset) => {
        requestedSorts.push({ sort, size, offset });
        return bigBatch.map((a, i) => ({ id: `al-${offset + i}`, name: `Album ${offset + i}` }));
      },
    },
  };
  const { beginViewLoad, showAlbums } = runApp(['beginViewLoad', 'showAlbums'], scope);

  await showAlbums('__bogus_sort__', { updateHash: false });
  assert.equal(ui.albumSort, 'newest');
  assert.equal(requestedSorts[0].sort, 'newest');
  assert.equal(viewCache.albums.has('__bogus_sort__'), false);
  assert.equal(viewCache.albums.get('newest').items.length, 60);

  await showAlbums('newest', { updateHash: false, append: true });
  assert.equal(ui.albumsLoaded.length, 120);
  const cached = viewCache.albums.get('newest');
  assert.equal(cached.items.length, 100);
  assert.equal(cached.hasMore, true);
});

test('signOutUser disables sleep timer and clears session ui arrays and radioStations', () => {
  const sleepModes = [];
  let queueCleared = 0;
  let signedOut = 0;
  let authShown = 0;
  const ui = {
    userProfile: { username: 'alice' },
    profilePromise: Promise.resolve(),
    playlists: [{ id: 'p1' }],
    detailSongs: [{ id: 's1' }],
    albumsLoaded: [{ id: 'al1' }],
    albumOffset: 60,
    radioStations: new Map([['r1', { id: 'r1' }]]),
    historyStack: ['#/home', '#/albums'],
  };
  const scope = {
    ui,
    manage: null,
    capabilities: null,
    lastLiveSig: 'playing',
    liveChannel: null,
    doc: {},
    faviconState: {},
    window: { localStorage: null },
    clearViewCache: () => {},
    publishLiveState: () => {},
    updateDynamicFavicon: () => {},
    syncBufferingVisual: () => {},
    showAuthScreen: () => { authShown += 1; },
    $: () => null,
    engine: {
      setSleepTimer: mode => { sleepModes.push(mode); },
      clearQueue: () => { queueCleared += 1; },
    },
    client: {
      signOut: () => { signedOut += 1; },
    },
  };
  const { signOutUser } = runApp(['signOutUser'], scope);
  signOutUser();

  assert.deepEqual(sleepModes, ['off']);
  assert.deepEqual(plain(ui.playlists), []);
  assert.deepEqual(plain(ui.detailSongs), []);
  assert.deepEqual(plain(ui.albumsLoaded), []);
  assert.equal(ui.albumOffset, 0);
  assert.equal(ui.radioStations.size, 0);
  assert.deepEqual(plain(ui.historyStack), []);
  assert.equal(queueCleared, 1);
  assert.equal(signedOut, 1);
  assert.equal(authShown, 1);
});

test('animateStage cleans up prior animationend and animationcancel listeners before adding new ones', () => {
  const listeners = { animationend: [], animationcancel: [] };
  const classes = new Set();
  const stage = {
    offsetWidth: 100,
    classList: {
      add: c => classes.add(c),
      remove: c => classes.delete(c),
      contains: c => classes.has(c),
    },
    addEventListener(type, fn) {
      listeners[type].push(fn);
    },
    removeEventListener(type, fn) {
      listeners[type] = listeners[type].filter(f => f !== fn);
    },
  };
  const scope = {
    prefersReducedMotion: () => false,
    $: id => (id === 'main-stage' ? stage : null),
  };
  const { animateStage } = runApp(['animateStage'], scope);

  animateStage();
  animateStage();
  animateStage();
  assert.equal(listeners.animationend.length, 1);
  assert.equal(listeners.animationcancel.length, 1);
  assert.equal(classes.has('is-entering'), true);

  listeners.animationcancel[0]({ target: stage });
  assert.equal(classes.has('is-entering'), false);
  assert.equal(listeners.animationend.length, 0);
  assert.equal(listeners.animationcancel.length, 0);
});

test('loadClassicSongsCatalog clears pages and liveSeenIds on settle and liveChannel closes on pagehide', () => {
  const catalogSrc = appFunction('loadClassicSongsCatalog');
  assert.match(catalogSrc, /pages\.clear\(\);[\s\S]*liveSeenIds\.clear\(\);/);
  assert.match(appSrc, /window\.addEventListener\('pagehide',\s*\(\)\s*=>\s*\{[\s\S]*liveChannel\.close\(\)/);
});

test('manage.js keeps undoable mine runs up to MAX_MY_RUNS=20 after toast dismissal so Ctrl+Z still works, evicts non-undoable and capped runs, and bounds perHash as a 16-entry LRU', async () => {
  const manageSrc = read('manage.js');
  const coreSrc = read('manage-core.js');
  assert.match(manageSrc, /const MAX_MY_RUNS = 20;/);
  assert.match(manageSrc, /const MAX_PER_HASH = 16;/);

  const timers = new Map();
  let nextTimerId = 1;
  const setT = (fn, ms) => {
    const id = nextTimerId++;
    timers.set(id, { fn, ms });
    return id;
  };
  const clearT = id => { timers.delete(id); };

  const toastHost = fakeEl();
  const doc = {
    body: fakeEl(),
    activeElement: null,
    createElement: () => fakeEl(),
    addEventListener() {},
    removeEventListener() {},
  };
  const sandbox = { window: {}, console, AbortController, setTimeout, clearTimeout, TextEncoder, TextDecoder, btoa, atob };
  vm.createContext(sandbox);
  vm.runInContext(coreSrc, sandbox, { filename: 'manage-core.js' });
  vm.runInContext(manageSrc, sandbox, { filename: 'manage.js' });

  const undoCalled = [];
  const reply = async (endpoint, params) => {
    if (endpoint === 'getManageRun') {
      const rid = String(params.runId);
      const isNoChange = rid === 'no-change';
      const isNotUndoable = rid === 'not-undoable';
      return {
        manageRun: {
          runId: rid,
          kind: 'edit',
          state: 'done',
          total: 1,
          done: 1,
          changed: isNoChange ? 0 : 1,
          failedCount: 0,
          undoable: !isNotUndoable,
        },
      };
    }
    if (endpoint === 'manageUndo') {
      undoCalled.push(params.runId);
      return { manageRun: { runId: `undo-${params.runId}` } };
    }
    return {};
  };
  const client = {
    call: reply,
    post: reply,
    callRules: reply,
    upload: reply,
    restUrl: endpoint => `/rest/${endpoint}`,
  };

  const ctrl = sandbox.window.OctoManage.createManage({
    client,
    doc,
    win: { addEventListener() {}, removeEventListener() {}, matchMedia: () => ({ matches: false }) },
    stageEl: () => fakeEl(),
    hosts: { bar: fakeEl(), inspector: fakeEl(), sheet: fakeEl(), pop: fakeEl(), slab: fakeEl(), toast: toastHost },
    esc: s => String(s ?? ''),
    fmtTime: s => String(s ?? ''),
    toast: () => {},
    announce: () => {},
    openModal: () => {},
    closeModal: () => {},
    pushHash: () => {},
    timers: { setTimeout: setT, clearTimeout: clearT },
  });

  ctrl.startRun('other-user', { total: 1, noun: 'songs', mine: false });
  ctrl.startRun('no-change', { total: 1, noun: 'songs', mine: true });
  ctrl.startRun('not-undoable', { total: 1, noun: 'songs', mine: true });
  for (let i = 1; i <= 25; i += 1) {
    ctrl.startRun(`run-${i}`, { total: 1, noun: 'songs', mine: true });
  }
  assert.equal(ctrl.runCount(), 28);

  const flushTimers = async ms => {
    const batch = Array.from(timers.entries()).filter(([, t]) => t.ms === ms);
    for (const [id, t] of batch) {
      timers.delete(id);
      await t.fn();
    }
    return batch.length;
  };

  await flushTimers(0);
  const dismissed = await flushTimers(10000);
  assert.equal(dismissed, 28);
  assert.equal(toastHost.children.length, 0);
  assert.equal(ctrl.runCount(), 20);

  ctrl.startRun('other-after', { total: 1, noun: 'songs', mine: false });
  await flushTimers(0);
  await flushTimers(10000);
  assert.equal(ctrl.runCount(), 20);

  ctrl.startRun('no-change', { total: 1, noun: 'songs', mine: true });
  await flushTimers(0);
  await flushTimers(10000);
  assert.equal(ctrl.runCount(), 19);

  ctrl.startRun('not-undoable', { total: 1, noun: 'songs', mine: true });
  await flushTimers(0);
  await flushTimers(10000);
  assert.equal(ctrl.runCount(), 19);

  const undoKeyEv = () => ({
    key: 'z',
    ctrlKey: true,
    metaKey: false,
    shiftKey: false,
    altKey: false,
    target: { closest: () => true },
    preventDefault() {},
  });

  assert.equal(ctrl.handleUndoKey(undoKeyEv()), true);
  await new Promise(r => setImmediate(r));
  assert.deepEqual(undoCalled, ['run-25']);

  assert.equal(await flushTimers(0), 1);
  assert.equal(await flushTimers(10000), 1);
  assert.equal(ctrl.runCount(), 18);

  assert.equal(ctrl.handleUndoKey(undoKeyEv()), true);
  await new Promise(r => setImmediate(r));
  assert.deepEqual(undoCalled, ['run-25', 'run-24']);

  ctrl.destroy();
});

test('setAccountMenuOpen anchors above sidebar-account without overlapping player-dock in expanded and rail modes', () => {
  const menu = {
    hidden: true,
    offsetWidth: 248,
    offsetHeight: 260,
    style: {},
    classList: { contains: () => false, add() {}, remove() {} },
    querySelector: () => ({ focus() {} }),
  };
  const sidebarAccount = {
    attrs: {},
    setAttribute(k, v) { this.attrs[k] = String(v); },
    getBoundingClientRect: () => ({ left: 10, top: 846, right: 222, bottom: 890, width: 212, height: 44 }),
  };
  const mobileAccount = {
    attrs: {},
    setAttribute(k, v) { this.attrs[k] = String(v); },
    getBoundingClientRect: () => ({ left: 304, top: 8, right: 348, bottom: 52, width: 44, height: 44 }),
  };
  let dockRect = { left: 336, top: 796, right: 1336, bottom: 882, width: 1000, height: 86 };
  const playerDock = {
    hidden: false,
    getBoundingClientRect: () => dockRect,
  };
  const bodyClasses = new Set();
  const win = { innerWidth: 1440, innerHeight: 900 };
  const scope = {
    ui: { accountAnchor: null },
    doc: { body: { classList: { contains: c => bodyClasses.has(c) } } },
    window: win,
    openOverlay: el => { el.hidden = false; },
    closeOverlay: el => { el.hidden = true; },
    $: id => {
      if (id === 'account-menu') return menu;
      if (id === 'sidebar-account') return sidebarAccount;
      if (id === 'btn-mobile-account') return mobileAccount;
      if (id === 'player-dock') return playerDock;
      return null;
    },
  };
  const { setAccountMenuOpen } = runApp(['setAccountMenuOpen'], scope);

  setAccountMenuOpen(true, sidebarAccount);
  assert.equal(menu.style.left, '12px');
  assert.equal(menu.style.top, '578px');
  assert.ok(12 + menu.offsetWidth < dockRect.left);

  bodyClasses.add('sidebar-rail');
  win.innerWidth = 960;
  dockRect = { left: 88, top: 796, right: 936, bottom: 882, width: 848, height: 86 };
  setAccountMenuOpen(true, sidebarAccount);
  assert.equal(menu.style.left, '72px');
  assert.ok(parseInt(menu.style.top, 10) + menu.offsetHeight <= dockRect.top - 10);

  bodyClasses.clear();
  win.innerWidth = 360;
  win.innerHeight = 780;
  setAccountMenuOpen(true, mobileAccount);
  assert.equal(menu.style.left, '');
  assert.equal(menu.style.top, '62px');
  assert.equal(menu.style.right, '12px');

  bodyClasses.clear();
  win.innerWidth = 1440;
  win.innerHeight = 900;
  sidebarAccount.getBoundingClientRect = () => ({ left: 10, top: 56, right: 222, bottom: 100, width: 212, height: 44 });
  setAccountMenuOpen(true, sidebarAccount);
  assert.equal(menu.style.left, '12px');
  assert.equal(menu.style.top, '106px');
  assert.equal(menu.style.bottom, 'auto');
  assert.equal(menu.style.transformOrigin, 'top left');

  bodyClasses.add('sidebar-rail');
  sidebarAccount.getBoundingClientRect = () => ({ left: 12, top: 60, right: 52, bottom: 100, width: 40, height: 40 });
  setAccountMenuOpen(true, sidebarAccount);
  assert.equal(menu.style.left, '72px');
  assert.equal(menu.style.top, '60px');
  assert.equal(menu.style.bottom, 'auto');
  assert.equal(menu.style.transformOrigin, 'top left');
});

test('syncSidebarManageItems shows Wanted in Classic/Navidrome mode when hasWanted is true', () => {
  const tools = libraryTools();
  tools.win.OctoManage.registerView('wanted', { render: () => () => {} });
  tools.win.OctoManage.registerView('attention', { render: () => () => {} });
  const attBtn = { hidden: true };
  const attBadge = { textContent: '' };
  const wantBtn = { hidden: true };
  let thumbsSynced = 0;
  let caps = { state: 'ok', octoMode: false, canManage: false, hasWanted: true };
  const scope = {
    manage: tools.manage,
    capabilities: { current: () => caps },
    $: id => (id === 'sidebar-nav-attention' ? attBtn : (id === 'sidebar-attention-badge' ? attBadge : (id === 'sidebar-nav-wanted' ? wantBtn : null))),
    syncNavThumb: () => { thumbsSynced += 1; },
  };
  const { syncSidebarManageItems } = runApp(['wantedOffered', 'syncSidebarManageItems'], scope);

  syncSidebarManageItems();
  assert.equal(wantBtn.hidden, false);
  assert.equal(attBtn.hidden, true);
  assert.equal(thumbsSynced, 1);

  caps = { state: 'ok', octoMode: false, canManage: false, hasWanted: false };
  syncSidebarManageItems();
  assert.equal(wantBtn.hidden, true);

  caps = { state: 'ok', octoMode: true, canManage: true, hasWanted: true };
  syncSidebarManageItems();
  assert.equal(wantBtn.hidden, false);
  assert.equal(attBtn.hidden, false);
  tools.manage.destroy();
});

test('history stack reconciles browser hashchange and in-app Back/Forward uses replaceState without duplicate loops', () => {
  const replaced = [];
  const opened = [];
  const backBtn = { disabled: true };
  const fwdBtn = { disabled: true };
  const win = {
    location: { hash: '#/home', href: 'https://octo.local/player/#/home' },
    history: {
      state: { k: 1 },
      replaceState(_st, _t, url) {
        replaced.push(url);
        win.location.hash = url;
      },
    },
  };
  const ui = { historyStack: [], forwardStack: [], expectedHash: '' };
  const App = loadApp();
  const scope = {
    ui,
    window: win,
    manage: null,
    parseRouteHash: App.parseRouteHash,
    openRoute: (route, opts) => opened.push({ route: { ...route }, opts: { ...opts } }),
    navigateRoute: route => opened.push({ nav: { ...route } }),
    $: id => (id === 'btn-nav-back' ? backBtn : (id === 'btn-nav-forward' ? fwdBtn : null)),
  };
  const fns = runApp([
    'syncHistoryButtons',
    'extractHashFromUrl',
    'replaceHashUrl',
    'reconcileHistoryOnHashChange',
    'pushHash',
    'navigateBack',
    'navigateForward',
  ], scope);

  fns.pushHash('#/albums');
  fns.pushHash('#/songs');
  assert.deepEqual(plain(ui.historyStack), ['#/home', '#/albums']);
  assert.deepEqual(plain(ui.forwardStack), []);
  assert.equal(backBtn.disabled, false);
  assert.equal(fwdBtn.disabled, true);

  fns.reconcileHistoryOnHashChange('#/songs', '#/albums');
  win.location.hash = '#/albums';
  assert.deepEqual(plain(ui.historyStack), ['#/home']);
  assert.deepEqual(plain(ui.forwardStack), ['#/songs']);
  assert.equal(fwdBtn.disabled, false);

  fns.reconcileHistoryOnHashChange('#/albums', '#/songs');
  win.location.hash = '#/songs';
  assert.deepEqual(plain(ui.historyStack), ['#/home', '#/albums']);
  assert.deepEqual(plain(ui.forwardStack), []);

  fns.reconcileHistoryOnHashChange('#/songs', '#/genres');
  win.location.hash = '#/genres';
  assert.deepEqual(plain(ui.historyStack), ['#/home', '#/albums', '#/songs']);
  assert.deepEqual(plain(ui.forwardStack), []);

  ui.historyStack.push('#/genres');
  fns.navigateBack('home');
  assert.deepEqual(replaced, ['#/songs']);
  assert.deepEqual(plain(ui.historyStack), ['#/home', '#/albums']);
  assert.deepEqual(plain(ui.forwardStack), ['#/genres']);
  assert.equal(opened[0].route.name, 'songs');

  fns.navigateForward();
  assert.deepEqual(replaced, ['#/songs', '#/genres']);
  assert.deepEqual(plain(ui.historyStack), ['#/home', '#/albums', '#/songs']);
  assert.deepEqual(plain(ui.forwardStack), []);
  assert.equal(opened[1].route.name, 'genres');
});

test('renderSidebarPlaylists preserves active playlist highlight and signOutUser clears sidebar playlists and attention badge', () => {
  const plBox = { innerHTML: '' };
  const attBadge = { textContent: '7' };
  const attNav = { hidden: false };
  const wantNav = { hidden: false };
  let thumbsSynced = 0;
  let lightCleared = 0;
  const ui = {
    view: 'playlist',
    activePlaylistId: 'pl-2',
    playlists: [],
    userProfile: { username: 'alice' },
    profilePromise: null,
    detailSongs: [],
    albumsLoaded: [],
    albumOffset: 0,
    lastArtId: 'cov-1',
    expectedHash: '#/playlist/pl-2',
    radioStations: new Map(),
    historyStack: ['#/home'],
    forwardStack: ['#/songs'],
    closeSongsFilterMenu: null,
  };
  const scope = {
    ui,
    manage: null,
    capabilities: null,
    lastLiveSig: 'playing',
    liveChannel: null,
    doc: { querySelectorAll: () => [] },
    faviconState: {},
    window: { localStorage: null },
    esc: s => String(s ?? ''),
    syncNavThumb: () => { thumbsSynced += 1; },
    syncHistoryButtons: () => {},
    clearViewCache: () => {},
    clearNowPlayingLight: () => { lightCleared += 1; },
    publishLiveState: () => {},
    updateDynamicFavicon: () => {},
    syncBufferingVisual: () => {},
    showAuthScreen: () => {},
    $: id => {
      if (id === 'sidebar-playlist-list') return plBox;
      if (id === 'sidebar-attention-badge') return attBadge;
      if (id === 'sidebar-nav-attention') return attNav;
      if (id === 'sidebar-nav-wanted') return wantNav;
      return null;
    },
    engine: { setSleepTimer: () => {}, clearQueue: () => {} },
    client: {
      coverArtUrl: () => '',
      signOut: () => {},
    },
  };
  const { renderSidebarPlaylists, signOutUser } = runApp(['renderSidebarPlaylists', 'signOutUser'], scope);

  renderSidebarPlaylists([
    { id: 'pl-1', name: 'Ambient', songCount: 5 },
    { id: 'pl-2', name: 'Focus', songCount: 12 },
  ]);
  assert.match(plBox.innerHTML, /class="sidebar-pl-btn active" data-open-playlist="pl-2"[^>]*aria-current="page"/);
  assert.match(plBox.innerHTML, /class="sidebar-pl-btn" data-open-playlist="pl-1"/);
  assert.equal(thumbsSynced, 1);

  signOutUser();
  assert.equal(ui.activePlaylistId, '');
  assert.deepEqual(plain(ui.playlists), []);
  assert.match(plBox.innerHTML, /sidebar-empty/);
  assert.equal(attBadge.textContent, '');
  assert.equal(attNav.hidden, true);
  assert.equal(wantNav.hidden, true);
  assert.equal(lightCleared, 1);
});

test('showHome and showSongs render live initial-scan card, update count in place, auto-reload on finish, and cancel timers cleanly', async () => {
  const stage = fakeEl('main');
  const liveCountEl = fakeEl('p');
  const showNowBtn = fakeEl('button');
  showNowBtn.hidden = true;
  const songsTable = fakeEl('section');
  const songsCount = fakeEl('span');
  const songsLoadMore = fakeEl('div');
  const songsColHead = fakeEl('div');
  const pendingTimers = new Map();
  let nextTimerId = 1;
  let scanStatus = { scanning: true, count: 0, folderCount: 0, lastScan: null };
  let albums = [];
  let songs = [];
  const docObj = { hidden: false };
  const ui = { viewNonce: 0, view: '', detailSongs: [], scanWatch: null, viewAbort: null, songsObserver: null };
  const viewCache = {
    home: null,
    songs: null,
    albums: new Map(),
    artists: null,
    playlists: null,
    favorites: null,
    songsInFlight: null,
    homePrewarmTimer: null,
  };
  const App = loadApp();
  const scope = {
    INITIAL_SCAN_POLL_MS: 3000,
    SONGS_PAGE_SIZE: 500,
    SONGS_MAX_CATALOG: 50000,
    SONGS_RENDER_STEP: 150,
    CACHE_TTL: { home: 45000, songs: 180000 },
    AbortController,
    setTimeout: (fn, ms) => {
      const id = nextTimerId++;
      pendingTimers.set(id, { fn, ms });
      return id;
    },
    clearTimeout: id => {
      pendingTimers.delete(id);
    },
    ui,
    viewCache,
    doc: docObj,
    manageTakesRoute: () => false,
    esc: s => String(s ?? ''),
    greetingForHour: () => 'Good evening',
    artImgTag: id => `<img data-art="${id}" />`,
    albumCardHtml: a => `<article data-album="${a.id}">${a.name}</article>`,
    trackRowHtml: s => `<div data-song="${s.id}">${s.title}</div>`,
    libraryTabs: active => `<nav data-active="${active}"></nav>`,
    sortClassicSongs: App.sortClassicSongs,
    fmtCompactDuration: App.fmtCompactDuration,
    stateCard: title => `<div class="state-card">${title}</div>`,
    pushHash: () => {},
    setNavActive: () => {},
    setLoading: () => {},
    setError: () => {},
    syncUpgradePromo: () => {},
    animateStage: () => {},
    isSubsonicAuthError: () => false,
    $: id => {
      if (id === 'main-stage') return stage;
      if (id === 'scan-live-count') return liveCountEl;
      if (id === 'btn-scan-show-now') return showNowBtn;
      if (id === 'songs-table') return songsTable;
      if (id === 'songs-count') return songsCount;
      if (id === 'songs-load-more') return songsLoadMore;
      if (id === 'songs-col-head') return songsColHead;
      return null;
    },
    client: {
      isSignedIn: () => true,
      getSession: () => ({ username: 'brandon' }),
      getAlbumList2: async type => (type === 'newest' ? albums : []),
      getScanStatus: async () => scanStatus,
      search3: async () => ({ songs, albums: [], artists: [] }),
      getRandomSongs: async () => [],
    },
  };

  const {
    beginViewLoad,
    stopInitialLibraryScanWatch,
    pauseInitialLibraryScanWatch,
    resumeInitialLibraryScanWatch,
    watchInitialLibraryScan,
    loadClassicSongsCatalog,
    showHome,
    showSongs,
  } = runApp([
    'formatScanningLibraryMessage',
    'renderScanningLibraryCard',
    'stopInitialLibraryScanWatch',
    'pauseInitialLibraryScanWatch',
    'resumeInitialLibraryScanWatch',
    'watchInitialLibraryScan',
    'beginViewLoad',
    'loadClassicSongsCatalog',
    'showHome',
    'showSongs',
  ], scope);

  const scanTimers = () => [...pendingTimers.values()].filter(t => t.ms === 3000);

  await showHome({ updateHash: false });
  assert.match(stage.innerHTML, /class="state-card is-scanning"/);
  assert.match(stage.innerHTML, /Octo is scanning your library/);
  assert.doesNotMatch(stage.innerHTML, /No music here yet/);
  assert.equal(viewCache.home, null);
  assert.equal(scanTimers().length, 1);

  scanStatus = { scanning: true, count: 24, folderCount: 2, lastScan: null };
  const [firstId, firstTimer] = [...pendingTimers.entries()][0];
  pendingTimers.delete(firstId);
  assert.equal(firstTimer.ms, 3000);
  await firstTimer.fn();
  await new Promise(r => setImmediate(r));
  assert.match(liveCountEl.textContent, /Indexed 24 songs so far/);
  assert.equal(showNowBtn.hidden, false);
  assert.equal(scanTimers().length, 1);

  docObj.hidden = true;
  pauseInitialLibraryScanWatch();
  assert.equal(scanTimers().length, 0);

  docObj.hidden = false;
  scanStatus = { scanning: false, count: 40, folderCount: 3, lastScan: '2026-12-10T19:00:00Z' };
  albums = [{ id: 'al-1', name: 'Afterglow', artist: 'Octo' }];
  resumeInitialLibraryScanWatch();
  await new Promise(r => setImmediate(r));
  await new Promise(r => setImmediate(r));
  assert.match(stage.innerHTML, /Afterglow/);
  assert.equal(ui.scanWatch, null);
  assert.equal(scanTimers().length, 0);

  albums = [];
  songs = [];
  scanStatus = { scanning: true, count: 12, folderCount: 1, lastScan: null };
  await showSongs({ updateHash: false, forceRefresh: true });
  assert.match(songsTable.innerHTML, /Octo is scanning your library/);
  assert.match(songsTable.innerHTML, /Indexed 12 songs so far/);
  assert.doesNotMatch(songsTable.innerHTML, /No songs yet/);
  assert.equal(scanTimers().length, 1);

  beginViewLoad();
  assert.equal(scanTimers().length, 0);
  stopInitialLibraryScanWatch();
  assert.equal(ui.scanWatch, null);
});

test('item context menu renders Octo library tools for managers, hides them for non-managers or external items, clamps viewport, and respects Shift+Right-Click', () => {
  const indexHtml = read('index.html');
  assert.match(indexHtml, /<div class="menu item-context-menu" id="item-context-menu" role="menu" aria-label="Item actions" hidden><\/div>/);
  assert.match(playerCss, /\.item-context-menu\s*\{/);
  assert.match(playerCss, /\.menu-section-label\s*\{/);
  assert.match(playerCss, /\.menu-item\.is-danger:hover/);
  assert.match(manageCss, /\.m-row-menu\s*\{/);
  assert.match(manageCss, /\.m-card-menu\s*\{/);
  assert.match(manageCss, /\.m-ctl\.is-active\s*\{/);

  const menu = fakeEl('div');
  menu.id = 'item-context-menu';
  menu.hidden = true;
  menu.offsetWidth = 260;
  menu.offsetHeight = 360;
  let caps = { state: 'ok', octoMode: true, canManage: true };
  let itemMenuState = null;
  const inspected = [];
  const splits = [];
  const removed = [];
  const scope = {
    root: { OctoManageCore: { MAX_ENTRIES: 5000 } },
    window: { innerWidth: 1000, innerHeight: 700 },
    capabilities: { current: () => caps },
    manage: {
      closePop: () => {},
      buildSingleTarget: (kind, item) => ({ kind, ids: [String(item.id)], items: [item], count: 1, selection: { mode: 'ids', ids: [String(item.id)], stamps: {} } }),
      openInspector: target => inspected.push(target),
      splitTarget: target => splits.push(target),
      removeTarget: target => removed.push(target),
    },
    ui: { closeSongsFilterMenu: null, stageTracks: new Map(), stageAlbums: new Map(), stageArtists: new Map(), detailSongs: [] },
    client: { coverArtUrl: (id, size) => `/art/${id}?size=${size}` },
    isExternalLive: item => Boolean(item?.external),
    esc: s => String(s ?? '').replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;').replace(/"/g, '&quot;'),
    openOverlay: el => { el.hidden = false; },
    closeOverlay: el => { el.hidden = true; },
    isOverlayActive: el => Boolean(el && !el.hidden),
    setAccountMenuOpen: () => {},
    playTracksWithUndo: () => {},
    playManagedItems: () => {},
    playNextItems: () => {},
    enqueueItems: () => {},
    addItemsToPlaylist: () => {},
    toggleStarEntity: () => {},
    requestAddSong: () => {},
    requestAddAlbum: () => {},
    navigateRoute: () => {},
    $: id => (id === 'item-context-menu' ? menu : null),
    itemMenuState,
  };
  const { openItemContextMenu, closeItemContextMenu, onStageContextMenu } = runApp(
    ['isItemContextMenuOpen', 'closeItemContextMenu', 'openItemContextMenu', 'keepMenuPlace', 'onStageContextMenu'],
    scope,
  );

  openItemContextMenu({
    kind: 'song',
    item: { id: 's-1', title: 'Starlight', artist: 'Muse', album: 'Black Holes', albumId: 'al-1', artistId: 'ar-1', coverArt: 'cov-1' },
    anchor: { x: 950, y: 650 },
    canSelectMultiple: true,
    onSelectRow: () => {},
  });
  assert.equal(menu.hidden, false);
  assert.match(menu.innerHTML, /Octo library/);
  assert.match(menu.innerHTML, /Edit tags &amp; info/);
  assert.match(menu.innerHTML, /Fix cover art/);
  assert.match(menu.innerHTML, /Look up metadata/);
  assert.match(menu.innerHTML, /Split artist/);
  assert.match(menu.innerHTML, /Select multiple/);
  assert.match(menu.innerHTML, /Move to Trash/);
  assert.match(menu.innerHTML, /is-danger/);
  assert.equal(menu.style.left, '730px');
  assert.equal(menu.style.top, '330px');

  openItemContextMenu({
    kind: 'album',
    item: { id: 'al-1', name: 'Black Holes', artist: 'Muse', year: 2006, artistId: 'ar-1' },
    anchor: { x: 40, y: 50 },
  });
  assert.match(menu.innerHTML, /Edit album tags/);
  assert.match(menu.innerHTML, /Fix album cover/);
  assert.match(menu.innerHTML, /Look up album/);
  assert.match(menu.innerHTML, /Move album to Trash/);

  openItemContextMenu({
    kind: 'artist',
    item: { id: 'ar-1', name: 'Muse', albumCount: 4 },
    anchor: { x: 40, y: 50 },
  });
  assert.match(menu.innerHTML, /Change artist picture/);
  assert.doesNotMatch(menu.innerHTML, /Move to Trash/);

  caps = { state: 'ok', octoMode: true, canManage: false };
  openItemContextMenu({
    kind: 'song',
    item: { id: 's-1', title: 'Starlight', artist: 'Muse' },
    anchor: { x: 40, y: 50 },
  });
  assert.doesNotMatch(menu.innerHTML, /Octo library/);
  assert.doesNotMatch(menu.innerHTML, /Edit tags/);
  assert.doesNotMatch(menu.innerHTML, /Move to Trash/);

  caps = { state: 'ok', octoMode: true, canManage: true };
  openItemContextMenu({
    kind: 'song',
    item: { id: 'ext-1', title: 'Remote Song', external: true },
    anchor: { x: 40, y: 50 },
  });
  assert.match(menu.innerHTML, /Add to library/);
  assert.doesNotMatch(menu.innerHTML, /Octo library/);

  closeItemContextMenu();
  assert.equal(menu.hidden, true);

  scope.ui.stageTracks.set('s-2', { id: 's-2', title: 'Hysteria', artist: 'Muse' });
  const trackRow = {
    dataset: { songId: 's-2', songIdx: '0' },
    closest: sel => (sel === '.track-row' ? trackRow : null),
  };
  let prevented = false;
  onStageContextMenu({ shiftKey: true, target: trackRow, clientX: 80, clientY: 90, preventDefault: () => { prevented = true; } });
  assert.equal(prevented, false);
  assert.equal(menu.hidden, true);

  onStageContextMenu({ shiftKey: false, target: trackRow, clientX: 80, clientY: 90, preventDefault: () => { prevented = true; } });
  assert.equal(prevented, true);
  assert.equal(menu.hidden, false);
  assert.match(menu.innerHTML, /Hysteria/);
});

test('Album Detail, Artist Detail, and track rows expose direct Octo edit triggers only when canManage is true on local items', async () => {
  const stage = fakeEl('main');
  let caps = { state: 'ok', octoMode: true, canManage: true };
  const ui = {
    viewNonce: 0,
    view: '',
    detailSongs: [],
    detailAlbum: null,
    detailArtist: null,
    stageTracks: new Map(),
    stageAlbums: new Map(),
    stageArtists: new Map(),
    userProfile: { shareRole: true },
  };
  const acq = { phases: new Map(), albumTracks: new Map(), landed: new Map() };
  const scope = {
    ui,
    acq,
    doc: {},
    capabilities: { current: () => caps },
    engine: { getSnapshot: () => ({ track: null, playing: false }) },
    esc: s => String(s ?? ''),
    fmtTime: s => String(s || 0),
    fmtTotalDuration: s => `${s}s`,
    formatCodecBadge: () => 'FLAC',
    initials: s => String(s || 'A').slice(0, 2).toUpperCase(),
    artImgTag: () => '<img />',
    albumCardHtml: a => `<article class="album-card" data-open-album="${a.id}">${a.name}</article>`,
    renderStarButtons: () => '',
    isExternalLive: item => Boolean(item?.external),
    albumNeedsLibraryAdd: () => false,
    findAlbumAcquisition: () => null,
    phaseLabel: () => '',
    isInFlightPhase: () => false,
    renderAddButtonInner: () => '',
    renderDetailAddAlbumContent: () => '',
    resolveLandedSongId: id => id,
    applyPageLight: () => {},
    stateCard: t => `<div>${t}</div>`,
    pushHash: () => {},
    setLoading: () => {},
    setError: () => {},
    animateStage: () => {},
    beginViewLoad: () => null,
    $: id => (id === 'main-stage' ? stage : null),
    client: {
      coverArtUrl: () => '',
      getAlbum: async id => ({
        id,
        name: 'Discovery',
        artist: 'Daft Punk',
        artistId: 'ar-dp',
        year: 2001,
        song: [{ id: 's-1', title: 'One More Time', artist: 'Daft Punk', duration: 320 }],
      }),
      getArtist: async id => ({
        id,
        name: 'Daft Punk',
        album: [{ id: 'al-1', name: 'Discovery', artist: 'Daft Punk' }],
      }),
    },
  };
  const { showAlbumDetail, showArtistDetail } = runApp(['pageMoreHtml', 'detailHeartIcon', 'detailHeartHtml', 'trackRowHtml', 'showAlbumDetail', 'artistAlbumCount', 'showArtistDetail'], scope);

  await showAlbumDetail('al-1', { updateHash: false });
  assert.match(stage.innerHTML, /data-edit-album-tags="al-1"/);
  assert.match(stage.innerHTML, /data-edit-album-cover="al-1"/);
  assert.match(stage.innerHTML, /data-track-menu="0"/);

  await showArtistDetail('ar-dp', { updateHash: false });
  assert.match(stage.innerHTML, /data-edit-artist-pic="ar-dp"/);

  caps = { state: 'ok', octoMode: false, canManage: false };
  await showAlbumDetail('al-1', { updateHash: false });
  assert.doesNotMatch(stage.innerHTML, /data-edit-album-tags/);
  assert.doesNotMatch(stage.innerHTML, /data-edit-album-cover/);

  await showArtistDetail('ar-dp', { updateHash: false });
  assert.doesNotMatch(stage.innerHTML, /data-edit-artist-pic/);
});

test('an artist page asks again while more albums are coming, and adds them where they belong', async () => {
  const grid = { innerHTML: '' };
  const count = { textContent: '' };
  const timers = [];
  const album = id => ({ id, name: id });
  const answers = [
    { id: 'ar-1', album: [album('levels')], octoAlbumsPending: true },
    { id: 'ar-1', album: [album('levels'), album('2020-covers')] },
  ];
  const asked = [];
  const ui = { viewNonce: 4, detailArtist: { id: 'ar-1', album: [album('levels')] } };
  const scope = {
    ui,
    ARTIST_ALBUM_TRIES: 8,
    ARTIST_ALBUM_GAP_MS: 1500,
    setTimeout: (run, ms) => timers.push({ run, ms }),
    albumCardHtml: a => `[${a.id}]`,
    $: id => ({ 'artist-album-grid': grid, 'artist-album-count': count })[id] || null,
    client: { getArtist: async id => { asked.push(id); return answers.shift(); } },
  };
  const { followArtistAlbums } = runApp(['artistAlbumCount', 'showMoreArtistAlbums', 'followArtistAlbums'], scope);

  followArtistAlbums('ar-1', 4, 1);
  await timers.shift().run();
  assert.equal(grid.innerHTML, '', 'the same albums leave the page as it is');
  assert.equal(timers.length, 1);

  await timers.shift().run();
  assert.equal(grid.innerHTML, '[levels][2020-covers]');
  assert.equal(count.textContent, '2 albums');
  assert.equal(ui.detailArtist.album.length, 2);
  assert.equal(timers.length, 0, 'a whole list is not asked for again');

  followArtistAlbums('ar-1', 4, 1);
  ui.viewNonce = 5;
  await timers.shift().run();
  assert.deepEqual(asked, ['ar-1', 'ar-1'], 'a page that was left asks nothing');
});

test('sidebar Trash item and dismissible Octo power-tools banner activate in Octo manage mode and hide cleanly on dismiss or sign-out', () => {
  const indexHtml = read('index.html');
  assert.match(indexHtml, /id="sidebar-nav-trash"[^>]*data-view="trash"[^>]*hidden/);
  assert.match(playerCss, /\.octo-tools-banner\s*\{/);
  assert.match(playerCss, /html\[data-theme="oled"\]\s+\.octo-tools-banner\s*\{/);
  assert.match(playerCss, /html\[data-theme="daylight"\]\s+\.octo-tools-banner\s*\{/);

  const tools = libraryTools();
  tools.win.OctoManage.registerView('attention', { render: () => () => {} });
  const attBtn = { hidden: true };
  const attBadge = { textContent: '' };
  const trashBtn = { hidden: true };
  const wantBtn = { hidden: true };
  const slot = { innerHTML: '', hidden: true, dataset: { upgradeVariant: 'home' } };
  const store = new Map();
  let caps = { state: 'ok', octoMode: false, canManage: false, hasWanted: false };
  const scope = {
    PLAYER_UPGRADE_DISMISS_KEY: 'octo.player.dismissMoveToOcto',
    OCTO_TOOLS_HINT_DISMISS_KEY: 'octo.player.dismissOctoToolsHint',
    manage: tools.manage,
    capabilities: { current: () => caps },
    ui: { userProfile: { adminRole: true } },
    window: {
      localStorage: {
        getItem: k => (store.has(k) ? store.get(k) : null),
        setItem: (k, v) => store.set(k, String(v)),
      },
    },
    syncNavThumb: () => {},
    $: id => {
      if (id === 'sidebar-nav-attention') return attBtn;
      if (id === 'sidebar-attention-badge') return attBadge;
      if (id === 'sidebar-nav-trash') return trashBtn;
      if (id === 'sidebar-nav-wanted') return wantBtn;
      if (id === 'octo-upgrade-slot') return slot;
      return null;
    },
  };
  const { syncSidebarManageItems, syncUpgradePromo } = runApp([
    'wantedOffered',
    'syncSidebarManageItems',
    'isPlayerUpgradeDismissed',
    'shouldShowUpgradePromo',
    'renderUpgradePromoMarkup',
    'isOctoToolsHintDismissed',
    'shouldShowOctoToolsBanner',
    'renderOctoToolsBannerMarkup',
    'syncUpgradePromo',
  ], scope);

  syncSidebarManageItems();
  assert.equal(trashBtn.hidden, true);

  caps = { state: 'ok', octoMode: true, canManage: true, hasWanted: false };
  syncSidebarManageItems();
  assert.equal(trashBtn.hidden, false);

  syncUpgradePromo();
  assert.equal(slot.hidden, false);
  assert.match(slot.innerHTML, /octo-tools-banner/);
  assert.match(slot.innerHTML, /Octo built-in library tools are unlocked/);
  assert.match(slot.innerHTML, /href="#\/songs"/);
  assert.match(slot.innerHTML, /href="#\/attention"/);
  assert.match(slot.innerHTML, /data-dismiss-octo-tools/);

  store.set('octo.player.dismissOctoToolsHint', '1');
  syncUpgradePromo();
  assert.equal(slot.hidden, true);
  assert.equal(slot.innerHTML, '');
  tools.manage.destroy();
});

test('live capability refresh upgrades open player tabs on BroadcastChannel and storage events, and admin.js broadcasts mode changes', async () => {
  const adminSrc = read('../admin/admin.js');
  assert.match(adminSrc, /function broadcastServerModeChange\(/);
  assert.match(adminSrc, /BroadcastChannel\('octo-server-mode'\)/);
  assert.match(adminSrc, /octo\.server\.modeChangedAt/);

  const channels = [];
  class FakeBroadcastChannel {
    constructor(name) {
      this.name = name;
      this.onmessage = null;
      this.closed = false;
      channels.push(this);
    }
    close() { this.closed = true; }
  }
  const winListeners = new Map();
  const win = {
    location: { hash: '#/songs' },
    addEventListener(type, fn) {
      if (!winListeners.has(type)) winListeners.set(type, []);
      winListeners.get(type).push(fn);
    },
  };
  let curCaps = { state: 'ok', octoMode: false, canManage: false, hasWanted: false };
  let nextCaps = { state: 'ok', octoMode: true, canManage: true, hasWanted: true };
  let startCount = 0;
  let clearedCache = 0;
  let syncedChrome = 0;
  let refreshedPl = 0;
  const setCapsCalls = [];
  const toasts = [];
  const openedRoutes = [];
  const App = loadApp();
  const scope = {
    BroadcastChannel: FakeBroadcastChannel,
    window: win,
    lastCapsRefreshAt: 0,
    capsRefreshInFlight: null,
    serverModeChannel: null,
    ui: { profilePromise: null },
    client: { isSignedIn: () => true },
    manage: { setCapabilities: c => setCapsCalls.push(c) },
    capabilities: {
      current: () => curCaps,
      status: () => 'ready',
      start: async () => {
        startCount += 1;
        curCaps = nextCaps;
        return curCaps;
      },
    },
    hydrateUserProfile: () => Promise.resolve({ adminRole: true }),
    clearViewCache: () => { clearedCache += 1; },
    syncManageChrome: () => { syncedChrome += 1; },
    refreshSidebarPlaylists: () => { refreshedPl += 1; },
    toast: msg => toasts.push(msg),
    parseRouteHash: App.parseRouteHash,
    openRoute: (route, opts) => openedRoutes.push({ route, opts }),
  };
  const { refreshCapabilitiesAndUpgrade, bindServerModeRefreshListeners } = runApp(
    ['refreshCapabilitiesAndUpgrade', 'bindServerModeRefreshListeners'],
    scope,
  );

  bindServerModeRefreshListeners();
  assert.equal(channels.length, 1);
  assert.equal(channels[0].name, 'octo-server-mode');

  channels[0].onmessage({ data: { mode: 'octo', at: Date.now() } });
  await new Promise(r => setImmediate(r));
  await new Promise(r => setImmediate(r));
  assert.equal(startCount, 1);
  assert.equal(setCapsCalls.length, 1);
  assert.equal(setCapsCalls[0].octoMode, true);
  assert.equal(clearedCache, 1);
  assert.equal(syncedChrome, 1);
  assert.equal(refreshedPl, 1);
  assert.deepEqual(toasts, ['Octo built-in library tools are now active.']);
  assert.equal(openedRoutes.length, 1);
  assert.equal(openedRoutes[0].route.name, 'songs');
  assert.equal(openedRoutes[0].opts.updateHash, false);

  nextCaps = { state: 'ok', octoMode: true, canManage: false, hasWanted: true };
  for (const fn of winListeners.get('storage') || []) fn({ key: 'octo.server.modeChangedAt' });
  await new Promise(r => setImmediate(r));
  await new Promise(r => setImmediate(r));
  assert.equal(startCount, 2);
  assert.equal(setCapsCalls.length, 2);
  assert.equal(setCapsCalls[1].canManage, false);
  assert.equal(toasts.length, 1);

  assert.equal(await refreshCapabilitiesAndUpgrade({ force: false }), null);
  assert.equal(startCount, 2);

  for (const fn of winListeners.get('pagehide') || []) fn();
  assert.equal(channels[0].closed, true);
});

test('multi-selected artist context menu omits Change artist picture and empty Octo library section, and menu enforces short-viewport scroll safety', () => {
  assert.match(
    playerCss,
    /\.item-context-menu\s*\{[^}]*max-height:\s*calc\(100vh - 24px\);[^}]*overflow-y:\s*auto;[^}]*overscroll-behavior:\s*contain;/,
  );
  const menu = fakeEl('div');
  menu.id = 'item-context-menu';
  menu.hidden = true;
  menu.offsetWidth = 260;
  menu.offsetHeight = 320;
  const scope = {
    root: { OctoManageCore: { MAX_ENTRIES: 5000 } },
    window: { innerWidth: 1000, innerHeight: 640 },
    capabilities: { current: () => ({ state: 'ok', octoMode: true, canManage: true }) },
    manage: {
      closePop: () => {},
      buildSingleTarget: (kind, item) => ({ kind, ids: [String(item.id)], items: [item], count: 1, selection: { mode: 'ids', ids: [String(item.id)], stamps: {} } }),
      openInspector: () => {},
      splitTarget: () => {},
      removeTarget: () => {},
    },
    ui: { closeSongsFilterMenu: null },
    client: { coverArtUrl: (id, size) => `/art/${id}?size=${size}` },
    isExternalLive: () => false,
    esc: s => String(s ?? ''),
    openOverlay: el => { el.hidden = false; },
    closeOverlay: el => { el.hidden = true; },
    isOverlayActive: el => Boolean(el && !el.hidden),
    setAccountMenuOpen: () => {},
    playTracksWithUndo: () => {},
    playManagedItems: () => {},
    playNextItems: () => {},
    enqueueItems: () => {},
    addItemsToPlaylist: () => {},
    toggleStarEntity: () => {},
    requestAddSong: () => {},
    requestAddAlbum: () => {},
    navigateRoute: () => {},
    $: id => (id === 'item-context-menu' ? menu : null),
    itemMenuState: null,
  };
  const { openItemContextMenu } = runApp(['isItemContextMenuOpen', 'closeItemContextMenu', 'openItemContextMenu', 'keepMenuPlace'], scope);

  openItemContextMenu({
    kind: 'artist',
    items: [
      { id: 'ar-1', name: 'Daft Punk' },
      { id: 'ar-2', name: 'Justice' },
    ],
    count: 2,
    isMultiSelection: true,
    canSelectMultiple: true,
    onSelectRow: () => {},
    anchor: { x: 40, y: 50 },
  });
  assert.doesNotMatch(menu.innerHTML, /Change artist picture/);
  assert.doesNotMatch(menu.innerHTML, /Select multiple/);
  assert.doesNotMatch(menu.innerHTML, /Octo library/);
  assert.doesNotMatch(menu.innerHTML, /menu-section-label/);

  openItemContextMenu({
    kind: 'artist',
    item: { id: 'ar-1', name: 'Daft Punk' },
    count: 1,
    isMultiSelection: false,
    anchor: { x: 40, y: 50 },
  });
  assert.match(menu.innerHTML, /Octo library/);
  assert.match(menu.innerHTML, /Change artist picture/);
});

test('completed standalone manage run invalidates viewCache and silently refreshes non-list routes without reloading active list routes', async () => {
  const sandbox = { window: {}, console, AbortController, setTimeout, clearTimeout, TextEncoder, TextDecoder };
  vm.createContext(sandbox);
  for (const file of ['manage-core.js', 'manage.js']) {
    vm.runInContext(read(file), sandbox, { filename: file });
  }
  const App = loadApp();
  const body = fakeEl('body');
  const doc = fakeEl('document');
  doc.body = body;
  doc.createElement = tag => fakeEl(tag);
  const stage = fakeEl('main');
  const parts = {};
  for (const sel of ['[data-m-list]', '[data-m-grid]', '[data-m-headrow]', '[data-m-spacer]', '[data-m-status]', '[data-m-empty]', '[data-m-controls]', '[data-m-mount]']) {
    parts[sel] = fakeEl();
  }
  stage.querySelector = sel => parts[sel] || null;
  const hosts = {
    'manage-bar-host': fakeEl(),
    'manage-inspector-host': fakeEl(),
    'manage-sheet-host': fakeEl(),
    'manage-pop-host': fakeEl(),
    'player-slab': fakeEl(),
    'toast-host': fakeEl(),
    'main-stage': stage,
  };
  const win = fakeEl('window');
  Object.assign(win, {
    innerHeight: 800,
    innerWidth: 1280,
    scrollY: 0,
    location: { hash: '#/album/al-42', href: 'http://octo/player/#/album/al-42' },
    history: { state: null, replaceState() {} },
  });
  let cacheClears = 0;
  const openedRoutes = [];
  const client = {
    getOpenSubsonicExtensions: async () => [],
    getSession: () => ({ username: 'sam' }),
    coverArtUrl: () => '',
    call: async endpoint => {
      if (endpoint === 'getManageRun') return { manageRun: { state: 'done', total: 1, done: 1, changed: 1 } };
      if (endpoint === 'getLibraryList') return { libraryList: { total: 1, items: [{ id: 's1', title: 'Track 1' }], next: null } };
      return {};
    },
    post: async () => ({}),
    callRules: async () => ({}),
    upload: async () => ({}),
    restUrl: e => `/rest/${e}`,
  };
  const ui = { view: 'album', playlists: [], profilePromise: Promise.resolve({}) };
  let createdManage = null;
  const rawCreateManage = sandbox.window.OctoManage.createManage;
  let inspectorOpen = true;
  let routeChanges = 0;
  let albumDetailRefreshes = 0;
  const wrappedRoot = {
    OctoManageCore: sandbox.window.OctoManageCore,
    OctoManage: {
      ...sandbox.window.OctoManage,
      createManage: deps => {
        createdManage = rawCreateManage(deps);
        const origRouteChanged = createdManage.routeChanged.bind(createdManage);
        createdManage.routeChanged = r => {
          routeChanges += 1;
          inspectorOpen = false;
          return origRouteChanged(r);
        };
        return createdManage;
      },
    },
  };
  const scope = {
    root: wrappedRoot,
    doc,
    window: win,
    client,
    ui,
    manage: null,
    capabilities: null,
    MANAGE_ONLY: new Set(['wanted', 'attention', 'trash']),
    esc: s => String(s ?? ''),
    fmtTime: s => String(s),
    toast: () => {},
    announce: () => {},
    openModal: () => {},
    closeModal: () => {},
    libraryTabs: () => '',
    playTracksWithUndo: () => {},
    playManagedItems: () => {},
    playNextItems: () => {},
    enqueueItems: () => {},
    openItemContextMenu: () => {},
    closeItemContextMenu: () => {},
    navigateRoute: () => {},
    parseRouteHash: App.parseRouteHash,
    showAlbumDetail: (id, opts) => {
      albumDetailRefreshes += 1;
      openedRoutes.push({ route: { name: 'album', id }, opts });
    },
    showSongs: () => {},
    showAlbums: () => {},
    showArtists: () => {},
    showGenres: () => {},
    showRecent: () => {},
    showManaged: () => {},
    showSmart: () => {},
    showArtistDetail: () => {},
    showPlaylists: () => {},
    showPlaylistDetail: () => {},
    showFavorites: () => {},
    showExplore: () => {},
    showGenreDetail: () => {},
    showSettings: () => {},
    showHome: () => {},
    refreshSidebarPlaylists: () => {},
    syncOverlayScrollLock: () => {},
    clearViewCache: () => { cacheClears += 1; },
    loadCapabilities: () => {},
    $: id => hosts[id] || null,
  };
  const { startLibraryTools, openRoute } = runApp(['startLibraryTools', 'openRoute', 'drawRoute'], scope);
  scope.openRoute = openRoute;
  startLibraryTools();

  createdManage.startRun('run-101', { total: 1, noun: 'songs', mine: true });
  await new Promise(resolve => setTimeout(resolve, 20));
  await settle();

  assert.equal(cacheClears, 1);
  assert.equal(albumDetailRefreshes, 1);
  assert.equal(routeChanges, 0);
  assert.equal(inspectorOpen, true);
  assert.deepEqual(plain(openedRoutes[0]), { route: { name: 'album', id: 'al-42' }, opts: { updateHash: false, preserveManage: true } });

  createdManage.renderRoute({ name: 'songs' });
  await settle();
  ui.view = 'album';
  createdManage.startRun('run-102', { total: 1, noun: 'songs', mine: true });
  await new Promise(resolve => setTimeout(resolve, 20));
  await settle();

  assert.equal(cacheClears, 2);
  assert.equal(openedRoutes.length, 1);
  createdManage.destroy();
});

test('toggleStarSong returns honest status and toggleStarEntity skips mutation when starring fails', async () => {
  let failStar = true;
  const toasts = [];
  const scope = {
    doc: { querySelectorAll: () => [] },
    CSS: { escape: s => String(s) },
    ui: { detailSongs: [] },
    viewCache: { songs: null, songsInFlight: null, favorites: { stale: true }, albums: new Map([['starred', { items: [{ id: 'a1' }], ts: 1 }]]) },
    engine: { getSnapshot: () => ({ track: null }), updateTrackMetadata: () => {} },
    client: {
      star: async () => {
        if (failStar) throw new Error('network down');
      },
      unstar: async () => {},
    },
    resolveLandedSongId: id => id,
    relatedTrackIds: id => new Set([id]),
    triggerPop: () => {},
    toast: (msg, kind) => toasts.push({ msg, kind }),
    $: () => null,
  };
  const { toggleStarSong, toggleStarEntity } = runApp(['toggleStarSong', 'toggleStarEntity'], scope);

  const item = { id: 's-1', starred: undefined };
  let changed = 0;
  await toggleStarEntity('song', item, () => { changed += 1; });
  assert.equal(item.starred, undefined);
  assert.equal(changed, 0);
  assert.equal(toasts.length, 1);
  assert.equal(toasts[0].kind, 'error');

  failStar = false;
  assert.equal(await toggleStarSong('s-1', false), true);
  await toggleStarEntity('song', item, () => { changed += 1; });
  assert.equal(typeof item.starred, 'string');
  assert.equal(changed, 1);
});

test('showAlbums and showArtists never serve or store empty arrays in viewCache', async () => {
  const stage = fakeEl('main');
  const viewCache = {
    albums: new Map([['newest', { items: [], hasMore: false, ts: Date.now() }]]),
    artists: { items: [], ts: Date.now() },
  };
  let albumBatch = [];
  let artistBatch = [];
  let albumCalls = 0;
  let artistCalls = 0;
  const scope = {
    ALBUMS_PAGE_SIZE: 60,
    ALBUMS_CACHE_CAP: 500,
    CACHE_TTL: { albums: 60000, artists: 60000 },
    viewCache,
    ui: { viewNonce: 0, view: '', albumSort: 'newest', artistSort: 'az', albumOffset: 0, albumsLoaded: [], albumsFilter: '' },
    manageTakesRoute: () => false,
    beginViewLoad: () => null,
    pushHash: () => {},
    setNavActive: () => {},
    setLoading: () => {},
    setError: () => {},
    libraryTabs: () => '',
    stateCard: title => `<div>${title}</div>`,
    albumCardHtml: a => `<div>${a.name}</div>`,
    artistCardHtml: a => `<div>${a.name}</div>`,
    esc: s => String(s ?? ''),
    $: id => (id === 'main-stage' ? stage : null),
    client: {
      isSignedIn: () => true,
      getAlbumList2: async () => {
        albumCalls += 1;
        return albumBatch;
      },
      getArtists: async () => {
        artistCalls += 1;
        return artistBatch;
      },
      getScanStatus: async () => ({ scanning: false }),
    },
  };
  const { showAlbums, showArtists } = runApp(['showAlbums', 'showArtists'], scope);

  await showAlbums('newest', { updateHash: false });
  assert.equal(albumCalls, 1);
  assert.equal(viewCache.albums.has('newest'), false);

  albumBatch = [{ id: 'al-1', name: 'Discovery' }];
  await showAlbums('newest', { updateHash: false });
  assert.equal(albumCalls, 2);
  assert.equal(viewCache.albums.get('newest')?.items.length, 1);

  await showArtists({ updateHash: false });
  assert.equal(artistCalls, 1);
  assert.equal(viewCache.artists, null);

  artistBatch = [{ id: 'ar-1', name: 'Daft Punk' }];
  await showArtists({ updateHash: false });
  assert.equal(artistCalls, 2);
  assert.equal(viewCache.artists?.items.length, 1);
});
