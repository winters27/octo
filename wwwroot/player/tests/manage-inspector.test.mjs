// Library tools inspector (manage-inspector.js):
//   node --test octo/wwwroot/player/tests/manage-inspector.test.mjs

import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import vm from 'node:vm';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const here = path.dirname(fileURLToPath(import.meta.url));
const playerDir = path.resolve(here, '..');

function load() {
  const sandbox = { window: {}, console, AbortController, setTimeout, clearTimeout, TextEncoder, TextDecoder };
  vm.createContext(sandbox);
  for (const file of ['manage-core.js', 'manage-inspector.js']) {
    vm.runInContext(readFileSync(path.join(playerDir, file), 'utf8'), sandbox, { filename: file });
  }
  return sandbox.window;
}

function classes() {
  const set = new Set();
  return {
    set,
    api: {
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
  };
}

function fakeElement() {
  const cls = classes();
  const listeners = new Map();
  let html = '';
  const el = {
    classes: cls.set,
    classList: cls.api,
    dataset: {},
    attrs: {},
    children: [],
    parentNode: null,
    renders: 0,
    // the elements querySelector answers, by selector, set by each test
    found: {},
    foundAll: {},
    listeners,
    get innerHTML() { return html; },
    set innerHTML(v) {
      html = String(v);
      el.renders += 1;
    },
    setAttribute(k, v) { el.attrs[k] = String(v); },
    appendChild(child) {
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
    addEventListener(type, fn) {
      if (!listeners.has(type)) listeners.set(type, new Set());
      listeners.get(type).add(fn);
    },
    removeEventListener(type, fn) { listeners.get(type)?.delete(fn); },
    fire(type, ev) { for (const fn of listeners.get(type) || []) fn(ev); },
    querySelector: sel => el.found[sel] || null,
    querySelectorAll: sel => el.foundAll[sel] || [],
    contains: () => true,
    focus() {},
  };
  return el;
}

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

async function flush() {
  for (let i = 0; i < 5; i += 1) await new Promise(resolve => setImmediate(resolve));
}

function setup({ width = 1400, api = {}, ask = 'keep' } = {}) {
  const win = load();
  const host = fakeElement();
  const body = fakeElement();
  const created = [];
  const doc = {
    body,
    activeElement: null,
    createElement: () => {
      const el = fakeElement();
      created.push(el);
      return el;
    },
    contains: () => true,
  };
  const winTarget = fakeElement();
  winTarget.innerWidth = width;
  const revoked = [];
  winTarget.URL = { createObjectURL: () => 'blob:1', revokeObjectURL: url => revoked.push(url) };
  const calls = [];
  const runs = [];
  const asked = [];
  const record = (name, answer) => (...args) => {
    calls.push({ name, args });
    return typeof answer === 'function' ? answer(...args) : Promise.resolve(answer);
  };
  const fakeApi = {
    item: record('item', id => Promise.resolve({ id, tags: { title: `Song ${id}`, genre: ['Pop'] }, stamp: `v1-${id}` })),
    edit: record('edit', 'run-1'),
    lookup: record('lookup', []),
    applyMatch: record('applyMatch', 'run-2'),
    findCovers: record('findCovers', []),
    candidateUrl: () => '',
    setCoverFile: record('setCoverFile', 'run-3'),
    setCoverCandidate: record('setCoverCandidate', 'run-4'),
    removeCover: record('removeCover', 'run-5'),
    setArtistImage: record('setArtistImage', 'run-6'),
    removeArtistImage: record('removeArtistImage', 'run-7'),
    stage: record('stage', {}),
    ...api,
  };
  const inspector = win.OctoManageInspector.createInspector({
    doc,
    win: winTarget,
    api: fakeApi,
    host,
    esc: s => String(s ?? ''),
    toast: () => {},
    announce: () => {},
    coverArtUrl: () => '',
    fmtTime: s => String(s),
    openModal: () => {},
    closeModal: () => {},
    onRunStarted: (runId, o) => runs.push({ runId, ...o }),
    onOpenChange: () => {},
    confirmAsk: (title, text) => {
      asked.push({ title, text });
      return Promise.resolve(ask);
    },
    isAdmin: () => true,
  });
  const el = () => created[created.length - 1];
  return { win, inspector, host, body, doc, winTarget, calls, runs, asked, revoked, el, fakeApi };
}

const songs = (n, stamp = 'v0') => {
  const ids = Array.from({ length: n }, (_, i) => `s${i}`);
  const stamps = Object.fromEntries(ids.map(id => [id, `${stamp}-${id}`]));
  return { kind: 'song', ids, items: ids.map(id => ({ id, title: id })), count: n, selection: { mode: 'ids', ids, stamps } };
};

const textTarget = (key, value) => ({ dataset: { mField: key }, value, closest: () => null });

test('opening draws the loading lines first, before any value is read', async () => {
  const item = deferred();
  const t = setup({ api: { item: () => item.promise } });
  // A multi-value field (Artist) has no value before the read; drawing it must not throw
  t.inspector.open(songs(1));
  const el = t.el();
  assert.match(el.innerHTML, /m-insp-loading/);
  assert.doesNotMatch(el.innerHTML, /data-m-token-in/, 'no fields until the song is read');
  item.resolve({ id: 's0', tags: { title: 'A', artist: ['B'] }, stamp: 'v1' });
  await flush();
  assert.match(el.innerHTML, /data-m-token-in="artist"/);
  t.inspector.destroy();
});

test('a text field typed in, then left by pressing Save, keeps Save on the page for its click', async () => {
  const t = setup();
  t.inspector.open(songs(1));
  await flush();
  const el = t.el();
  el.fire('input', { target: textTarget('title', 'New title') });
  assert.equal(t.inspector.hasUnsaved(), true);
  const before = el.renders;
  // The press on Save blurs the box first; its change event must not redraw under the press
  el.fire('change', { target: textTarget('title', 'New title') });
  assert.equal(el.renders, before, 'nothing is redrawn on blur');
  assert.equal(t.inspector.hasUnsaved(), true);

  // A checkbox still counts at once, and is updated in place too
  const box = { dataset: { mField: 'compilation' }, checked: true, closest: () => null };
  el.fire('change', { target: box });
  assert.equal(el.renders, before);
  t.inspector.destroy();
});

test('text typed into a multi-value box and not yet added counts as unsaved', async () => {
  const t = setup();
  t.inspector.open(songs(1));
  await flush();
  const el = t.el();
  assert.equal(t.inspector.hasUnsaved(), false);
  const box = { dataset: { mTokenIn: 'artist' }, value: 'Jay', closest: () => null };
  el.foundAll['[data-m-token-in]'] = [box];
  el.fire('input', { target: box });
  assert.equal(t.inspector.hasUnsaved(), true, 'leaving now would drop the typed name');
  box.value = '  ';
  el.fire('input', { target: box });
  assert.equal(t.inspector.hasUnsaved(), false, 'blank text is not a change');
  t.inspector.destroy();
});

test('answers that land after the inspector closed change nothing and throw nothing', async () => {
  const lookup = deferred();
  const covers = deferred();
  let lookupSignal = null;
  const t = setup({
    api: {
      lookup: (id, kind, opts) => {
        lookupSignal = opts?.signal || null;
        return lookup.promise;
      },
      findCovers: () => covers.promise,
    },
  });
  t.inspector.open(songs(1));
  await flush();
  const el = t.el();
  const click = sel => ({ target: { closest: s => (s === sel ? {} : null) } });
  el.fire('click', click('[data-m-lookup]'));
  el.fire('click', click('[data-m-cover-find]'));
  assert.ok(lookupSignal, 'the lookup can be stopped');
  t.inspector.destroy();
  assert.equal(lookupSignal.aborted, true, 'closing stops the reads still on their way');
  const renders = el.renders;
  lookup.resolve([{ releaseId: 'r', title: 'Other album' }]);
  covers.resolve([{ token: 'c1' }]);
  await flush();
  assert.equal(el.renders, renders, 'a closed inspector is never drawn again');
});

test('a save that lands after the inspector closed still shows its progress', async () => {
  const edit = deferred();
  const t = setup({ api: { edit: () => edit.promise } });
  t.inspector.open(songs(2));
  await flush();
  t.el().fire('input', { target: textTarget('title', 'Same title') });
  const saving = t.inspector.save();
  t.inspector.destroy();
  edit.resolve('run-9');
  assert.equal(await saving, true);
  assert.deepEqual(t.runs.map(r => r.runId), ['run-9'], 'the change is under way and says so');
});

test('as a sheet, the dimmed page behind takes the click that closes the inspector', async () => {
  const t = setup({ width: 900 });
  t.inspector.open(songs(1));
  await flush();
  assert.equal(t.host.classes.has('is-sheet-open'), true, 'the host is the dim behind the sheet');
  assert.equal(t.inspector.isSheetOpen(), true);
  // A click inside the sheet bubbles to the host but is not on it
  t.host.fire('click', { target: t.el() });
  assert.equal(t.inspector.isOpen(), true);
  t.host.fire('click', { target: t.host });
  await flush();
  assert.equal(t.inspector.isOpen(), false, 'the click on the dim closed it');
  assert.equal(t.host.classes.has('is-sheet-open'), false);
  assert.equal(t.host.listeners.get('click')?.size || 0, 0, 'its listener went with it');

  const docked = setup({ width: 1400 });
  docked.inspector.open(songs(1));
  await flush();
  assert.equal(docked.host.classes.has('is-sheet-open'), false, 'docked beside the list, nothing is dimmed');
  docked.inspector.destroy();
});

test('Save takes the text still in a multi-value field', async () => {
  const t = setup();
  t.inspector.open(songs(1));
  await flush();
  const el = t.el();
  el.fire('input', { target: textTarget('title', 'New title') });
  const typed = { dataset: { mTokenIn: 'genre' }, value: ' Rock ' };
  el.foundAll['[data-m-token-in]'] = [typed];
  assert.equal(await t.inspector.save(), true);
  const sent = t.calls.find(c => c.name === 'edit').args[0];
  assert.deepEqual(JSON.parse(JSON.stringify(sent.set)), { title: 'New title', genre: ['Pop', 'Rock'] });
  assert.equal(typed.value, '', 'the text became a value');
  t.inspector.destroy();
});

test('Fix cover and Look up open on their own part', async () => {
  const t = setup();
  const scrolled = [];
  const focused = [];
  const section = { scrollIntoView: () => scrolled.push('lookup') };
  const button = { closest: () => section, focus: () => focused.push('lookup') };
  t.inspector.open({ ...songs(1), focus: 'lookup' });
  t.el().found['[data-m-lookup]'] = button;
  await flush();
  assert.deepEqual(scrolled, ['lookup']);
  assert.deepEqual(focused, ['lookup']);
  t.inspector.destroy();
});

test('after a change ends, the inspector drops the stamps it held and sends only fresh ones', async () => {
  let edition = 1;
  const t = setup({
    api: {
      item: id => Promise.resolve({ id, tags: { title: id }, stamp: `v${edition}-${id}` }),
    },
  });
  // 60 songs: the inspector reads the first 50, the list gave the stamps of all 60
  t.inspector.open(songs(60, 'v1'));
  await flush();
  edition = 2;
  t.inspector.refresh();
  await flush();
  t.el().fire('input', { target: textTarget('title', 'x') });
  await t.inspector.save();
  const stamps = JSON.parse(JSON.stringify(t.calls.find(c => c.name === 'edit').args[0].stamps));
  assert.equal(stamps.s0, 'v2-s0');
  assert.equal(stamps.s49, 'v2-s49');
  assert.equal(stamps.s55, undefined, 'a stamp from before the change is never sent');
  t.inspector.destroy();
});

test('the Save question names what was chosen: songs, or albums', async () => {
  const t = setup();
  t.inspector.open({ kind: 'album', ids: ['a1', 'a2'], items: [{ id: 'a1' }, { id: 'a2' }], count: 2, selection: { mode: 'ids', ids: ['a1', 'a2'], stamps: {} } });
  await flush();
  t.el().fire('input', { target: textTarget('album', 'Live') });
  await t.inspector.ask();
  assert.equal(t.asked[0].text, 'You changed 1 field on 2 albums.');
  t.inspector.destroy();
});

test('sheet trapTab skips collapsed details descendants, keeps direct summary, and sets aria-modal', async () => {
  const t = setup({ width: 640 });
  t.inspector.open(songs(1));
  await flush();
  const el = t.el();
  assert.equal(el.attrs['aria-modal'], 'true');
  assert.equal(el.classList.contains('is-sheet'), true);

  const focused = [];
  const closedDetails = { tagName: 'DETAILS' };
  const closeBtn = {
    hidden: false,
    style: {},
    closest: () => null,
    matches: () => false,
    focus: () => { t.doc.activeElement = closeBtn; focused.push('close'); },
  };
  const summaryBtn = {
    hidden: false,
    style: {},
    parentElement: closedDetails,
    closest: sel => (sel === 'details:not([open])' ? closedDetails : null),
    matches: sel => sel === 'summary',
    focus: () => { t.doc.activeElement = summaryBtn; focused.push('summary'); },
  };
  const hiddenComment = {
    hidden: false,
    style: {},
    parentElement: {},
    closest: sel => (sel === 'details:not([open])' ? closedDetails : null),
    matches: () => false,
    focus: () => { t.doc.activeElement = hiddenComment; focused.push('comment'); },
  };
  el.querySelectorAll = () => [closeBtn, summaryBtn, hiddenComment];

  t.doc.activeElement = summaryBtn;
  let prevented = false;
  el.fire('keydown', { key: 'Tab', shiftKey: false, preventDefault: () => { prevented = true; } });
  assert.equal(prevented, true);
  assert.deepEqual(focused, ['close']);
  t.inspector.destroy();
});

test('Choose image is a focusable button wired to the hidden file input', async () => {
  const t = setup({
    api: {
      item: () => Promise.resolve({ id: 'a1', tags: { album: 'Record' }, coverArt: 'al-a1' }),
    },
  });
  t.inspector.open({ kind: 'album', ids: ['a1'], items: [{ id: 'a1', coverArt: 'al-a1' }], count: 1, selection: { mode: 'ids', ids: ['a1'], stamps: {} } });
  await flush();
  const el = t.el();
  assert.match(el.innerHTML, /<button type="button" class="btn btn-sm" data-m-cover-choose>Choose image<\/button>/);
  assert.match(el.innerHTML, /<input type="file" accept="image\/jpeg,image\/png,image\/webp" data-m-cover-file hidden \/>/);
  assert.doesNotMatch(el.innerHTML, /m-file-btn/);

  let inputClicked = 0;
  el.found['[data-m-cover-file]'] = { click: () => { inputClicked += 1; } };
  el.fire('click', { target: { closest: sel => (sel === '[data-m-cover-choose]' ? {} : null) } });
  assert.equal(inputClicked, 1);
  t.inspector.destroy();
});

test('removePicture marks cover busy before awaiting removeCover and blocks duplicate calls', async () => {
  const pending = deferred();
  const t = setup({
    ask: 'go',
    api: {
      item: () => Promise.resolve({ id: 'a1', tags: { album: 'Record' }, coverArt: 'al-a1' }),
      removeCover: () => pending.promise,
    },
  });
  t.inspector.open({ kind: 'album', ids: ['a1'], items: [{ id: 'a1', coverArt: 'al-a1' }], count: 1, selection: { mode: 'ids', ids: ['a1'], stamps: {} } });
  await flush();
  const el = t.el();
  const clickRemove = () => el.fire('click', { target: { closest: sel => (sel === '[data-m-cover-remove]' ? {} : null) } });

  clickRemove();
  await flush();
  assert.match(el.innerHTML, /aria-busy="true"/);
  assert.match(el.innerHTML, /data-m-cover-remove disabled/);
  assert.equal(t.asked.length, 1);

  clickRemove();
  await flush();
  assert.equal(t.asked.length, 1);

  pending.resolve('run-9');
  await flush();
  assert.doesNotMatch(el.innerHTML, /aria-busy="true"/);
  assert.equal(t.runs.at(-1).runId, 'run-9');
  t.inspector.destroy();
});

test('opening an artist inspector never calls api.item and renders cleanly without an error banner', async () => {
  const itemCalls = [];
  const t = setup({
    api: {
      item: (...args) => {
        itemCalls.push(args);
        return Promise.reject(new Error('kind must be song or album'));
      },
    },
  });
  t.inspector.open({
    kind: 'artist',
    ids: ['ar-1'],
    items: [{ id: 'ar-1', name: 'Daft Punk', coverArt: 'ar-art-1' }],
    count: 1,
    focus: 'picture',
    selection: { mode: 'ids', ids: ['ar-1'], stamps: {} },
  });
  await flush();
  const el = t.el();
  assert.equal(itemCalls.length, 0);
  assert.doesNotMatch(el.innerHTML, /m-insp-loading/);
  assert.doesNotMatch(el.innerHTML, /m-insp-error/);
  assert.match(el.innerHTML, /Daft Punk/);
  assert.match(el.innerHTML, /data-m-cover-drop/);
  t.inspector.destroy();
});
