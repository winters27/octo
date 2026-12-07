// Import playlists: the off line's "Import settings" button, the three list switches saving on
// their own (no toast; the tick or the reason beside the switch), a row kept as it is while one
// of its switches saves, the words a failed call shows, and the page's own text. Runs the page's
// own code (the Errors and Saving blocks and the import functions of admin.js) against a small
// fake of the page.
//
//   node --test octo/wwwroot/admin/tests/imports_off.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';
import { El, makeDocument } from './lib/fake_dom.mjs';

const read = rel => readFileSync(new URL(rel, import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const source = read('../admin.js');
const indexHtml = read('../index.html');
const css = read('../admin.css');

function between(from, to) {
  const start = source.indexOf(from);
  const end = source.indexOf(to, start);
  assert.ok(start > 0 && end > start, `${from} is in admin.js, before ${to}`);
  return source.slice(start, end);
}
// A top-level function, through its closing brace.
const fn = head => `${between(head, '\n}\n')}\n}\n`;
// A top-level listener statement, through its closing `});`.
const listener = head => `${between(head, '\n});\n')}\n});\n`;

const errors = between('// ── Errors', '// ── end Errors');
const saving = between('// ── Saving', '// ── end Saving');
const helpers = between('async function impPost(', "// Only TuneMyMusic's own https pages are opened from the guide.");
const trickle = fn('function renderTrickle() {');
const offLine = fn('function impOffLine() {');
const offClick = listener("impEl('imp-trickle-line')?.addEventListener('click'");
const switches = listener("impEl('imp-lists')?.addEventListener('change'");
const lists = fn('function renderImportLists() {');
const load = fn('async function loadImports() {');
const detail = fn('async function loadImportDetail(id, scroll = true) {');

const NBSP = String.fromCharCode(160);

// Elements that take text as well as elements (as the page's append and replaceChildren do),
// and can be replaced in place.
class Box extends El {
  appendChild(node) {
    if (typeof node !== 'string') return super.appendChild(node);
    const text = new El('#text');
    text.textContent = node;
    return super.appendChild(text);
  }
  replaceWith(node) {
    const parent = this.parent;
    const at = parent.children.indexOf(this);
    node.parent?.removeChild(node);
    parent.children.splice(at, 1, node);
    node.parent = parent;
    this.parent = null;
  }
}

// The list holder as a browser would build it from the page's markup: one row per
// `data-imp-row`, each a new element.
class ListHolder extends Box {
  set innerHTML(html) {
    this.html = html;
    this.replaceChildren(...[...String(html).matchAll(/data-imp-row="([^"]*)"/g)].map(([, id]) => {
      const row = new Box('div');
      row.setAttribute('data-imp-row', id);
      return row;
    }));
  }
  get innerHTML() { return this.html; }
}

const textOf = node => (node.children.length ? node.children.map(textOf).join('') : node.textContent);
const reply = (body, status = 200) => new Response(JSON.stringify(body), { status, headers: { 'Content-Type': 'application/json' } });
const bare = (text, status) => new Response(text, { status });
const DEFAULT_CODE = [errors, saving, helpers, trickle, offLine, offClick, switches, lists];

// `answer(path, options)` gives each call's response (or throws); `reload(holder)` runs when the
// page reads the lists again; `code` is the page code to run.
function page({ answer = () => reply({ ok: true, message: 'Kept.' }), reload = null, Holder = Box, code = DEFAULT_CODE } = {}) {
  const doc = makeDocument();
  doc.createElement = tag => new Box(tag);
  const add = (tag, id, Kind = Box) => doc.add(new Kind(tag, id));
  add('div', 'imp-trickle-title');
  const line = add('div', 'imp-trickle-line');
  add('div', 'imp-acoustid-key');
  add('button', 'imp-pause');
  add('button', 'imp-retry');
  add('button', 'imp-clear');
  add('div', 'imp-trickle-rows');
  const fold = add('details', 'imp-settings');
  fold.open = false;
  const form = add('form', 'imports-form');
  const perHour = new Box('input');
  perHour.setAttribute('name', 'Imports.SongsPerHour');
  form.append(perHour);
  const holder = add('div', 'imp-lists', Holder);
  const box = add('div', 'imp-detail');
  const calls = { fetch: [], toast: [], note: [], load: 0 };
  const context = {
    document: doc,
    window: { addEventListener() {} },
    console: { warn() {}, log() {} },
    setTimeout: callback => setTimeout(callback, 0),
    clearTimeout,
    FormData,
    icon: name => `<svg data-icon="${name}"></svg>`,
    esc: text => String(text ?? ''),
    escapeHtml: text => String(text ?? ''),
    stateBlock: (kind, message) => `${kind}: ${message}`,
    impWhen: () => '10:00',
    impLogo: () => '',
    impSourceWords: {},
    impStateWords: {},
    impStateTone: {},
    impForName: () => 'Anna',
    renderImportKeyLine() {},
    renderImportDetail() {},
    renderImportLists() {},
    renderImports() {},
    loadImportDetail: async () => {},
    loadImportPeople: async () => {},
    loadImportServices() {},
    syncDependents() {},
    toast: (...args) => calls.toast.push(args),
    note: (...args) => calls.note.push(args),
    imp: { view: null, user: null, open: null, detail: null, picked: new Set(), timer: null, people: [], forUser: null },
    impFetch: async (path, options = {}) => {
      calls.fetch.push({ path, options });
      return answer(path, options);
    },
    loadImports: async () => {
      calls.load += 1;
      await reload?.(holder);
    },
  };
  context.impEl = id => doc.getElementById(id);
  vm.createContext(context);
  vm.runInContext(code.join('\n'), context);
  vm.runInContext('INLINE_SETTLE_MS = 0', context);
  const run = text => vm.runInContext(text, context);
  return { context, run, line, fold, perHour, holder, box, calls };
}

// One list row with one switch, as renderImportLists draws it.
function switchRow(holder, id, kind, checked) {
  const row = new Box('div');
  row.className = 'config-row imp-row';
  row.setAttribute('data-imp-row', id);
  const cell = new Box('span');
  cell.className = 'imp-switch-cell';
  const label = new Box('span');
  label.className = 'imp-cell-label';
  const sw = new Box('label');
  sw.className = 'switch';
  const input = new Box('input');
  input.setAttribute(`data-imp-${kind}`, id);
  input.checked = checked;
  sw.append(input);
  cell.append(label, sw);
  row.append(cell);
  holder.append(row);
  return { row, cell, input, sw };
}

const runOf = (p, key) => p.run(`inlineRuns.get(${JSON.stringify(key)})`);
const trickleOf = fields => ({ state: 'idle', perHour: 4, queued: 0, downloading: 0, done: 0, notFound: 0, skipped: 0, ...fields });

test('the off line says where to change Songs an hour, with a button to it', () => {
  const p = page();
  p.context.imp.view = { trickle: trickleOf({ state: 'off', perHour: 0 }) };
  p.run('renderTrickle()');
  assert.equal(textOf(p.line), 'Songs an hour is 0, so nothing starts. Change it in Import settings below.');
  const button = p.line.querySelector('[data-imp-open-settings]');
  assert.ok(button, 'the off line holds the Import settings button');
  assert.equal(button.tagName, 'BUTTON');
  assert.equal(button.type, 'button');
  assert.equal(button.className, 'link-button');
  assert.equal(textOf(button), 'Import settings');
});

test('the running and Soulseek lines read in words', () => {
  const p = page();
  p.context.imp.view = { trickle: trickleOf({ state: 'running', downloading: 1 }) };
  p.run('renderTrickle()');
  assert.equal(textOf(p.line), `Up to 4${NBSP}songs an hour. 1${NBSP}fetching.`);
  p.context.imp.view = { trickle: trickleOf({ state: 'waitingForSoulseek' }) };
  p.run('renderTrickle()');
  assert.equal(textOf(p.line), `Soulseek isn't logged in; it goes on once it is back. Up to 4${NBSP}songs an hour.`);
});

test('Import settings in the off line opens the fold and puts the cursor in Songs an hour', () => {
  const p = page();
  p.context.imp.view = { trickle: trickleOf({ state: 'off', perHour: 0 }) };
  p.run('renderTrickle()');
  p.line.fire('click');
  assert.equal(p.fold.open, false, 'a click beside the button does nothing');
  assert.equal(p.perHour.focusCount, 0);
  p.line.querySelector('[data-imp-open-settings]').fire('click');
  assert.equal(p.fold.open, true);
  assert.equal(p.perHour.focusCount, 1);
});

test('a list switch saves itself under import:<id>:<kind>, with the tick beside it and no toast', async () => {
  const p = page();
  const { cell, input, sw } = switchRow(p.holder, 'L 1', 'playlist', true);
  input.fire('change');
  const run = runOf(p, 'import:L 1:playlist');
  assert.ok(run, 'a run under import:L 1:playlist');
  assert.equal(run.confirmed, false, 'was is the state before the change');
  assert.equal(run.wanted, true);
  await run.done;
  assert.equal(p.calls.fetch.length, 1);
  assert.equal(p.calls.fetch[0].path, '/api/admin/imports/lists/L%201/playlist');
  assert.equal(p.calls.fetch[0].options.method, 'POST');
  assert.deepEqual(JSON.parse(p.calls.fetch[0].options.body), { on: true });
  assert.equal(p.calls.load, 1, 'the lists are read again once');
  assert.deepEqual(p.calls.toast, [], 'no toast');
  const mark = cell.querySelector('.set-saved');
  assert.ok(mark, 'the tick is in the switch cell');
  assert.equal(cell.children.indexOf(mark), cell.children.indexOf(sw) - 1, 'right before the switch');
  assert.equal(input.checked, true);
  assert.equal(input.disabled, false, 'the switch stays usable');
});

test('a refused change puts the switch back and says why beside it', async () => {
  const cases = [
    [() => reply({ ok: false, message: 'That list is gone.' }, 400), () => 'That list is gone.'],
    [() => reply({ error: 'error sending request for url (http://octo/x)' }, 500), () => "Couldn't change that list. Try again in a moment."],
    [() => bare('<html>Bad gateway</html>', 503), p => p.run('NO_ANSWER')],
  ];
  for (const [answer, words] of cases) {
    const p = page({ answer });
    const { cell, input } = switchRow(p.holder, 'L 1', 'fetch', true);
    input.fire('change');
    await runOf(p, 'import:L 1:fetch').done;
    assert.equal(input.checked, false, 'the switch is back off');
    assert.equal(cell.querySelector('.set-save-error')?.textContent, words(p));
    assert.equal(p.calls.fetch[0].path, '/api/admin/imports/lists/L%201/fetch');
    assert.equal(p.calls.load, 0, 'nothing is read again');
    assert.deepEqual(p.calls.toast, []);
  }
});

test('after a save the tick moves to the switch the lists were drawn again with', async () => {
  let fresh = null;
  const p = page({ reload: holder => { holder.replaceChildren(); fresh = switchRow(holder, 'L 1', 'stream', true); } });
  const { cell, input } = switchRow(p.holder, 'L 1', 'stream', true);
  input.fire('change');
  await runOf(p, 'import:L 1:stream').done;
  assert.equal(p.calls.fetch[0].path, '/api/admin/imports/lists/L%201/stream');
  const mark = fresh.cell.querySelector('.set-saved');
  assert.ok(mark, 'the tick moved to the new row');
  assert.equal(fresh.cell.children.indexOf(mark), fresh.cell.children.indexOf(fresh.sw) - 1);
  assert.equal(cell.querySelector('.set-saved'), null);
});

test('a row whose switch is saving is kept as it is when the lists are drawn again', async () => {
  const p = page({ Holder: ListHolder });
  const list = (id, name) => ({ id, name, source: 'link', total: 2, have: 1, missing: 1, queued: 0, downloading: 0, done: 0, notFound: 0, skipped: 0, readUtc: null });
  p.context.imp.view = { lists: [list('L 1', 'Road trip'), list('L 2', 'Gym')] };
  p.run('renderImportLists()');
  assert.equal(p.holder.children.length, 2, 'one row per list');
  const [first, second] = p.holder.children;
  let release;
  p.context.held = new Promise(resolve => { release = resolve; });
  const done = p.run("saveInline('import:L 1:playlist', { was: false, want: true, save: () => held, restore() {}, row: null })");
  p.run('renderImportLists()');
  assert.equal(p.holder.children[0], first, 'the saving row is the same element');
  assert.notEqual(p.holder.children[1], second, 'the other row is drawn again');
  release();
  await done;
  p.run('renderImportLists()');
  assert.notEqual(p.holder.children[0], first, 'once saved, the row is drawn again');
  assert.ok(p.holder.innerHTML.includes('title="Stream without downloading"'));
  assert.ok(!/snapshot/i.test(p.holder.innerHTML));
});

test('only lists from a link get an Update automatically switch, checked from autoRefresh', () => {
  const p = page();
  const list = (id, fields) => ({ id, name: id, source: 'link', total: 1, have: 1, missing: 0, queued: 0, downloading: 0, done: 0, notFound: 0, skipped: 0, readUtc: null, ...fields });
  p.context.imp.view = { lists: [
    list('link-on', { canRefresh: true, autoRefresh: true }),
    list('link-off', { canRefresh: true, keepPlaylist: true }),
    list('file', { source: 'file', canRefresh: false }),
    list('pasted', { source: 'pasted' }),
  ] };
  p.run('renderImportLists()');
  const html = p.holder.innerHTML;
  const switches = [...html.matchAll(/<input type="checkbox" data-imp-auto-refresh="([^"]*)" ([^\n]*)/g)].map(([, id, rest]) => [id, rest.startsWith('checked')]);
  assert.deepEqual(switches, [['link-on', true], ['link-off', false]], 'a switch only on canRefresh lists, checked only when autoRefresh is on');
  assert.equal((html.match(/imp-switch-none/g) ?? []).length, 2, 'the other lists keep the column with an empty cell');
  assert.ok(html.includes('<span>Update automatically</span>'), 'the column has a heading');
  assert.ok(html.includes('title="Updates anyway while it is kept as a playlist or getting missing songs"'), 'a kept list says it updates anyway');
  const rows = html.split('data-imp-row=').slice(1);
  for (const row of rows) assert.equal((row.match(/class="imp-switch-cell/g) ?? []).length, 4, 'every row fills four switch columns');
});

// The Update automatically cell of one row as drawn, from the lists' markup.
const autoCellOf = (html, id) => {
  const row = html.split('data-imp-row=').find(part => part.startsWith(`"${id}"`)) ?? '';
  const start = row.indexOf('<span class="imp-cell-label">Update automatically</span>');
  return start < 0 ? '' : row.slice(start, row.indexOf('</label>', start) + 200);
};
const noteIn = cell => /<span class="imp-switch-note">([^<]*)<\/span>/.exec(cell)?.[1] ?? null;

test('a kept list says in words, not only in a hover title, that it updates anyway', () => {
  const p = page();
  const list = (id, fields) => ({ id, name: id, source: 'link', canRefresh: true, total: 1, have: 1, missing: 0, queued: 0, downloading: 0, done: 0, notFound: 0, skipped: 0, readUtc: null, ...fields });
  p.context.imp.view = { refreshHours: 6, lists: [
    list('kept', { keepPlaylist: true }),
    list('fetching', { getMissing: true }),
    list('kept-on', { keepPlaylist: true, autoRefresh: true }),
    list('plain', {}),
  ] };
  p.run('renderImportLists()');
  const html = p.holder.innerHTML;
  assert.equal(noteIn(autoCellOf(html, 'kept')), 'Updates anyway while kept as a playlist');
  assert.equal(noteIn(autoCellOf(html, 'fetching')), 'Updates anyway while getting missing songs');
  assert.equal(noteIn(autoCellOf(html, 'kept-on')), null, 'a list set to update needs no note');
  assert.equal(noteIn(autoCellOf(html, 'plain')), null, 'a plain list needs no note');
  assert.ok(!/data-imp-auto-refresh="kept" checked/.test(html), 'the switch still shows its own setting, off');
  assert.ok(css.includes('.imp-switch-cell > .imp-switch-note {'), 'the note has its own line in the cell');
});

test('with scheduled checks off, a list set to update says so where its switch is', () => {
  const p = page();
  const list = (id, fields) => ({ id, name: id, source: 'link', canRefresh: true, total: 1, have: 1, missing: 0, queued: 0, downloading: 0, done: 0, notFound: 0, skipped: 0, readUtc: null, ...fields });
  p.context.imp.view = { refreshHours: 0, lists: [
    list('on', { autoRefresh: true }),
    list('kept', { keepPlaylist: true }),
    list('off', {}),
  ] };
  p.run('renderImportLists()');
  const html = p.holder.innerHTML;
  assert.equal(noteIn(autoCellOf(html, 'on')), 'Scheduled checks are off in Import settings');
  assert.equal(noteIn(autoCellOf(html, 'kept')), 'Scheduled checks are off in Import settings', 'a kept list does not claim it updates anyway');
  assert.equal(noteIn(autoCellOf(html, 'off')), null, 'a list not set to update needs no note');
  p.context.imp.view.refreshHours = 6;
  p.run('renderImportLists()');
  assert.equal(noteIn(autoCellOf(p.holder.innerHTML, 'on')), null, 'with checks on, no note');
});

test('turning Update automatically on with scheduled checks off shows the note at once and after the save', async () => {
  let fresh = null;
  const p = page({ reload: holder => {
    holder.replaceChildren();
    fresh = switchRow(holder, 'L 1', 'auto-refresh', true);
    p.run('impSetAutoRefreshNote')(fresh.cell, p.run('impAutoRefreshNote')(p.context.imp.view.lists[0], true));
  } });
  p.context.imp.view = { refreshHours: 0, lists: [{ id: 'L 1', name: 'Road trip', canRefresh: true, autoRefresh: false }] };
  const { cell, input } = switchRow(p.holder, 'L 1', 'auto-refresh', true);
  input.fire('change');
  assert.equal(cell.querySelector('.imp-switch-note')?.textContent, 'Scheduled checks are off in Import settings', 'shown as soon as it is turned on');
  await runOf(p, 'import:L 1:auto-refresh').done;
  assert.equal(fresh.cell.querySelector('.imp-switch-note')?.textContent, 'Scheduled checks are off in Import settings', 'still there after the lists are drawn again');
  const mark = fresh.cell.querySelector('.set-saved');
  assert.ok(mark, 'the tick moved too');
  assert.equal(fresh.cell.children.indexOf(mark), fresh.cell.children.indexOf(fresh.sw) - 1, 'the tick sits by the switch, not in place of the note');
});

test('a refused Update automatically takes its note back with the switch', async () => {
  const p = page({ answer: () => reply({ ok: false, message: 'That list is gone.' }, 400) });
  p.context.imp.view = { refreshHours: 0, lists: [{ id: 'L 1', name: 'Road trip', canRefresh: true, autoRefresh: false }] };
  const { cell, input } = switchRow(p.holder, 'L 1', 'auto-refresh', true);
  input.fire('change');
  assert.ok(cell.querySelector('.imp-switch-note'), 'the note shows while it saves');
  await runOf(p, 'import:L 1:auto-refresh').done;
  assert.equal(input.checked, false);
  assert.equal(cell.querySelector('.imp-switch-note'), null, 'no note once the switch is back off');
  assert.equal(cell.querySelector('.set-save-error')?.textContent, 'That list is gone.');
});

test('Update automatically saves under import:<id>:auto-refresh and keeps the tick', async () => {
  let fresh = null;
  const p = page({ reload: holder => { holder.replaceChildren(); fresh = switchRow(holder, 'L 1', 'auto-refresh', true); } });
  const { cell, input } = switchRow(p.holder, 'L 1', 'auto-refresh', true);
  input.fire('change');
  const run = runOf(p, 'import:L 1:auto-refresh');
  assert.ok(run, 'a run under import:L 1:auto-refresh');
  await run.done;
  assert.equal(p.calls.fetch.length, 1);
  assert.equal(p.calls.fetch[0].path, '/api/admin/imports/lists/L%201/auto-refresh');
  assert.equal(p.calls.fetch[0].options.method, 'POST');
  assert.deepEqual(JSON.parse(p.calls.fetch[0].options.body), { on: true });
  assert.equal(p.calls.load, 1);
  assert.deepEqual(p.calls.toast, []);
  const mark = fresh.cell.querySelector('.set-saved');
  assert.ok(mark, 'the tick moved to the redrawn switch');
  assert.equal(fresh.cell.children.indexOf(mark), fresh.cell.children.indexOf(fresh.sw) - 1);
  assert.equal(cell.querySelector('.set-saved'), null);
});

test('a refused Update automatically puts the switch back and says why beside it', async () => {
  const p = page({ answer: () => reply({ ok: false, message: 'Only a list from a link can update by itself.' }, 400) });
  const { cell, input } = switchRow(p.holder, 'L 1', 'auto-refresh', true);
  input.fire('change');
  await runOf(p, 'import:L 1:auto-refresh').done;
  assert.equal(input.checked, false, 'the switch is back off');
  assert.equal(cell.querySelector('.set-save-error')?.textContent, 'Only a list from a link can update by itself.');
  assert.equal(p.calls.fetch[0].path, '/api/admin/imports/lists/L%201/auto-refresh');
  assert.equal(p.calls.load, 0);
  assert.deepEqual(p.calls.toast, []);
});

test('impPost keeps the server\'s words on success and shows words for people on a refusal', async () => {
  const cases = [
    [reply({ ok: true, message: 'Reading the list again.' }), true, 'Reading the list again.'],
    [reply({}), true, ''],
    [reply({ ok: false, message: 'That link is not a playlist.' }, 400), false, 'That link is not a playlist.'],
    [reply({ error: 'Octo answered HTTP 500.' }, 500), false, "Couldn't reach Octo. Try again in a moment."],
  ];
  for (const [response, ok, words] of cases) {
    const p = page({ answer: () => response });
    const anchor = new Box('button');
    const result = await p.run('impPost')('/api/admin/imports/trickle/retry', {}, anchor);
    assert.equal(result.ok, ok);
    assert.equal(result.message, words);
    assert.deepEqual(p.calls.note, words ? [[anchor, words, ok ? 'ok' : 'error']] : [], 'a note only when there are words');
  }
});

test('impRefusal and impFailure keep sentences and drop engine text', async () => {
  const p = page();
  const refusal = p.run('impRefusal');
  assert.equal(refusal({ ok: false, message: 'That list is gone.' }, 'F'), 'That list is gone.');
  assert.equal(refusal({ error: 'You can only import for yourself.' }, 'F'), 'You can only import for yourself.');
  assert.equal(refusal({ error: 'os error 2' }, 'F'), 'F');
  assert.equal(refusal({ message: '{"a":1}' }, 'F'), 'F');
  assert.equal(refusal(null, 'F'), 'F');
  const failed = await p.run('impFailure')(reply({ ok: false, message: 'That list is gone.' }, 400), 'F');
  assert.equal(failed.message, 'That list is gone.');
  assert.equal(failed.people, true);
  assert.equal(failed.status, 400);
  const down = await p.run('impFailure')(bare('<html></html>', 502), 'F');
  assert.equal(down.noAnswer, true);
  assert.equal(down.message, p.run('NO_ANSWER'));
});

test('loadImports and loadImportDetail say what failed in words, and nothing for a cancelled call', async () => {
  const noAnswer = () => { throw Object.assign(new Error('fetch failed'), { noAnswer: true }); };
  const aborted = () => { throw Object.assign(new Error('The operation was aborted.'), { aborted: true }); };
  const listCases = [
    [() => reply({ error: 'Only an admin can see this.' }, 403), () => 'Only an admin can see this.'],
    [() => reply({ error: 'panicked at src/imports.rs:10' }, 500), () => "Couldn't load your lists. Try again in a moment."],
    [noAnswer, p => p.run('NO_ANSWER')],
  ];
  for (const [answer, words] of listCases) {
    const p = page({ answer, code: [errors, saving, helpers, load] });
    await p.run('loadImports')();
    assert.equal(p.holder.innerHTML, `error: ${words(p)}`);
  }
  const quiet = page({ answer: aborted, code: [errors, saving, helpers, load] });
  quiet.context.imp.view = {};
  quiet.holder.innerHTML = 'before';
  await quiet.run('loadImports')();
  assert.equal(quiet.holder.innerHTML, 'before', 'a cancelled read draws nothing');

  const detailCases = [
    [() => reply({ error: 'That list is not here any more.' }, 404), () => 'That list is not here any more.'],
    [() => reply({ error: 'reqwest::Error { kind: Request }' }, 500), () => "Couldn't open this list. Try again in a moment."],
    [noAnswer, p => p.run('NO_ANSWER')],
  ];
  for (const [answer, words] of detailCases) {
    const p = page({ answer, code: [errors, saving, helpers, detail] });
    await p.run('loadImportDetail')('L 1', false);
    assert.equal(p.box.innerHTML, `error: ${words(p)}`);
  }
  const still = page({ answer: aborted, code: [errors, saving, helpers, detail] });
  await still.run('loadImportDetail')('L 1', false);
  assert.ok(!String(still.box.innerHTML).startsWith('error'), 'a cancelled read draws no error');
});

test('the other import messages use words for people', () => {
  assert.ok(source.includes(`<p class="set-info-d">Octo couldn't list the services. Reload the page to try again.</p>`));
  assert.ok(source.includes(`impShowResult({ error: impRefusal(answer.body, "Couldn't read that file. Try again in a moment.") });`));
  assert.ok(source.includes(`toast(response.ok ? answer.message || 'Removed.' : impRefusal(answer, "Couldn't remove the list. Try again in a moment."), response.ok ? 'ok' : 'error');`));
  assert.ok(source.includes("note(button, ok ? '' : impRefusal(answer, 'Octo could not read that link.'), 'error');"));
  assert.ok(source.includes("note(button, ok ? '' : impRefusal(answer, 'Octo could not read that list.'), 'error');"));
  assert.ok(source.includes('Streaming in Octo</span>'));
  assert.ok(!source.includes('Streaming snapshot'));
  assert.ok(!source.includes("toast(answer.message || 'Done.'"), 'no Done. toast reads the raw answer');
});

test('the Import playlists page reads as planned', () => {
  const start = indexHtml.indexOf('<section data-pane="imports">');
  const end = indexHtml.indexOf('\n      </section>', start);
  assert.ok(start > 0 && end > start, 'the imports pane is in index.html');
  const pane = indexHtml.slice(start, end);
  assert.ok(pane.includes('<p>Bring playlists and liked songs from any music service. Octo shows which songs you have, can keep each list as a playlist, and can get the missing songs, a few an hour.</p>'));
  assert.ok(pane.includes('<p class="set-desc">Open a list to see its songs.</p>'));
  const key = /<ul class="imp-switch-key">([\s\S]*?)<\/ul>/.exec(pane);
  assert.ok(key, 'the switch key list is there');
  assert.deepEqual([...key[1].matchAll(/<li>([\s\S]*?)<\/li>/g)].map(match => match[1]), [
    '<strong>Stream without downloading:</strong> a playlist in Octo, missing songs played from YouTube.',
    '<strong>Keep as playlist:</strong> a Navidrome playlist of the songs you have.',
    '<strong>Get missing songs:</strong> downloads the rest, a few an hour.',
    '<strong>Update automatically:</strong> lists from a link pick up songs added to them later.',
  ]);
  assert.ok(pane.includes('<details class="set-section set-fold" id="imp-settings">'));
  assert.ok(/<summary>\s*<span class="set-fold-t">Import settings<\/span>\s*<span class="set-fold-d">How fast missing songs are fetched<\/span>\s*<\/summary>/.test(pane));
  assert.ok(pane.includes('Read lists again every <span class="set-opt">hours</span>'));
  assert.ok(pane.includes('<div class="set-info-d">Only lists from a link that update automatically, are kept as a playlist or are getting their missing songs, so new songs reach them. 0 reads them only when you ask.</div>'));
  assert.ok(!/imp-settings-(?:summary|sub)|class="[^"]*\bimp-settings\b/.test(indexHtml), 'the old fold classes are gone from the page');
  assert.ok(!/\.imp-settings/.test(css), 'and from the CSS');
  assert.ok(css.includes('.imp-switch-key {'));
  assert.ok(indexHtml.includes('Never downloads a cover, a karaoke take or an instrumental'));
});
