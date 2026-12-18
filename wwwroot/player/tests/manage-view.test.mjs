import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import vm from 'node:vm';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const here = path.dirname(fileURLToPath(import.meta.url));
const playerDir = path.resolve(here, '..');

function load() {
  const sandbox = { window: {}, console, AbortController, setTimeout, clearTimeout, TextEncoder, TextDecoder, btoa, atob };
  vm.createContext(sandbox);
  for (const file of ['manage-core.js', 'manage.js']) {
    vm.runInContext(readFileSync(path.join(playerDir, file), 'utf8'), sandbox, { filename: file });
  }
  return sandbox.window;
}

function fakeElement(tag = 'div') {
  const el = {
    tagName: tag.toUpperCase(),
    children: [],
    parentNode: null,
    dataset: {},
    style: {},
    hidden: false,
    className: '',
    innerHTML: '',
    listeners: new Map(),
    classes: new Set(),
    attrs: {},
    replaced: 0,
    get classList() {
      const set = el.classes;
      return {
        add: (...c) => c.forEach(x => set.add(x)),
        remove: (...c) => c.forEach(x => set.delete(x)),
        toggle: (c, on) => {
          const want = on === undefined ? !set.has(c) : Boolean(on);
          if (want) set.add(c);
          else set.delete(c);
          return want;
        },
        contains: c => set.has(c),
      };
    },
    appendChild(child) {
      if (child.parentNode) child.remove();
      child.parentNode = el;
      el.children.push(child);
      return child;
    },
    remove() {
      const p = el.parentNode;
      if (!p) return;
      p.children = p.children.filter(c => c !== el);
      el.parentNode = null;
    },
    replaceChildren() {
      el.replaced += 1;
      for (const c of el.children.slice()) c.remove();
    },
    setAttribute(k, v) { el.attrs[k] = String(v); },
    removeAttribute(k) { delete el.attrs[k]; },
    addEventListener(type, fn) {
      if (!el.listeners.has(type)) el.listeners.set(type, new Set());
      el.listeners.get(type).add(fn);
    },
    removeEventListener(type, fn) { el.listeners.get(type)?.delete(fn); },
    querySelector: () => null,
    querySelectorAll: () => [],
    contains: () => false,
    closest: () => null,
    focus() {},
  };
  return el;
}

function listenerCount(target) {
  let n = 0;
  for (const set of target.listeners.values()) n += set.size;
  return n;
}

function fakeTimers() {
  let seq = 0;
  const pending = new Map();
  return {
    pending,
    setTimeout(fn, ms) {
      seq += 1;
      pending.set(seq, { fn, ms });
      return seq;
    },
    clearTimeout(id) { pending.delete(id); },
    async runAll() {
      const due = [...pending.entries()];
      pending.clear();
      for (const [, t] of due) t.fn();
      for (let i = 0; i < 10; i += 1) await Promise.resolve();
    },
  };
}

function setup({ answers = {}, deps = {}, phone = false } = {}) {
  const win = load();
  const timers = fakeTimers();
  const body = fakeElement('body');
  const doc = fakeElement('document');
  doc.body = body;
  doc.createElement = tag => fakeElement(tag);
  const winTarget = fakeElement('window');
  Object.assign(winTarget, { innerHeight: 800, innerWidth: 1280, scrollY: 0, location: { hash: '#/albums' }, history: { state: null, replaceState() {} }, matchMedia: () => ({ matches: phone }) });
  const hosts = { bar: fakeElement(), inspector: fakeElement(), sheet: fakeElement(), pop: fakeElement(), slab: fakeElement(), toast: fakeElement() };
  const calls = [];
  const reply = (endpoint, params) => {
    calls.push({ endpoint, params });
    const a = answers[endpoint];
    return typeof a === 'function' ? a(params) : Promise.resolve(a || {});
  };
  const client = {
    call: (endpoint, params) => reply(endpoint, params),
    post: (endpoint, params) => reply(endpoint, params),
    callRules: (endpoint, params) => reply(endpoint, params),
    upload: (endpoint, params) => reply(endpoint, params),
    restUrl: endpoint => `/rest/${endpoint}`,
  };
  const stage = fakeElement('main');
  const announced = [];
  const manage = win.OctoManage.createManage({
    doc,
    win: winTarget,
    client,
    hosts,
    esc: s => String(s ?? ''),
    fmtTime: s => String(s),
    toast: () => {},
    announce: text => announced.push(text),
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
    timers,
    ...deps,
  });
  return { win, manage, timers, hosts, body, doc, winTarget, calls, stage, announced };
}

// Lets answered requests and the work after them finish; no clock is involved
async function flush() {
  for (let i = 0; i < 5; i += 1) await new Promise(resolve => setImmediate(resolve));
}

const translateOf = el => Number(/translateY\(([-\d.]+)px\)/.exec(el.style.transform)[1]);

// A list view on a fake page. The view draws its rows into the spacer as HTML; the fake turns
// each row into an element whose height comes from its content, the way a browser lays out a
// row whose title wraps. The spacer starts 200 px below the top of the page.
function listPage({ list, rowHeight, deps = {}, answers = {}, phone = false }) {
  const t = setup({ answers: { ...answers, getLibraryList: list }, deps, phone });
  const make = () => {
    const el = fakeElement('div');
    el.style.setProperty = (k, v) => { el.style[k] = v; };
    return el;
  };
  const parts = {};
  for (const sel of ['[data-m-list]', '[data-m-grid]', '[data-m-headrow]', '[data-m-spacer]', '[data-m-status]', '[data-m-empty]', '[data-m-controls]']) parts[sel] = make();
  const spacer = parts['[data-m-spacer]'];
  const paints = [];
  let html = '';
  Object.defineProperty(spacer, 'innerHTML', {
    get: () => html,
    set(value) {
      html = String(value);
      const starts = [...html.matchAll(/<div class="m-row(?: [^"]*)?"[^>]*>/g)];
      const rows = starts.map((m, k) => {
        const chunk = html.slice(m.index, k + 1 < starts.length ? starts[k + 1].index : html.length);
        const found = /data-m-index="(\d+)"/.exec(m[0]);
        const index = found ? Number(found[1]) : -1;
        const measured = /\sdata-m-measure[\s>]/.test(m[0]);
        const height = measured ? rowHeight(index, chunk) : 44;
        const top = Number(/translateY\(([-\d.]+)px\)/.exec(m[0])[1]);
        return {
          index,
          top,
          chunk,
          style: { transform: `translateY(${top}px)` },
          hasAttribute: name => name === 'data-m-measure' && measured,
          getBoundingClientRect: () => ({ top: 0, height }),
        };
      });
      spacer.children = rows;
      paints.push(rows);
    },
  });
  spacer.getBoundingClientRect = () => ({ top: 200 - t.winTarget.scrollY, height: parseFloat(spacer.style.height) || 0 });
  t.stage.querySelector = sel => parts[sel] || null;
  t.winTarget.scrollBy = (x, y) => { t.winTarget.scrollY += y; };
  t.winTarget.scrollTo = (x, y) => { t.winTarget.scrollY = y; };
  return { ...t, parts, spacer, paints };
}

function songPages(total, { title = i => `Song ${i}` } = {}) {
  return params => {
    const from = Number(params.cursor || 0);
    const items = [];
    for (let i = from; i < Math.min(total, from + 500); i += 1) items.push({ id: `s${i}`, title: title(i), artist: 'Band' });
    return Promise.resolve({ libraryList: { total, items, next: from + 500 < total ? String(from + 500) : null } });
  };
}

test('destroy stops polling, removes run toasts and listeners, and empties every host', async () => {
  const t = setup({ answers: { getManageRun: { manageRun: { state: 'running', total: 3, done: 1 } } } });
  t.manage.startRun('r1', { total: 3, noun: 'songs' });
  assert.equal(t.hosts.toast.children.length, 1);
  assert.equal(t.hosts.toast.children[0].dataset.pinned, 'true');
  await t.timers.runAll();
  assert.equal(t.calls.filter(c => c.endpoint === 'getManageRun').length, 1);
  assert.equal(t.timers.pending.size, 1, 'a running change polls again');
  assert.ok(listenerCount(t.hosts.toast) > 0);
  assert.ok(listenerCount(t.doc) > 0);
  t.body.classList.add('is-selecting');

  t.manage.destroy();

  assert.equal(t.timers.pending.size, 0);
  assert.equal(t.hosts.toast.children.length, 0);
  assert.equal(listenerCount(t.hosts.toast), 0);
  assert.equal(listenerCount(t.doc), 0);
  assert.equal(listenerCount(t.winTarget), 0);
  for (const name of ['bar', 'inspector', 'sheet', 'pop']) assert.equal(t.hosts[name].replaced, 1, name);
  assert.equal(t.body.classList.contains('is-selecting'), false);
  assert.equal(t.manage.runCount(), 0);
});

test('an answer that lands after sign-out adds nothing', async () => {
  let release;
  const t = setup({ answers: { getManageRun: () => new Promise(r => { release = r; }) } });
  t.manage.startRun('r1', { total: 3 });
  await t.timers.runAll();
  t.manage.destroy();
  release({ manageRun: { state: 'done', total: 3, done: 3, changed: 3, undoable: true } });
  for (let i = 0; i < 10; i += 1) await Promise.resolve();
  assert.equal(t.hosts.toast.children.length, 0);
  assert.equal(t.timers.pending.size, 0);
});

test('the end message shows once and Ctrl+Z puts back only a change this tab started', async () => {
  const polls = new Map();
  const t = setup({
    answers: {
      // Each change answers running once, then done
      getManageRun: ({ runId }) => {
        const n = (polls.get(runId) || 0) + 1;
        polls.set(runId, n);
        return Promise.resolve({
          manageRun: n === 1
            ? { state: 'running', total: 3, done: 1 }
            : { state: 'done', total: 3, done: 3, changed: 3, undoable: true },
        });
      },
      manageUndo: { manageRun: { runId: 'u1' } },
    },
  });
  t.manage.startRun('other', { total: 3, mine: false });
  await t.timers.runAll();
  await t.timers.runAll();
  const key = { ctrlKey: true, key: 'z', target: { tagName: 'DIV', closest: () => ({}) } };
  assert.equal(t.manage.handleUndoKey(key), false, "another tab's change is never put back by the key");

  const before = t.announced.length;
  t.manage.startRun('r1', { total: 3 });
  await t.timers.runAll();
  await t.timers.runAll();
  const toastEl = t.hosts.toast.children.find(c => c.dataset.mRun === 'r1');
  assert.match(toastEl.innerHTML, /Changed 3 songs\./);
  assert.match(toastEl.innerHTML, /data-m-run-act="undo"/);
  assert.equal(t.timers.pending.size, 1, 'a finished change stops polling; only its close timer is left');
  assert.deepEqual(t.announced.slice(before), ['Changed 3 songs.'], 'the end of a change is said once');

  const typing = { ctrlKey: true, key: 'z', target: { tagName: 'INPUT', type: 'text', closest: () => ({}) } };
  assert.equal(t.manage.handleUndoKey(typing), false, 'text fields keep their own undo');
  assert.equal(t.manage.handleUndoKey(key), true);
  await Promise.resolve();
  assert.deepEqual(t.calls.filter(c => c.endpoint === 'manageUndo').map(c => c.params.runId), ['r1']);
  t.manage.destroy();
});

test('a registered view mounts in the Library page and its cleanup runs when the route moves on', () => {
  const t = setup();
  const box = fakeElement('div');
  t.stage.querySelector = sel => (sel === '[data-m-mount]' ? box : null);
  let ctx = null;
  let cleaned = 0;
  t.win.OctoManage.registerView('attention', {
    render(c) {
      ctx = c;
      return () => { cleaned += 1; };
    },
  });
  assert.equal(t.manage.hasView('attention'), true);
  assert.equal(t.manage.hasView('wanted'), false);
  assert.equal(t.manage.renderRoute({ name: 'attention' }), true);
  assert.equal(ctx.el, box);
  assert.equal(typeof ctx.setTabCount, 'function');
  assert.equal(typeof ctx.startRun, 'function');
  assert.equal(ctx.signal.aborted, false);
  ctx.setTabCount('attention', 12);
  assert.equal(t.manage.tabCount('attention'), 12);

  t.manage.routeChanged({ name: 'playlists' });
  assert.equal(cleaned, 1);
  assert.equal(ctx.signal.aborted, true);

  assert.equal(t.manage.renderRoute({ name: 'trash' }), true, 'Trash opens through the attention view');
  t.manage.destroy();
  assert.equal(cleaned, 2);
});

test('a 300-character title shows whole and its row is as tall as the wrapped text', async () => {
  const long = 'A very long title that keeps going '.repeat(9).slice(0, 300);
  assert.equal(long.length, 300);
  const page = listPage({
    list: songPages(30, { title: i => (i === 2 ? long : `Song ${i}`) }),
    rowHeight: (i, chunk) => (chunk.includes(long) ? 120 : 48),
  });
  assert.equal(page.manage.renderRoute({ name: 'songs' }), true);
  await flush();
  const rows = page.spacer.children;
  const row = i => rows.find(r => r.index === i);
  assert.ok(row(2).chunk.includes(`>${long}<`), 'the title cell holds the whole title');
  assert.ok(!row(2).chunk.includes('…'), 'nothing is cut short with an ellipsis');
  assert.equal(translateOf(row(2)), 96);
  assert.equal(translateOf(row(3)), 96 + 120, 'the next row starts below the whole title');
  assert.equal(translateOf(row(4)), 96 + 120 + 48);
  assert.match(page.parts['[data-m-status]'].innerHTML, /30 songs/);
  page.manage.destroy();
});

test('scrolling 10,000 rows of different heights keeps the row at the top of the view within 1 px', async () => {
  const TOTAL = 10000;
  const page = listPage({ list: songPages(TOTAL), rowHeight: i => (i % 7 === 3 ? 72 : 48) });
  const win = page.winTarget;
  page.manage.renderRoute({ name: 'songs' });
  await flush();

  // Scrolls to y and lets the frame paint and any page arrive. The row at the top of the view
  // in the first drawing after the scroll must be at the same place on screen afterward.
  let corrected = 0;
  async function scrollTo(y) {
    page.paints.length = 0;
    win.scrollY = y;
    for (const fn of win.listeners.get('scroll') || []) fn();
    await page.timers.runAll();
    await flush();
    const viewTop = y - 200;
    const above = (page.paints[0] || []).filter(r => r.index >= 0 && r.top <= viewTop);
    if (!above.length) return false;
    const a = above[above.length - 1];
    const now = page.spacer.children.find(r => r.index === a.index);
    assert.ok(now, `row ${a.index} is still drawn`);
    const before = a.top - viewTop;
    const after = translateOf(now) - (win.scrollY - 200);
    assert.ok(Math.abs(after - before) <= 1, `row ${a.index} moved ${after - before} px on screen`);
    if (win.scrollY !== y) corrected += 1;
    return true;
  }

  let steps = 0;
  for (; steps < 100; steps += 1) {
    await scrollTo(Math.max(0, parseFloat(page.spacer.style.height) + 200 - 800));
    const last = page.spacer.children[page.spacer.children.length - 1];
    if (last && last.index === TOTAL - 1) break;
  }
  assert.ok(steps < 100, 'the list reached its last row');
  assert.match(page.parts['[data-m-status]'].innerHTML, /10,000 songs/);
  assert.ok(corrected >= 10, 'rows measured on the way down moved the scroll with them');

  // A long jump back into rows that were loaded but never drawn
  const before = corrected;
  assert.ok(await scrollTo(Math.round(parseFloat(page.spacer.style.height) * 0.83)), 'rows are drawn after the jump');
  assert.ok(corrected > before, 'the rows there were measured and the view kept its place');
  page.manage.destroy();
});

test('Play with every match selected queues the first 2,000 of 2,500 and says so', async () => {
  const played = [];
  const toasts = [];
  const page = listPage({
    list: songPages(2500),
    rowHeight: () => 48,
    deps: {
      playTracks: (tracks, at) => played.push({ tracks, at }),
      toast: (text, level) => toasts.push({ text, level }),
    },
  });
  page.manage.renderRoute({ name: 'songs' });
  await flush();
  const grid = page.parts['[data-m-grid]'];
  const key = () => ({ key: 'a', ctrlKey: true, metaKey: false, altKey: false, shiftKey: false, target: grid, preventDefault() {}, stopPropagation() {} });
  for (const fn of grid.listeners.get('keydown')) fn(key());
  for (const fn of grid.listeners.get('keydown')) fn(key());
  assert.equal(page.manage.selectionCount(), 2500, 'Ctrl+A twice selects every match, loaded or not');
  const bar = page.hosts.bar.children[0];
  const before = page.calls.filter(c => c.endpoint === 'getLibraryList').length;
  const play = { target: { closest: s => (s === '[data-m-bar]' ? { dataset: { mBar: 'play' } } : null) } };
  for (const fn of bar.listeners.get('click')) fn(play);
  await flush();
  assert.equal(played.length, 1);
  assert.equal(played[0].tracks.length, 2000);
  assert.equal(played[0].tracks[0].id, 's0');
  assert.equal(played[0].tracks[1999].id, 's1999');
  assert.equal(page.calls.filter(c => c.endpoint === 'getLibraryList').length - before, 4, 'four pages of 500 are read for the queue');
  assert.deepEqual(toasts.map(x => x.text), ['Playing the first 2,000 of 2,500 songs.']);
  page.manage.destroy();
});

// Scrolls the fake page to y and lets the frame paint and any answer land
async function scrollPage(page, y) {
  page.winTarget.scrollY = y;
  for (const fn of page.winTarget.listeners.get('scroll') || []) fn();
  await page.timers.runAll();
  await flush();
}

test('a far page that fails to come back is asked for once, then again only on the next scroll', async () => {
  const TOTAL = 10000;
  const pages = songPages(TOTAL);
  let failing = false;
  let failed = 0;
  // A failing server answers on a later turn, the way a network error does
  const list = params => {
    if (!failing) return pages(params);
    failed += 1;
    return new Promise((resolve, reject) => setImmediate(() => reject(new Error('Server returned HTTP 503'))));
  };
  const page = listPage({ list, rowHeight: () => 48 });
  // destroy in finally: without the fix the reads would go on after a failed assertion
  try {
    page.manage.renderRoute({ name: 'songs' });
    await flush();
    // Down to the last row, so the first pages are given back
    let steps = 0;
    for (; steps < 100; steps += 1) {
      await scrollPage(page, Math.max(0, parseFloat(page.spacer.style.height) + 200 - 800));
      const last = page.spacer.children[page.spacer.children.length - 1];
      if (last && last.index === TOTAL - 1) break;
    }
    assert.ok(steps < 100, 'the list reached its last row');

    failing = true;
    await scrollPage(page, 1000);
    for (let i = 0; i < 10; i += 1) await flush();
    assert.equal(failed, 1, 'one failed read, and no tight loop of reads after it');
    assert.ok(page.spacer.children.some(r => r.chunk.includes('is-skeleton')), 'the rows wait as placeholders');

    await scrollPage(page, 1400);
    for (let i = 0; i < 3; i += 1) await flush();
    assert.equal(failed, 2, 'the next scroll asks once more');
  } finally {
    page.manage.destroy();
  }
});

test('the list lays its rows out again when its own width changes, and stops watching when it leaves', async () => {
  const watches = [];
  class FakeResizeObserver {
    constructor(fn) {
      this.fn = fn;
      this.targets = [];
      this.off = false;
      watches.push(this);
    }
    observe(el) { this.targets.push(el); }
    disconnect() { this.off = true; }
  }
  const page = listPage({ list: songPages(30), rowHeight: () => 48 });
  page.winTarget.ResizeObserver = FakeResizeObserver;
  page.manage.renderRoute({ name: 'songs' });
  await flush();
  assert.equal(watches.length, 1);
  const grid = page.parts['[data-m-grid]'];
  assert.equal(watches[0].targets[0], grid, 'the list watches its own box, not the window');

  const before = page.paints.length;
  watches[0].fn([{ contentRect: { width: 1200 } }]);
  assert.equal(page.paints.length, before, 'the first report is the width the list opened at');
  // The inspector docks beside the list: no window resize, only the list narrows
  grid.clientWidth = 840;
  watches[0].fn([{ contentRect: { width: 840 } }]);
  assert.equal(page.paints.length, before + 1, 'a narrower list draws its rows again');
  watches[0].fn([{ contentRect: { width: 840 } }]);
  assert.equal(page.paints.length, before + 1, 'the same width draws nothing');

  page.manage.routeChanged({ name: 'home' });
  assert.equal(watches[0].off, true, 'leaving the list lets go of the watch');
  page.manage.destroy();
});

test('after a change ends, the selection sends the stamps of the rows read again', async () => {
  let edition = 1;
  const list = params => {
    const from = Number(params.cursor || 0);
    const items = [];
    for (let i = from; i < Math.min(60, from + 500); i += 1) items.push({ id: `s${i}`, title: `Song ${i}`, stamp: `v${edition}-${i}` });
    return Promise.resolve({ libraryList: { total: 60, items, next: null } });
  };
  const sent = [];
  const page = listPage({
    list,
    rowHeight: () => 48,
    answers: {
      getManageRun: { manageRun: { state: 'done', total: 60, done: 60, changed: 60, undoable: true } },
      libraryBulk: params => {
        sent.push(params);
        return Promise.resolve({ libraryBulk: { done: 60, failed: [] } });
      },
    },
  });
  page.manage.renderRoute({ name: 'songs' });
  await flush();
  const grid = page.parts['[data-m-grid]'];
  const key = { key: 'a', ctrlKey: true, metaKey: false, altKey: false, shiftKey: false, target: grid, preventDefault() {}, stopPropagation() {} };
  for (const fn of grid.listeners.get('keydown')) fn(key);
  assert.equal(page.manage.selectionCount(), 60);

  // A change to these songs ends: their files now carry new stamps
  edition = 2;
  page.manage.startRun('r1', { total: 60 });
  await page.timers.runAll();
  await flush();
  assert.equal(page.manage.selectionCount(), 60, 'the selection stays');

  const bar = page.hosts.bar.children[0];
  const heart = { target: { closest: s => (s === '[data-m-bar]' ? { dataset: { mBar: 'heart' } } : null) } };
  for (const fn of bar.listeners.get('click')) fn(heart);
  await flush();
  assert.equal(sent.length, 1);
  const stamps = JSON.parse(JSON.stringify(sent[0].stamps));
  assert.equal(stamps.s0, 'v2-0');
  assert.equal(stamps.s59, 'v2-59', 'past the first 50 too');
  assert.ok(Object.values(stamps).every(v => v.startsWith('v2-')), 'no stamp from before the change is sent');
  page.manage.destroy();
});

test('a change that ends clears a select-all selection, says so once, and offers no action', async () => {
  const page = listPage({
    list: songPages(2500),
    rowHeight: () => 48,
    answers: {
      getManageRun: { manageRun: { state: 'done', total: 300, done: 300, changed: 300, undoable: true } },
    },
  });
  page.manage.renderRoute({ name: 'songs' });
  await flush();
  const grid = page.parts['[data-m-grid]'];
  const key = () => ({ key: 'a', ctrlKey: true, metaKey: false, altKey: false, shiftKey: false, target: grid, preventDefault() {}, stopPropagation() {} });
  for (const fn of grid.listeners.get('keydown')) fn(key());
  for (const fn of grid.listeners.get('keydown')) fn(key());
  assert.equal(page.manage.selectionCount(), 2500, 'every match is selected');
  assert.equal(page.hosts.bar.children.length, 1);

  const before = page.announced.length;
  page.manage.startRun('r1', { total: 300 });
  await page.timers.runAll();
  await flush();
  assert.equal(page.manage.selectionCount(), 0, 'the old count is gone');
  assert.equal(page.hosts.bar.children.length, 0, 'the bar is gone, so no action is offered');
  assert.equal(page.body.classList.contains('is-selecting'), false);
  const said = page.announced.slice(before);
  assert.equal(said.length, 1, `${said}`);
  assert.match(said[0], /^Changed .+\. The list changed, so the selection was cleared\.$/);
  page.manage.destroy();
});

test('outer check cell carries data-m-check and clicking it selects without playing', async () => {
  let played = 0;
  const page = listPage({
    list: songPages(3),
    rowHeight: () => 48,
    deps: { playTracks: () => { played += 1; } },
  });
  page.manage.renderRoute({ name: 'songs' });
  await flush();
  const rowChunk = page.spacer.children[0].chunk;
  assert.match(rowChunk, /<div class="m-cell m-c-check" role="gridcell" data-m-check><span class="m-check"/);
  const grid = page.parts['[data-m-grid]'];
  const outerCell = {
    dataset: { mIndex: '0' },
    closest: sel => (sel === '[data-m-check]' || sel === '[data-m-index]' ? outerCell : null),
  };
  for (const fn of grid.listeners.get('click')) fn({ target: outerCell });
  assert.equal(page.manage.selectionCount(), 1);
  assert.equal(played, 0);
  page.manage.destroy();
});

test('destructive confirmAsk focuses Cancel instead of danger button', async () => {
  const focused = [];
  let mounted = null;
  const page = listPage({
    list: songPages(2),
    rowHeight: () => 48,
    deps: {
      openModal: (_title, _html, onMount) => { mounted = onMount; },
    },
  });
  page.manage.setCapabilities({ octoMode: true, canManage: true });
  page.manage.renderRoute({ name: 'songs' });
  await flush();
  const grid = page.parts['[data-m-grid]'];
  const outerCell = {
    dataset: { mIndex: '0' },
    closest: sel => (sel === '[data-m-check]' || sel === '[data-m-index]' ? outerCell : null),
  };
  for (const fn of grid.listeners.get('click')) fn({ target: outerCell });
  const bar = page.hosts.bar.children[0];
  for (const fn of bar.listeners.get('click')) {
    fn({ target: { closest: s => (s === '[data-m-bar]' ? { dataset: { mBar: 'remove' } } : null) } });
  }
  assert.equal(typeof mounted, 'function');
  const cancelBtn = { focus: () => focused.push('cancel') };
  const dangerBtn = { focus: () => focused.push('danger') };
  const modalBox = fakeElement('div');
  const bodyEl = {
    querySelector: sel => {
      if (sel === '.m-modal') return modalBox;
      if (sel === '[data-m-ask="cancel"]') return cancelBtn;
      if (sel === '[data-m-ask].btn-primary, [data-m-ask].btn-danger') return dangerBtn;
      return null;
    },
  };
  mounted(bodyEl);
  assert.deepEqual(focused, ['cancel']);
  page.manage.destroy();
});

test('Escape clears active selection from .m-bar, .m-controls, and doc.body', async () => {
  const page = listPage({ list: songPages(3), rowHeight: () => 48 });
  page.manage.renderRoute({ name: 'songs' });
  await flush();
  const grid = page.parts['[data-m-grid]'];
  const selectFirst = () => {
    const cell = {
      dataset: { mIndex: '0' },
      closest: sel => (sel === '[data-m-check]' || sel === '[data-m-index]' ? cell : null),
    };
    for (const fn of grid.listeners.get('click')) fn({ target: cell });
  };

  selectFirst();
  assert.equal(page.manage.selectionCount(), 1);
  const bar = page.hosts.bar.children[0];
  const barDone = fakeElement('button');
  bar.contains = node => node === barDone;
  page.doc.activeElement = barDone;
  assert.equal(page.manage.handleEscape({ key: 'Escape' }), true);
  assert.equal(page.manage.selectionCount(), 0);

  selectFirst();
  page.doc.activeElement = page.doc.body;
  assert.equal(page.manage.handleEscape({ key: 'Escape' }), true);
  assert.equal(page.manage.selectionCount(), 0);

  selectFirst();
  const ctrlChild = fakeElement('button');
  page.parts['[data-m-controls]'].contains = node => node === ctrlChild;
  page.doc.activeElement = ctrlChild;
  assert.equal(page.manage.handleEscape({ key: 'Escape' }), true);
  assert.equal(page.manage.selectionCount(), 0);

  selectFirst();
  page.doc.activeElement = fakeElement('button');
  assert.equal(page.manage.handleEscape({ key: 'Escape' }), false);
  assert.equal(page.manage.selectionCount(), 1);
  page.manage.destroy();
});

test('popover traps Tab, restores anchor focus on outside click, and closes via manage.closePop()', async () => {
  const page = listPage({ list: songPages(2), rowHeight: () => 48 });
  page.manage.renderRoute({ name: 'songs' });
  await flush();
  let anchorFocused = 0;
  const anchor = fakeElement('button');
  anchor.dataset = { mOpen: 'more' };
  anchor.focus = () => { anchorFocused += 1; };
  anchor.closest = sel => (sel === '[data-m-open]' ? anchor : null);
  const controls = page.parts['[data-m-controls]'];
  for (const fn of controls.listeners.get('click')) fn({ target: anchor });
  assert.equal(page.hosts.pop.children.length, 1);

  const popEl = page.hosts.pop.children[0];
  const focused = [];
  const firstBtn = { hidden: false, style: {}, focus: () => { page.doc.activeElement = firstBtn; focused.push('first'); } };
  const lastBtn = { hidden: false, style: {}, focus: () => { page.doc.activeElement = lastBtn; focused.push('last'); } };
  popEl.querySelectorAll = () => [firstBtn, lastBtn];
  popEl.contains = node => node === firstBtn || node === lastBtn;

  page.doc.activeElement = lastBtn;
  let prevented = false;
  for (const fn of popEl.listeners.get('keydown')) fn({ key: 'Tab', shiftKey: false, preventDefault: () => { prevented = true; } });
  assert.equal(prevented, true);
  assert.equal(focused.at(-1), 'first');

  prevented = false;
  for (const fn of popEl.listeners.get('keydown')) fn({ key: 'Tab', shiftKey: true, preventDefault: () => { prevented = true; } });
  assert.equal(prevented, true);
  assert.equal(focused.at(-1), 'last');

  for (const fn of page.doc.listeners.get('pointerdown')) fn({ target: fakeElement('div') });
  assert.equal(page.hosts.pop.children.length, 0);
  assert.equal(anchorFocused, 1);

  for (const fn of controls.listeners.get('click')) fn({ target: anchor });
  assert.equal(page.hosts.pop.children.length, 1);
  page.manage.closePop();
  assert.equal(page.hosts.pop.children.length, 0);
  assert.equal(anchorFocused, 1);
  page.manage.destroy();
});

test('Filters popover Clear all enables live after typing and changeFilter announces selection cleared', async () => {
  const page = listPage({ list: songPages(2), rowHeight: () => 48 });
  page.manage.renderRoute({ name: 'songs' });
  await flush();
  const grid = page.parts['[data-m-grid]'];
  const cell = {
    dataset: { mIndex: '0' },
    closest: sel => (sel === '[data-m-check]' || sel === '[data-m-index]' ? cell : null),
  };
  for (const fn of grid.listeners.get('click')) fn({ target: cell });
  assert.equal(page.manage.selectionCount(), 1);

  const anchor = fakeElement('button');
  anchor.dataset = { mOpen: 'filters' };
  anchor.closest = sel => (sel === '[data-m-open]' ? anchor : null);
  const controls = page.parts['[data-m-controls]'];
  for (const fn of controls.listeners.get('click')) fn({ target: anchor });

  const popEl = page.hosts.pop.children[0];
  const clearBtn = { disabled: true };
  popEl.querySelector = sel => (sel === '[data-m-clear-filters]' ? clearBtn : null);
  const beforeAnnounced = page.announced.length;
  for (const fn of popEl.listeners.get('input')) fn({ target: { dataset: { mPopText: '' }, value: 'jazz' } });
  await page.timers.runAll();
  assert.equal(clearBtn.disabled, false);
  assert.ok(page.announced.slice(beforeAnnounced).includes('Selection cleared'));
  page.manage.destroy();
});

test('header search preserves caret position across changeFilter rerender', async () => {
  const page = listPage({ list: songPages(2), rowHeight: () => 48 });
  page.manage.renderRoute({ name: 'songs' });
  await flush();
  const controls = page.parts['[data-m-controls]'];
  const ranges = [];
  const beforeInput = { value: 'live 98', selectionStart: 1, selectionEnd: 1 };
  const afterInput = {
    value: 'live 98',
    focus() { page.doc.activeElement = afterInput; },
    setSelectionRange: (s, e) => ranges.push([s, e]),
  };
  let calls = 0;
  controls.querySelector = sel => {
    if (sel !== '[data-m-text]') return null;
    calls += 1;
    return calls === 1 ? beforeInput : afterInput;
  };
  page.doc.activeElement = beforeInput;
  for (const fn of controls.listeners.get('input')) fn({ target: { dataset: { mText: '' }, value: 'live 98' } });
  await page.timers.runAll();
  assert.deepEqual(ranges, [[1, 1]]);
  page.manage.destroy();
});

test('run toast pauses 10s dismiss on hover or focus and resumes with at least 3s grace', async () => {
  const page = listPage({
    list: songPages(2),
    rowHeight: () => 48,
    answers: {
      getManageRun: { manageRun: { state: 'done', total: 2, done: 2, changed: 2, undoable: true } },
    },
  });
  page.manage.startRun('r1', { total: 2 });
  await page.timers.runAll();
  const toastEl = page.hosts.toast.children.find(c => c.dataset.mRun === 'r1');
  assert.ok(toastEl);
  assert.equal(page.timers.pending.size, 1);

  for (const fn of toastEl.listeners.get('focusin')) fn({});
  assert.equal(page.timers.pending.size, 0);

  for (const fn of toastEl.listeners.get('focusout')) fn({ relatedTarget: null });
  assert.equal(page.timers.pending.size, 1);
  const resumed = [...page.timers.pending.values()][0];
  assert.ok(resumed.ms >= 3000);
  page.manage.destroy();
});

test('run toast re-syncs focus after innerHTML replacement so 10s dismiss still arms', async () => {
  let step = 0;
  const page = listPage({
    list: songPages(2),
    rowHeight: () => 48,
    answers: {
      getManageRun: () => {
        step += 1;
        return Promise.resolve(step === 1
          ? { manageRun: { state: 'running', total: 2, done: 1, changed: 1 } }
          : { manageRun: { state: 'done', total: 2, done: 2, changed: 2, undoable: true } });
      },
    },
  });
  page.manage.startRun('r2', { total: 2 });
  await page.timers.runAll();
  const toastEl = page.hosts.toast.children.find(c => c.dataset.mRun === 'r2');
  const stopBtn = fakeElement('button');
  page.doc.activeElement = stopBtn;
  toastEl.contains = () => false;
  for (const fn of toastEl.listeners.get('focusin')) fn({});

  await page.timers.runAll();
  assert.equal(page.timers.pending.size, 1);
  const dismiss = [...page.timers.pending.values()][0];
  assert.equal(dismiss.ms, 10000);
  page.manage.destroy();
});

test('popover outside click skips anchor focus restore on interactive targets and passes preventScroll on neutral clicks', async () => {
  const page = listPage({ list: songPages(2), rowHeight: () => 48 });
  page.manage.renderRoute({ name: 'songs' });
  await flush();
  const focusCalls = [];
  const anchor = fakeElement('button');
  anchor.dataset = { mOpen: 'more' };
  anchor.focus = opts => focusCalls.push(opts);
  anchor.closest = sel => (sel === '[data-m-open]' ? anchor : null);
  const controls = page.parts['[data-m-controls]'];

  for (const fn of controls.listeners.get('click')) fn({ target: anchor });
  let popEl = page.hosts.pop.children[0];
  const insideBtn = fakeElement('button');
  popEl.contains = node => node === insideBtn;
  page.doc.activeElement = insideBtn;
  const otherBtn = fakeElement('button');
  otherBtn.closest = sel => (sel.includes('button') ? otherBtn : null);
  for (const fn of page.doc.listeners.get('pointerdown')) fn({ target: otherBtn });
  assert.equal(page.hosts.pop.children.length, 0);
  assert.equal(focusCalls.length, 0);

  for (const fn of controls.listeners.get('click')) fn({ target: anchor });
  popEl = page.hosts.pop.children[0];
  popEl.contains = node => node === insideBtn;
  page.doc.activeElement = insideBtn;
  for (const fn of page.doc.listeners.get('pointerdown')) fn({ target: fakeElement('div') });
  assert.equal(page.hosts.pop.children.length, 0);
  assert.deepEqual(JSON.parse(JSON.stringify(focusCalls)), [{ preventScroll: true }]);
  page.manage.destroy();
});

test('Escape does not clear selection when focus is inside an input, select, textarea, or contenteditable control', async () => {
  const page = listPage({ list: songPages(2), rowHeight: () => 48 });
  page.manage.renderRoute({ name: 'songs' });
  await flush();
  const grid = page.parts['[data-m-grid]'];
  const cell = {
    dataset: { mIndex: '0' },
    closest: sel => (sel === '[data-m-check]' || sel === '[data-m-index]' ? cell : null),
  };
  for (const fn of grid.listeners.get('click')) fn({ target: cell });
  assert.equal(page.manage.selectionCount(), 1);

  const controls = page.parts['[data-m-controls]'];
  for (const el of [fakeElement('input'), fakeElement('select'), fakeElement('textarea'), Object.assign(fakeElement('div'), { isContentEditable: true })]) {
    controls.contains = node => node === el;
    page.doc.activeElement = el;
    assert.equal(page.manage.handleEscape({ key: 'Escape' }), false);
    assert.equal(page.manage.selectionCount(), 1);
  }
  page.manage.destroy();
});

test('perHash list memory acts as a 16-entry LRU evicting the least recently used list key', async () => {
  const page = listPage({ list: songPages(2), rowHeight: () => 48 });
  const core = page.win.OctoManageCore;
  const routeFor = i => ({
    name: 'songs',
    state: core.encodeState({
      text: `filter-${i}`,
    }),
  });
  const selectFirst = () => {
    const grid = page.parts['[data-m-grid]'];
    const cell = {
      dataset: { mIndex: '0' },
      closest: sel => (sel === '[data-m-check]' || sel === '[data-m-index]' ? cell : null),
    };
    for (const fn of grid.listeners.get('click')) fn({ target: cell });
  };

  page.manage.renderRoute(routeFor(0));
  await flush();
  selectFirst();
  assert.equal(page.manage.selectionCount(), 1);

  page.manage.renderRoute(routeFor(1));
  await flush();
  selectFirst();
  assert.equal(page.manage.selectionCount(), 1);

  page.manage.renderRoute(routeFor(0));
  await flush();
  assert.equal(page.manage.selectionCount(), 1);

  for (let i = 2; i <= 16; i += 1) {
    page.manage.renderRoute(routeFor(i));
    await flush();
  }

  page.manage.renderRoute(routeFor(0));
  await flush();
  assert.equal(page.manage.selectionCount(), 1);

  page.manage.renderRoute(routeFor(1));
  await flush();
  assert.equal(page.manage.selectionCount(), 0);
  page.manage.destroy();
});

test('manage rows and cards expose per-item menu triggers, contextmenu opens single and multi-selection menus, and Shift+Right-Click passes through', async () => {
  const opened = [];
  const playNextCalls = [];
  const enqueueCalls = [];
  const page = listPage({
    list: songPages(4),
    rowHeight: () => 48,
    deps: {
      openItemMenu: opts => opened.push(opts),
      playNextItems: (kind, items) => playNextCalls.push({ kind, ids: items.map(x => x.id) }),
      enqueueItems: (kind, items) => enqueueCalls.push({ kind, ids: items.map(x => x.id) }),
    },
  });
  page.manage.setCapabilities({ state: 'ok', octoMode: true, canManage: true, hasWanted: false, isAdmin: true });
  page.manage.renderRoute({ name: 'songs' });
  await flush();

  assert.match(page.parts['[data-m-list]'].style['--m-cols'], /\s76px$/);
  assert.match(page.spacer.innerHTML, /class="icon-btn icon-btn-sm m-row-menu" data-m-row-menu="0"/);

  const grid = page.parts['[data-m-grid]'];
  const row0 = {
    dataset: { mIndex: '0' },
    closest: sel => (sel === '[data-m-index]' ? row0 : null),
  };
  let prevented = false;
  for (const fn of grid.listeners.get('contextmenu')) {
    fn({ shiftKey: true, target: row0, clientX: 50, clientY: 60, preventDefault: () => { prevented = true; } });
  }
  assert.equal(prevented, false);
  assert.equal(opened.length, 0);

  for (const fn of grid.listeners.get('contextmenu')) {
    fn({ shiftKey: false, target: row0, clientX: 120, clientY: 140, preventDefault: () => { prevented = true; } });
  }
  assert.equal(prevented, true);
  assert.equal(opened.length, 1);
  assert.equal(opened[0].kind, 'song');
  assert.equal(opened[0].item.id, 's0');
  assert.equal(opened[0].isMultiSelection, false);
  assert.deepEqual(JSON.parse(JSON.stringify(opened[0].anchor)), { x: 120, y: 140 });
  opened[0].onPlayNext();
  opened[0].onAddToQueue();
  assert.deepEqual(JSON.parse(JSON.stringify(playNextCalls)), [{ kind: 'song', ids: ['s0'] }]);
  assert.deepEqual(JSON.parse(JSON.stringify(enqueueCalls)), [{ kind: 'song', ids: ['s0'] }]);

  const menuBtn = {
    dataset: { mRowMenu: '1' },
    getBoundingClientRect: () => ({ left: 400, top: 90, right: 432, bottom: 122, width: 32, height: 32 }),
    closest: sel => (sel === '[data-m-row-menu]' ? menuBtn : null),
  };
  let stopped = false;
  for (const fn of grid.listeners.get('click')) {
    fn({ target: menuBtn, stopPropagation: () => { stopped = true; } });
  }
  assert.equal(stopped, true);
  assert.equal(opened.length, 2);
  assert.equal(opened[1].item.id, 's1');
  assert.equal(opened[1].anchor.left, 400);

  const pickRow = idx => {
    const c = {
      dataset: { mIndex: String(idx) },
      closest: sel => (sel === '[data-m-check]' || sel === '[data-m-index]' ? c : null),
    };
    for (const fn of grid.listeners.get('click')) fn({ target: c });
  };
  pickRow(0);
  pickRow(1);
  assert.equal(page.manage.selectionCount(), 2);

  for (const fn of grid.listeners.get('contextmenu')) {
    fn({ shiftKey: false, target: row0, clientX: 200, clientY: 210, preventDefault: () => {} });
  }
  assert.equal(opened.length, 3);
  assert.equal(opened[2].isMultiSelection, true);
  assert.equal(opened[2].count, 2);
  assert.deepEqual(JSON.parse(JSON.stringify(opened[2].ids)), ['s0', 's1']);

  const row2 = {
    dataset: { mIndex: '2' },
    closest: sel => (sel === '[data-m-index]' ? row2 : null),
  };
  for (const fn of grid.listeners.get('contextmenu')) {
    fn({ shiftKey: false, target: row2, clientX: 220, clientY: 230, preventDefault: () => {} });
  }
  assert.equal(opened.length, 4);
  assert.equal(opened[3].isMultiSelection, false);
  assert.equal(opened[3].item.id, 's2');
  assert.equal(page.manage.selectionCount(), 2);

  const controls = page.parts['[data-m-controls]'];
  const gridBtn = {
    dataset: { mView: 'grid' },
    closest: sel => (sel === '[data-m-view]' ? gridBtn : null),
  };
  for (const fn of controls.listeners.get('click')) fn({ target: gridBtn });
  assert.match(page.spacer.innerHTML, /class="m-card-menu" data-m-row-menu="0"/);
  page.manage.destroy();
});

test('toolbar Select button renders for managers, toggles select mode, and clears active selection', async () => {
  const page = listPage({ list: songPages(3), rowHeight: () => 48 });
  page.manage.setCapabilities({ state: 'ok', octoMode: true, canManage: false, hasWanted: false, isAdmin: false });
  page.manage.renderRoute({ name: 'songs' });
  await flush();
  const controls = page.parts['[data-m-controls]'];
  assert.doesNotMatch(controls.innerHTML, /data-m-toggle-select/);

  page.manage.setCapabilities({ state: 'ok', octoMode: true, canManage: true, hasWanted: false, isAdmin: true });
  page.manage.renderRoute({ name: 'songs' });
  await flush();
  assert.match(controls.innerHTML, /data-m-toggle-select/);

  const listEl = page.parts['[data-m-list]'];
  const selectBtn = fakeElement('button');
  selectBtn.closest = sel => (sel === '[data-m-toggle-select]' ? selectBtn : null);
  controls.querySelector = sel => (sel === '[data-m-toggle-select]' ? selectBtn : null);

  for (const fn of controls.listeners.get('click')) fn({ target: selectBtn });
  assert.equal(listEl.classList.contains('is-select-mode'), true);
  assert.equal(selectBtn.classList.contains('is-active'), true);
  assert.equal(selectBtn.attrs['aria-pressed'], 'true');

  for (const fn of controls.listeners.get('click')) fn({ target: selectBtn });
  assert.equal(listEl.classList.contains('is-select-mode'), false);
  assert.equal(selectBtn.classList.contains('is-active'), false);
  assert.equal(selectBtn.attrs['aria-pressed'], 'false');
  page.manage.destroy();
});

test('exported buildSingleTarget, openInspector, splitTarget, and removeTarget operate standalone outside list views', async () => {
  const inspectorCalls = [];
  const modalActions = [];
  const t = setup({
    answers: {
      manageRemove: { manageRun: { runId: 'run-trash-1' } },
      getManageRun: { manageRun: { state: 'done', total: 1, done: 1, changed: 1, undoable: true } },
    },
    deps: {
      openModal: (title, html, onMount) => {
        modalActions.push({ title, html });
        const bodyEl = fakeElement('div');
        const modalWrap = fakeElement('div');
        bodyEl.querySelector = sel => (sel === '.m-modal' ? modalWrap : null);
        if (onMount) onMount(bodyEl);
        const goBtn = { dataset: { mAsk: 'go' }, closest: s => (s === '[data-m-ask]' ? goBtn : null) };
        for (const fn of modalWrap.listeners.get('click') || []) fn({ target: goBtn });
      },
    },
  });
  t.win.OctoManageInspector = {
    createInspector: () => ({
      open: target => inspectorCalls.push({ op: 'open', target }),
      openSplit: ids => inspectorCalls.push({ op: 'split', ids }),
      openMerge: () => {},
      close: () => {},
      refresh: () => {},
      isOpen: () => false,
      isSheetOpen: () => false,
      hasUnsaved: () => false,
      handleEscape: () => false,
      destroy: () => {},
    }),
  };

  const target = t.manage.buildSingleTarget('song', { id: 's-99', title: 'Glass', stamp: 'st-1' });
  assert.deepEqual(JSON.parse(JSON.stringify(target)), {
    kind: 'song',
    ids: ['s-99'],
    items: [{ id: 's-99', title: 'Glass', stamp: 'st-1' }],
    count: 1,
    selection: { mode: 'ids', ids: ['s-99'], stamps: { 's-99': 'st-1' } },
  });

  assert.equal(t.manage.openInspector(target), false);
  assert.equal(t.manage.splitTarget(target), false);
  assert.equal(await t.manage.removeTarget(target), false);

  t.manage.setCapabilities({ state: 'ok', octoMode: true, canManage: true, hasWanted: false, isAdmin: true });
  assert.equal(t.manage.openInspector({ ...target, focus: 'cover' }), true);
  assert.equal(inspectorCalls[0].op, 'open');
  assert.equal(inspectorCalls[0].target.focus, 'cover');

  assert.equal(t.manage.splitTarget(target), true);
  assert.deepEqual(JSON.parse(JSON.stringify(inspectorCalls[1])), { op: 'split', ids: ['s-99'] });

  assert.equal(await t.manage.removeTarget(target), true);
  assert.equal(modalActions.length, 1);
  assert.match(modalActions[0].title, /Move 1 song to the library's trash\?/);
  assert.equal(t.calls.some(c => c.endpoint === 'manageRemove' && c.params.kind === 'song'), true);
  assert.equal(t.hosts.toast.children.length, 1);
  t.manage.destroy();
});

test('Shift-clicking a checkbox or row selects contiguous range from lastAnchorId and clears anchor on clearSelection or route change', async () => {
  const page = listPage({ list: songPages(6), rowHeight: () => 48 });
  page.manage.setCapabilities({ state: 'ok', octoMode: true, canManage: true, hasWanted: false, isAdmin: true });
  page.manage.renderRoute({ name: 'songs' });
  await flush();

  const grid = page.parts['[data-m-grid]'];
  const clickCheck = (idx, shiftKey = false) => {
    const cell = {
      dataset: { mIndex: String(idx) },
      closest: sel => (sel === '[data-m-check]' || sel === '[data-m-index]' ? cell : null),
    };
    for (const fn of grid.listeners.get('click')) fn({ target: cell, shiftKey });
  };
  const clickRow = (idx, shiftKey = false) => {
    const row = {
      dataset: { mIndex: String(idx) },
      closest: sel => (sel === '[data-m-index]' ? row : null),
    };
    for (const fn of grid.listeners.get('click')) fn({ target: row, shiftKey });
  };

  clickCheck(1, false);
  assert.equal(page.manage.selectionCount(), 1);
  clickCheck(4, true);
  assert.equal(page.manage.selectionCount(), 4);
  assert.match(page.spacer.innerHTML, /data-m-id="s1"[^>]*aria-selected="true"|aria-selected="true"[^>]*data-m-id="s1"/);
  assert.match(page.spacer.innerHTML, /data-m-id="s2"[^>]*aria-selected="true"|aria-selected="true"[^>]*data-m-id="s2"/);
  assert.match(page.spacer.innerHTML, /data-m-id="s3"[^>]*aria-selected="true"|aria-selected="true"[^>]*data-m-id="s3"/);
  assert.match(page.spacer.innerHTML, /data-m-id="s4"[^>]*aria-selected="true"|aria-selected="true"[^>]*data-m-id="s4"/);
  assert.match(page.spacer.innerHTML, /data-m-id="s0"[^>]*aria-selected="false"|aria-selected="false"[^>]*data-m-id="s0"/);

  const doneBtn = { dataset: { mBar: 'done' }, closest: sel => (sel === '[data-m-bar]' ? doneBtn : null) };
  for (const fn of page.hosts.bar.children[0].listeners.get('click')) fn({ target: doneBtn });
  assert.equal(page.manage.selectionCount(), 0);

  clickRow(4, false);
  clickCheck(2, true);
  assert.equal(page.manage.selectionCount(), 3);

  page.manage.renderRoute({ name: 'albums' });
  await flush();
  assert.equal(page.manage.selectionCount(), 0);
  page.manage.destroy();
});

test('Shift-click suppresses text selection on mousedown/click, manage.css disables row/card user-select, and evicted anchor falls back to target row', async () => {
  const manageCss = readFileSync(path.join(playerDir, 'manage.css'), 'utf8');
  assert.match(manageCss, /\.m-row,\s*\.m-card\s*\{[^}]*user-select:\s*none;/);

  const TOTAL = 10000;
  let clearedRanges = 0;
  const page = listPage({ list: songPages(TOTAL), rowHeight: () => 48 });
  page.winTarget.getSelection = () => ({
    removeAllRanges() { clearedRanges += 1; },
  });
  page.manage.setCapabilities({ state: 'ok', octoMode: true, canManage: true, hasWanted: false, isAdmin: true });
  page.manage.renderRoute({ name: 'songs' });
  await flush();

  const grid = page.parts['[data-m-grid]'];
  const makeRowTarget = idx => {
    const cell = {
      dataset: { mIndex: String(idx) },
      closest: sel => (sel === '[data-m-check]' || sel === '[data-m-index]' ? cell : null),
    };
    return cell;
  };

  let shiftDownPrevented = false;
  for (const fn of grid.listeners.get('mousedown') || []) {
    fn({ shiftKey: true, target: makeRowTarget(1), preventDefault() { shiftDownPrevented = true; } });
  }
  assert.equal(shiftDownPrevented, true);

  let plainDownPrevented = false;
  for (const fn of grid.listeners.get('mousedown') || []) {
    fn({ shiftKey: false, target: makeRowTarget(1), preventDefault() { plainDownPrevented = true; } });
  }
  assert.equal(plainDownPrevented, false);

  let outsideShiftPrevented = false;
  for (const fn of grid.listeners.get('mousedown') || []) {
    fn({ shiftKey: true, target: { closest: () => null }, preventDefault() { outsideShiftPrevented = true; } });
  }
  assert.equal(outsideShiftPrevented, false);

  for (const fn of grid.listeners.get('click')) fn({ target: makeRowTarget(2), shiftKey: false });
  assert.equal(page.manage.selectionCount(), 1);

  let steps = 0;
  for (; steps < 100; steps += 1) {
    await scrollPage(page, Math.max(0, parseFloat(page.spacer.style.height) + 200 - 800));
    const last = page.spacer.children[page.spacer.children.length - 1];
    if (last && last.index === TOTAL - 1) break;
  }
  assert.ok(steps < 100);

  const visibleIdx = page.spacer.children.find(r => r.index >= TOTAL - 20)?.index;
  assert.ok(Number.isInteger(visibleIdx));

  clearedRanges = 0;
  for (const fn of grid.listeners.get('click')) fn({ target: makeRowTarget(visibleIdx), shiftKey: true });
  assert.equal(clearedRanges, 1);
  assert.equal(page.manage.selectionCount(), 2);

  const nextIdx = Math.min(TOTAL - 1, visibleIdx + 2);
  for (const fn of grid.listeners.get('click')) fn({ target: makeRowTarget(nextIdx), shiftKey: true });
  assert.equal(clearedRanges, 2);
  assert.equal(page.manage.selectionCount(), 2 + (nextIdx - visibleIdx));

  page.manage.destroy();
});

test('a list opened fresh starts at its top, and coming back reads on until the person\'s place is there', async () => {
  let returnTo = 0;
  const page = listPage({ list: songPages(10000), rowHeight: () => 48, deps: { returnScroll: () => returnTo } });
  Object.defineProperty(page.doc, 'documentElement', { value: { get scrollHeight() { return 200 + (parseFloat(page.spacer.style.height) || 0); } } });
  const scrolls = [];
  page.winTarget.scrollTo = (x, y) => { scrolls.push(y); page.winTarget.scrollY = y; };
  const settle = async () => { for (let i = 0; i < 60; i += 1) { await page.timers.runAll(); await flush(); } };
  try {
    page.manage.renderRoute({ name: 'songs' });
    await settle();
    page.winTarget.scrollY = 9000;
    page.manage.renderRoute({ name: 'albums' });
    page.winTarget.scrollY = 0;
    page.manage.renderRoute({ name: 'songs' });
    await settle();
    assert.deepEqual(scrolls, [], 'opened again from the menu');

    page.manage.renderRoute({ name: 'albums' });
    returnTo = 300000;
    page.manage.renderRoute({ name: 'songs' });
    await settle();
    assert.deepEqual(scrolls, [300000], 'row 6,000 and more, past the pages the list keeps');

    page.manage.renderRoute({ name: 'albums' });
    page.manage.renderRoute({ name: 'songs' });
    returnTo = 0;
    await settle();
    assert.deepEqual(scrolls, [300000], 'the person scrolled on their own while it came back');
  } finally {
    page.manage.destroy();
  }
});

test('a phone song row is cover, title, length and dots; the liked mark and the playing song show without a redraw of the list', async () => {
  const page = listPage({
    phone: true,
    list: () => Promise.resolve({ libraryList: { total: 2, items: [{ id: 's0', title: 'Redbone', artist: 'Band', duration: 326, starred: '2026-01-01' }, { id: 's1', title: 'Stan', artist: 'Band', duration: 404 }], next: null } }),
    rowHeight: () => 58,
    deps: { nowPlaying: () => ({ id: 's1', playing: true }) },
  });
  page.manage.renderRoute({ name: 'songs' });
  await flush();
  const rows = () => page.paints.at(-1).map(r => r.chunk);
  assert.match(rows()[0], /m-two-sub"><svg class="ic track-loved is-on"/);
  assert.match(rows()[0], /m-c-len" role="gridcell">326</);
  assert.doesNotMatch(rows().join(''), /data-m-play/, 'a tap on the row plays it');
  assert.equal((rows().join('').match(/data-m-row-menu/g) || []).length, 2);
  assert.match(rows()[1], /class="m-row is-two is-playing"/);
  assert.doesNotMatch(rows()[1], /track-loved/);
  page.manage.songStarred(new Set(['s1']), '2026-02-02');
  assert.match(rows()[1], /track-loved is-on/);
  page.manage.songStarred(new Set(['s1']), undefined);
  assert.doesNotMatch(rows()[1], /track-loved/);
  page.manage.destroy();
});

test('desktop songs table defaults album art ON with CSP-safe fallback, playing overlay, and inline bars when toggled OFF', async () => {
  const store = new Map();
  const page = listPage({
    list: () => Promise.resolve({
      libraryList: {
        total: 2,
        items: [
          { id: 's1', title: 'Midnight Drift', artist: 'Kestrel', album: 'Solar', duration: 244, coverArt: 'cov-1' },
          { id: 's2', title: 'No Cover Track', artist: 'Field Notes', album: 'Demos', duration: 164 },
        ],
        next: null,
      },
    }),
    rowHeight: () => 52,
    deps: {
      coverArtUrl: (id, size) => `/rest/getCoverArt?id=${id}&size=${size}`,
      nowPlaying: () => ({ id: 's1', playing: true }),
    },
  });
  page.winTarget.localStorage = {
    getItem: k => (store.has(k) ? store.get(k) : null),
    setItem: (k, v) => store.set(k, String(v)),
  };
  page.manage.renderRoute({ name: 'songs' });
  await flush();

  const listEl = page.parts['[data-m-list]'];
  assert.equal(listEl.dataset.mArt, 'on', 'album art is ON by default');
  const rows = page.paints.at(-1).map(r => r.chunk);
  assert.match(rows[0], /class="m-row[^"]* is-playing"/);
  assert.match(rows[0], /class="m-row-art"/);
  assert.match(rows[0], /data-art-img="1"/);
  assert.match(rows[0], /class="art-fallback"/);
  assert.match(rows[0], /class="ic ic-pause"/);
  assert.doesNotMatch(rows[0], /onerror=/i, 'CSP-safe: zero inline onerror handlers');
  assert.match(rows[1], /class="art-fallback"/);
  assert.doesNotMatch(rows[1], /<img /, 'missing cover renders fallback without empty img');

  // Toggle album art OFF via Columns popover -> inline equalizer remains on playing row
  const opener = { dataset: { mOpen: 'columns' }, setAttribute() {}, closest: sel => (sel === '[data-m-open]' ? opener : null) };
  for (const fn of page.parts['[data-m-controls]'].listeners.get('click') || []) fn({ target: opener });
  const popEl = page.hosts.pop.children.at(-1);
  assert.ok(popEl, 'columns popover mounted');
  assert.match(popEl.innerHTML, /data-m-art checked/);
  for (const fn of popEl.listeners.get('change') || []) fn({ target: { dataset: { mArt: '' }, checked: false } });
  assert.equal(listEl.dataset.mArt, 'off');
  const offRows = page.paints.at(-1).map(r => r.chunk);
  assert.doesNotMatch(offRows[0], /class="m-row-art"/);
  assert.match(offRows[0], /class="m-row-now-inline"/, 'playing equalizer stays visible when art is OFF');
  assert.equal(JSON.parse(store.get('octo.manage.tablePrefs.v1')).art.song, false);
  page.manage.destroy();
});

test('column resize drag adjusts adjacent pair, cancels on Escape without clearing selection, suppresses sort click, and resets on dblclick', async () => {
  const store = new Map();
  const page = listPage({ list: songPages(5), rowHeight: () => 52 });
  page.winTarget.localStorage = {
    getItem: k => (store.has(k) ? store.get(k) : null),
    setItem: (k, v) => store.set(k, String(v)),
  };
  page.parts['[data-m-grid]'].clientWidth = 1000;
  page.parts['[data-m-headrow]'].querySelector = sel => {
    if (sel === '[data-m-col-cell="title"]') return { getBoundingClientRect: () => ({ width: 320 }) };
    if (sel === '[data-m-col-cell="artist"]') return { getBoundingClientRect: () => ({ width: 220 }) };
    return null;
  };
  page.manage.renderRoute({ name: 'songs' });
  await flush();

  const headHtml = page.parts['[data-m-headrow]'].innerHTML;
  assert.match(headHtml, /data-m-resize="title"/);
  assert.match(headHtml, /role="checkbox" aria-checked="false"/);
  assert.doesNotMatch(headHtml, /data-m-resize="duration"/, 'last column omits trailing divider');

  const grid = page.parts['[data-m-grid]'];
  const listEl = page.parts['[data-m-list]'];
  const handle = {
    dataset: { mResize: 'title' },
    classList: { add() {}, remove() {} },
    setAttribute() {},
    closest: sel => (sel === '[data-m-resize]' ? handle : null),
  };

  // Sub-threshold 1px micro-move must not dirty colWidths or save
  for (const fn of grid.listeners.get('pointerdown') || []) fn({ button: 0, clientX: 300, target: handle, preventDefault() {}, stopPropagation() {} });
  for (const fn of page.winTarget.listeners.get('pointermove') || []) fn({ clientX: 301 });
  for (const fn of page.winTarget.listeners.get('pointerup') || []) fn({});
  assert.equal(store.get('octo.manage.tablePrefs.v1'), undefined, '1px tremor does not persist or lock columns');

  // Drag title +80px -> artist shrinks -80px, persists on pointerup, suppresses next sort click
  for (const fn of grid.listeners.get('pointerdown') || []) fn({ button: 0, clientX: 300, target: handle, preventDefault() {}, stopPropagation() {} });
  for (const fn of page.winTarget.listeners.get('pointermove') || []) fn({ clientX: 380 });
  assert.match(listEl.style['--m-cols'], /^44px 400px 140px /);
  for (const fn of page.winTarget.listeners.get('pointerup') || []) fn({});
  const saved = JSON.parse(store.get('octo.manage.tablePrefs.v1'));
  assert.equal(saved.widths.song.title, 400);
  assert.equal(saved.widths.song.artist, 140);

  // Immediate click after drag is suppressed (must not trigger sort)
  const sortCallsBefore = page.calls.length;
  const sortTarget = { dataset: { mSortcol: 'title' }, closest: sel => (sel === '[data-m-sortcol]' ? sortTarget : null) };
  for (const fn of grid.listeners.get('click') || []) fn({ target: sortTarget, preventDefault() {}, stopPropagation() {} });
  assert.equal(page.calls.length, sortCallsBefore, 'sort click suppressed immediately after resize');

  // Start second drag and press Escape -> restores previous widths without clearing selection
  const row0 = { dataset: { mIndex: '0' }, closest: sel => (sel === '[data-m-index]' || sel === '[data-m-check]' ? row0 : null) };
  await page.timers.runAll();
  for (const fn of grid.listeners.get('click') || []) fn({ target: row0 });
  assert.equal(page.manage.selectionCount(), 1);
  for (const fn of grid.listeners.get('pointerdown') || []) fn({ button: 0, clientX: 400, target: handle, preventDefault() {}, stopPropagation() {} });
  for (const fn of page.winTarget.listeners.get('pointermove') || []) fn({ clientX: 440 });
  assert.equal(page.manage.handleEscape({}), true);
  assert.equal(page.manage.selectionCount(), 1, 'Escape during resize keeps row selection intact');
  assert.match(listEl.style['--m-cols'], /^44px 400px 140px /);

  // Double-click resets that column width back to default
  for (const fn of grid.listeners.get('dblclick') || []) fn({ target: handle, preventDefault() {}, stopPropagation() {} });
  assert.equal(JSON.parse(store.get('octo.manage.tablePrefs.v1')).widths.song.title, undefined);

  // Keyboard ArrowRight steps column width and Backspace resets it
  for (const fn of grid.listeners.get('keydown') || []) fn({ key: 'ArrowRight', target: handle, preventDefault() {}, stopPropagation() {} });
  assert.equal(JSON.parse(store.get('octo.manage.tablePrefs.v1')).widths.song.title, 336);
  for (const fn of grid.listeners.get('keydown') || []) fn({ key: 'Backspace', target: handle, preventDefault() {}, stopPropagation() {} });
  assert.equal(JSON.parse(store.get('octo.manage.tablePrefs.v1')).widths.song.title, undefined);
  page.manage.destroy();
});

test('clicking active playing song artwork toggles play/pause instead of restarting, and Escape exits empty Select mode', async () => {
  let toggleHits = 0;
  let playTrackHits = 0;
  const page = listPage({
    list: songPages(3),
    rowHeight: () => 52,
    deps: {
      nowPlaying: () => ({ id: 's0', playing: true }),
      togglePlayPause: () => { toggleHits += 1; },
      playTracks: () => { playTrackHits += 1; },
    },
  });
  page.manage.renderRoute({ name: 'songs' });
  await flush();

  const grid = page.parts['[data-m-grid]'];
  const artPlay = { dataset: { mArtPlay: '0' }, closest: sel => (sel === '[data-m-art-play]' ? artPlay : null) };
  for (const fn of grid.listeners.get('click') || []) fn({ target: artPlay });
  assert.equal(toggleHits, 1, 'clicking active song art toggles play/pause');
  assert.equal(playTrackHits, 0, 'does not restart track or overwrite queue');

  // Enter Select mode with 0 items selected, then press Escape -> exits cleanly
  const selToggle = { dataset: { mToggleSelect: '' }, closest: sel => (sel === '[data-m-toggle-select]' ? selToggle : null) };
  for (const fn of page.parts['[data-m-controls]'].listeners.get('click') || []) fn({ target: selToggle });
  page.doc.activeElement = grid;
  assert.equal(page.parts['[data-m-list]'].classList.contains('is-select-mode'), true);
  assert.equal(page.manage.handleEscape({}), true, 'Escape exits empty Select mode');
  assert.equal(page.parts['[data-m-list]'].classList.contains('is-select-mode'), false);
  page.manage.destroy();
});
