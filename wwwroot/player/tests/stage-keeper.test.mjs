// A page drawn again by a late answer while a menu is open on it (stage-keeper.js with the page
// functions of app.js), over a small document that parses the real markup and lays rows out in a
// column, 50 px each.
//   node --test wwwroot/player/tests/stage-keeper.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const read = name => readFileSync(new URL(`../${name}`, import.meta.url), 'utf8');
const appSrc = read('app.js');

function appFunction(name) {
  const found = new RegExp(`\\n    (?:async )?function ${name}\\(`).exec(appSrc);
  assert.ok(found, `app.js has ${name}`);
  return appSrc.slice(found.index + 1, appSrc.indexOf('\n    }\n', found.index) + 7);
}

const VOID = new Set(['img', 'input', 'br', 'hr', 'use', 'path']);
const ROW_PX = 50;
const camel = s => s.replace(/-(\w)/g, (_, c) => c.toUpperCase());
const tick = () => new Promise(r => setImmediate(r));

function browser() {
  const page = { scroll: 0, watchers: [], listeners: {} };

  class El {
    constructor(tag, attrs = {}) {
      this.tagName = tag.toUpperCase();
      this.attrs = { ...attrs };
      this.children = [];
      this.parentElement = null;
      this.text = '';
      this.style = {};
      this.listeners = {};
    }
    get id() { return this.attrs.id || ''; }
    get hidden() { return 'hidden' in this.attrs; }
    set hidden(on) { if (on) this.attrs.hidden = ''; else delete this.attrs.hidden; }
    get dataset() {
      return Object.fromEntries(Object.entries(this.attrs).filter(([k]) => k.startsWith('data-')).map(([k, v]) => [camel(k.slice(5)), v]));
    }
    get classes() { return (this.attrs.class || '').split(/\s+/).filter(Boolean); }
    get classList() {
      return {
        contains: c => this.classes.includes(c),
        add: c => { this.attrs.class = [...this.classes, c].join(' '); },
        remove: c => { this.attrs.class = this.classes.filter(x => x !== c).join(' '); },
        toggle: () => {},
      };
    }
    get firstElementChild() { return this.children[0] || null; }
    get textContent() { return this.text + this.children.map(c => c.textContent).join(''); }
    get isConnected() { let at = this; while (at.parentElement) at = at.parentElement; return at === body; }
    get all() { return this.children.flatMap(c => [c, ...c.all]); }
    get offsetWidth() { return 0; }
    get scrollHeight() { return 0; }
    get clientHeight() { return 0; }
    getAttribute(k) { return this.attrs[k] ?? null; }
    setAttribute(k, v) { this.attrs[k] = String(v); }
    removeAttribute(k) { delete this.attrs[k]; }
    append(el) { el.parentElement = this; this.children.push(el); return el; }
    contains(el) { for (let at = el; at; at = at.parentElement) if (at === this) return true; return false; }
    matches(selector) {
      return selector.split(',').some(one => {
        const parts = one.trim().match(/^[a-z]+\d?|\.[\w-]+|\[[^\]]+\]/g) || [];
        return parts.every(p => {
          if (p[0] === '.') return this.classes.includes(p.slice(1));
          if (p[0] === '[') {
            const [, k, v] = /^\[([\w-]+)(?:="(.*)")?\]$/.exec(p);
            return k in this.attrs && (v === undefined || this.attrs[k] === v);
          }
          return this.tagName.toLowerCase() === p;
        });
      });
    }
    closest(selector) { for (let at = this; at; at = at.parentElement) if (at.matches(selector)) return at; return null; }
    querySelectorAll(selector) { return this.all.filter(el => el.matches(/^[A-Z0-9]+$/.test(selector) ? selector.toLowerCase() : selector)); }
    querySelector(selector) { return this.querySelectorAll(selector)[0] || null; }
    set innerHTML(html) {
      this.children.forEach(c => { c.parentElement = null; });
      this.children = [];
      let at = this;
      for (const [, close, tag, rest, text] of html.matchAll(/<(\/?)([a-z][a-z0-9]*)((?:\s+[\w-]+(?:="[^"]*")?)*)\s*\/?>|([^<]+)/gi)) {
        if (text) { at.text += text.trim(); continue; }
        if (close) { at = at.parentElement; continue; }
        const el = at.append(new El(tag, Object.fromEntries([...rest.matchAll(/([\w-]+)(?:="([^"]*)")?/g)].map(([, k, v]) => [k, v ?? '']))));
        if (!VOID.has(tag)) at = el;
      }
      if (doc.activeElement && !doc.activeElement.isConnected) doc.activeElement = body;
      page.scroll = Math.min(page.scroll, Math.max(0, height() - 400));
      for (const w of page.watchers) if (w.area.contains(this)) queueMicrotask(w.fn);
    }
    focus() { doc.activeElement = this; page.listeners.focusin?.forEach(fn => fn({ target: this })); }
    getBoundingClientRect() {
      const row = this.closest(ROWS) || this;
      const at = rows().indexOf(row);
      const top = (at < 0 ? 0 : 100 + at * ROW_PX) - page.scroll;
      return { top, bottom: top + ROW_PX, left: 0, right: 300 };
    }
    addEventListener(type, fn) { (this.listeners[type] ||= []).push(fn); }
    removeEventListener() {}
  }

  const ROWS = '.track-row, .album-card, .artist-card, .m-row';
  const body = new El('body');
  const doc = {
    body,
    activeElement: body,
    addEventListener: (type, fn) => { (page.listeners[type] ||= []).push(fn); },
    querySelectorAll: s => body.querySelectorAll(s),
  };
  const $ = id => body.all.find(el => el.id === id) || null;
  const rows = () => $('main-stage').querySelectorAll(ROWS);
  const height = () => 100 + rows().length * ROW_PX;
  const win = {
    document: doc,
    innerWidth: 1280,
    innerHeight: 400,
    setTimeout,
    getComputedStyle: () => ({ overflowY: 'visible' }),
    MutationObserver: class { constructor(fn) { this.fn = fn; } observe(area) { page.watchers.push({ area, fn: this.fn }); } },
    scrollBy: ({ top }) => { page.scroll = Math.max(0, Math.min(page.scroll + top, height() - 400)); },
  };
  for (const id of ['main-stage', 'track-menu', 'item-context-menu']) body.append(new El('div', { id }));
  $('track-menu').hidden = true;
  $('item-context-menu').hidden = true;
  vm.runInContext(read('stage-keeper.js'), vm.createContext({ window: win, globalThis: win }));
  return { page, win, doc, $, El };
}

const SHOWS = ['showAlbumDetail', 'showArtistDetail', 'showPlaylistDetail', 'showSearch', 'showAlbums'];
const APP = [
  'openRoute', 'drawRoute', 'keepsStage', 'setLoading', 'setError', 'animateStage', 'loadCapabilities', ...SHOWS,
  'trackRowHtml', 'albumCardHtml', 'artistCardHtml', 'stateCard', 'pageMoreHtml', 'detailHeartHtml', 'detailHeartIcon',
  'isTrackMenuOpen', 'closeTrackMenu', 'keepMenuPlace', 'keepTrackMenu', 'queuePlaceOf', 'openTrackMenu', 'placeTrackMenu',
  'beginViewLoad', 'isItemContextMenuOpen', 'closeItemContextMenu', 'openItemContextMenu', 'renderPlayerChrome',
];

function player(client) {
  const b = browser();
  const toasts = [];
  const ui = {
    viewNonce: 0, albumSort: 'newest', albumsFilter: '', albumsLoaded: [], albumOffset: 0,
    stageTracks: new Map(), stageAlbums: new Map(), stageArtists: new Map(), overlayTimers: new Map(),
    stagePage: '', stageKept: false, stageEntered: false,
    keeper: b.win.OctoStageKeeper?.createStageKeeper({ win: b.win, areas: () => [b.$('main-stage')] }),
  };
  const known = {
    ui, client: { coverArtUrl: () => '', ...client }, doc: b.doc, window: b.win, $: b.$,
    root: { OctoStageKeeper: b.win.OctoStageKeeper },
    console, AbortController, Map, Set, Math, Number, String, Boolean, Array, Object, JSON, Date, Promise, encodeURIComponent, parseFloat, undefined, setTimeout, clearTimeout,
    manage: { routeChanged() {}, setCapabilities() {}, decoratePlaylistDetail() {}, closePop() {}, buildSingleTarget: () => null },
    capabilities: { start: async () => ({ canManage: true }), ready: async () => ({}), current: () => ({}) },
    acq: { phases: new Map(), albumTracks: new Map() },
    esc: v => String(v ?? ''), fmtTime: String, initials: s => String(s)[0],
    engine: { getSnapshot: () => ({ queue: [], track: null }) },
    manageTakesRoute: () => false, isExternalLive: () => false, albumNeedsLibraryAdd: () => false,
    findAlbumAcquisition: () => null, isInFlightPhase: () => false, prefersReducedMotion: () => true,
    viewCache: undefined, ALBUMS_PAGE_SIZE: 100, MANAGE_ONLY: new Set(), ALBUM_FILL_IN_TRIES: 0,
    isOverlayActive: el => Boolean(el && !el.hidden),
    openOverlay: el => { el.hidden = false; },
    closeOverlay: (el, _ms, done) => { el.hidden = true; done?.(); },
    computeTrackMenuPosition: rect => ({ left: 0, top: rect.bottom, width: 256, transformOrigin: '' }),
    toast: text => toasts.push(text),
    trackMenuState: null, itemMenuState: null, prefs: null,
    SONG_FIX_WORDS: {}, canOfferSongFix: () => false, openAddToPlaylistModal: id => { known.acted = id; },
  };
  known.known = known;
  const scope = new Proxy(known, {
    has: (_, k) => typeof k === 'string',
    get: (t, k) => (k in t ? t[k] : (k === Symbol.unscopables ? undefined : () => '')),
  });
  const present = APP.filter(name => new RegExp(`\\n    (?:async )?function ${name}\\(`).test(appSrc));
  vm.runInNewContext(`with (scope) { ${present.map(appFunction).join('\n')}\nObject.assign(known, { ${present.join(', ')} }); }`, { scope, known });
  return { ...b, ui, app: known, toasts };
}

function held(first, next) {
  let asked = 0;
  let release;
  const wait = new Promise((resolve, reject) => { release = v => (v instanceof Error ? reject(v) : resolve(v ?? next)); });
  return { answer: () => { asked += 1; return asked === 1 ? Promise.resolve(first) : wait; }, release: v => release(v) };
}

const songs = (n, from = 0) => Array.from({ length: n }, (_, i) => ({ id: `s${i + from}`, title: `Song ${i + from}`, duration: 60 }));
const albums = (n, from = 0) => Array.from({ length: n }, (_, i) => ({ id: `a${i + from}`, name: `Album ${i + from}` }));
const late = { id: 'late', title: 'Late', name: 'Late', duration: 60 };

const PAGES = {
  album: { route: { name: 'album', id: 'x' }, call: 'getAlbum', kind: 'song', make: list => ({ id: 'x', name: 'X', song: list }) },
  artist: { route: { name: 'artist', id: 'x' }, call: 'getArtist', kind: 'album', make: list => ({ id: 'x', name: 'X', album: list }) },
  playlist: { route: { name: 'playlist', id: 'x' }, call: 'getPlaylist', kind: 'song', make: list => ({ id: 'x', name: 'X', entry: list }) },
  search: { route: { name: 'search', q: 'x' }, call: 'search3', kind: 'song', make: list => ({ songs: list, albums: [], artists: [] }) },
  library: { route: { name: 'albums', sort: 'newest' }, call: 'getAlbumList2', kind: 'album', make: list => list },
};

async function openOn(name, nextItems) {
  const { route, call, kind, make } = PAGES[name];
  const items = kind === 'song' ? songs(20) : albums(20);
  const id = items[9].id;
  const answer = held(make(items), make(nextItems(items)));
  const p = player({ [call]: answer.answer });
  const again = () => p.app.openRoute({ ...route }, { updateHash: false });
  again();
  await tick();
  const spot = () => (kind === 'song'
    ? p.$('main-stage').querySelectorAll('[data-track-menu]').find(el => el.closest('.track-row').dataset.songId === id)
    : p.$('main-stage').querySelectorAll('[data-card-menu]').find(el => el.dataset.cardId === id));
  p.page.scroll = 300;
  const trigger = spot();
  assert.ok(trigger, `${name} drew its rows`);
  trigger.focus();
  if (kind === 'song') p.app.openTrackMenu({ song: p.ui.stageTracks.get(id), trigger });
  else p.app.openItemContextMenu({ kind: 'album', item: p.ui.stageAlbums.get(id), anchor: { x: 1, y: 1 }, triggerEl: trigger });
  const menu = p.$(kind === 'song' ? 'track-menu' : 'item-context-menu');
  assert.equal(menu.hidden, false);
  const state = () => (kind === 'song' ? p.app.trackMenuState : p.app.itemMenuState);
  return { ...p, id, answer, again, spot, trigger, menu, state, top: trigger.getBoundingClientRect().top };
}

for (const name of Object.keys(PAGES)) {
  test(`${name}: a late answer keeps the open menu, its row's place and what it acts on`, async () => {
    const p = await openOn(name, items => [late, { ...late, id: 'late2' }, ...items]);
    p.again();
    await tick();
    assert.equal(p.menu.hidden, false, 'open while the answer is awaited');
    assert.ok(p.trigger.isConnected, 'the page stays until the new one is ready');
    p.answer.release();
    await tick();
    assert.equal(p.menu.hidden, false, 'open after the page was drawn again');
    assert.equal(p.trigger.isConnected, false);
    assert.equal(p.state().triggerEl, p.spot());
    assert.equal(p.spot().getBoundingClientRect().top, p.top);
    assert.equal(p.ui.keeper.stays(), true);
    if (PAGES[name].kind === 'song') {
      p.state().actions.get('playlist')(p.state().triggerEl);
      assert.equal(p.app.acted, p.id);
      assert.equal(p.spot().getAttribute('aria-expanded'), 'true');
      p.app.closeTrackMenu({ restoreFocus: true });
    } else p.app.closeItemContextMenu({ restoreFocus: true });
    assert.equal(p.doc.activeElement, p.spot(), 'focus goes back to the row on screen');
  });

  test(`${name}: the menu closes when its row is really gone`, async () => {
    const p = await openOn(name, items => items.filter((_, i) => i !== 9));
    p.again();
    p.answer.release();
    await tick();
    assert.equal(p.menu.hidden, true);
  });

  test(`${name}: keyboard focus stays on the same button, and goes nowhere on another page`, async () => {
    const p = await openOn(name, items => [late, ...items]);
    p.app.closeTrackMenu();
    p.app.closeItemContextMenu();
    p.trigger.focus();
    p.again();
    p.answer.release();
    await tick();
    assert.notEqual(p.spot(), p.trigger);
    assert.equal(p.doc.activeElement, p.spot());
    p.app.playerPagesHost = () => null;
    p.app.openRoute({ name: 'nowhere' }, {});
    p.$('main-stage').innerHTML = '<article class="track-row" data-song-id="s9"><button data-track-menu="0"></button></article>';
    await tick();
    assert.equal(p.doc.activeElement, p.doc.body);
  });
}

test('late library tools read the album again without taking it off the screen or its menu', async () => {
  const p = await openOn('album', items => items);
  p.app.loadCapabilities();
  await tick();
  assert.ok(p.trigger.isConnected);
  p.answer.release();
  await tick();
  assert.equal(p.trigger.isConnected, false);
  assert.equal(p.menu.hidden, false);
  assert.equal(p.spot().getBoundingClientRect().top, p.top);
});

test('a late answer that fails leaves the page and the menu; one that says it is gone does not', async () => {
  const p = await openOn('playlist', items => items);
  p.again();
  p.answer.release(new Error('Failed to fetch'));
  await tick();
  assert.equal(p.menu.hidden, false);
  assert.ok(p.trigger.isConnected);
  assert.match(p.toasts[0], /could not be refreshed/);

  const gone = await openOn('playlist', items => items);
  gone.again();
  gone.answer.release(Object.assign(new Error('Playlist not found'), { code: 70 }));
  await tick();
  assert.equal(gone.menu.hidden, true);
  assert.ok(gone.$('main-stage').querySelector('.is-error'));
});

test('a virtual library list waits through its placeholders, then finds the song by id', async () => {
  const b = browser();
  const stage = b.$('main-stage');
  const list = ids => ids.map((id, i) => `<div class="m-row" data-m-index="${i}" data-m-id="${id}"><button data-m-row-menu="${i}"></button></div>`).join('');
  stage.innerHTML = list(['a', 'b', 'c']);
  const keeper = b.win.OctoStageKeeper.createStageKeeper({ win: b.win, areas: () => [stage] });
  const seen = [];
  keeper.hold('m', { trigger: stage.querySelectorAll('button')[1], moved: el => seen.push(el.closest('.m-row').dataset.mId), lost: () => seen.push('lost') });
  stage.innerHTML = '<div class="m-row is-skeleton"></div>';
  await tick();
  assert.deepEqual(seen, []);
  assert.equal(keeper.stays(), true);
  stage.innerHTML = list(['c', 'a', 'b']);
  await tick();
  assert.deepEqual(seen, ['b']);
  stage.innerHTML = `${list(['a', 'c'])}<div class="m-row is-skeleton"></div>`;
  await tick();
  assert.deepEqual(seen, ['b', 'lost']);
});

test('a song further down a long list is scrolled back to, also when the library tools replace the plain list', async () => {
  const b = browser();
  const stage = b.$('main-stage');
  stage.innerHTML = '<div class="track-row" data-song-id="b"><button data-track-menu="0"></button></div>';
  const row = id => `<div class="m-row" data-m-index="0" data-m-id="${id}"><button data-m-play="0"></button><button data-m-row-menu="0"></button></div>`;
  const asked = [];
  const keeper = b.win.OctoStageKeeper.createStageKeeper({ win: b.win, areas: () => [stage], bring: id => { asked.push(id); stage.innerHTML = row('a') + row(id); return true; } });
  let now = null;
  keeper.hold('m', { trigger: stage.querySelector('button'), moved: el => { now = el; }, lost: () => assert.fail('still there') });
  stage.innerHTML = row('a');
  await tick();
  assert.deepEqual(asked, ['b']);
  assert.equal(now.dataset.mRowMenu, '0');
  assert.equal(now.closest('.m-row').dataset.mId, 'b');
});

test('the same song twice keeps to its own row, and the page moving under a person closes the menu', async () => {
  const b = browser();
  const stage = b.$('main-stage');
  const row = id => `<div class="track-row" data-song-id="${id}"><button data-track-menu="0"></button></div>`;
  stage.innerHTML = [...Array(14).keys()].map(i => row(i % 2 ? 'twice' : `x${i}`)).join('');
  const keeper = b.win.OctoStageKeeper.createStageKeeper({ win: b.win, areas: () => [stage] });
  let now = stage.querySelectorAll('button')[3];
  keeper.hold('m', { trigger: now, moved: el => { now = el; } });
  stage.innerHTML = row('new') + [...Array(14).keys()].map(i => row(i % 2 ? 'twice' : `x${i}`)).join('');
  await tick();
  assert.equal(stage.querySelectorAll('button').indexOf(now), 4);
  assert.equal(keeper.stays(), true);
  b.win.scrollBy({ top: 40 });
  assert.equal(keeper.stays(), false);
});

test('a menu on a list stays when the player bar is drawn with nothing playing', () => {
  assert.match(appFunction('renderPlayerChrome'), /isTrackMenuOpen\(\) && trackMenuState\?\.triggerEl === immMore/);
  assert.match(appSrc, /if \(ui\.keeper\?\.stays\(\)\) return;\s*if \(isItemContextMenuOpen\(\)\) closeItemContextMenu\(\);/);
  const html = read('index.html');
  assert.ok(html.indexOf('/player/stage-keeper.js') > 0 && html.indexOf('/player/stage-keeper.js') < html.indexOf('/player/app.js'));
  assert.match(read('sw.js'), /'\/player\/stage-keeper\.js'/);
});
