// Runs the dashboard's Keep playlists ready card (the part of admin.js between `let keepReadyUser`
// and the person picker's listener) against a fake of the page and of the admin API: a pick or the
// Most played switch saves at once, one run per person.
//
//   node --test octo/wwwroot/admin/tests/

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';
import { El, el, makeDocument } from './lib/fake_dom.mjs';

const source = readFileSync(new URL('../admin.js', import.meta.url), 'utf8').replace(/\r\n/g, '\n');

function between(from, to) {
  const start = source.indexOf(from);
  const end = source.indexOf(to, start);
  assert.ok(start > 0 && end > start, `${from} is in admin.js`);
  return source.slice(start, end);
}

const errors = between('// ── Errors', '// ── end Errors');
const saving = between('// ── Saving', '// ── end Saving');
const card = between('let keepReadyUser = ', "document.getElementById('keep-ready-person')?.addEventListener");

const flush = async () => { for (let i = 0; i < 6; i += 1) await new Promise(resolve => setImmediate(resolve)); };
const until = async (test, what) => {
  for (let i = 0; i < 400 && !test(); i += 1) await new Promise(resolve => setImmediate(resolve));
  assert.ok(test(), what);
};
const reply = (body, status = 200) => ({ ok: status < 400, status, json: async () => body, clone() { return this; } });

const listsFor = user => ['a', 'b', 'c'].map(id => ({ id, name: `List ${id}`, kind: 'mix', picked: false, outside: 0, previewsReady: 0 }));

// `puts` is handed each PUT's body; `gate` (a function returning a promise) holds a PUT open.
function page({ put = () => reply({}), gate = null } = {}) {
  const doc = makeDocument();
  const cardEl = doc.add(el('div', 'keep-ready-card'));
  const firstRow = new El('div');
  firstRow.className = 'set-row';
  cardEl.append(firstRow);
  const lists = doc.add(el('div', 'keep-ready-lists'));
  const mostRow = doc.add(el('div', 'keep-ready-most-row'));
  const most = doc.add(el('input', 'f-keep-ready-most'));
  const personWrap = doc.add(el('div', 'keep-ready-person-wrap'));
  const person = doc.add(el('select', 'keep-ready-person'));
  doc.add(el('div', 'keep-ready-note-row'));
  const noteLine = doc.add(el('span', 'keep-ready-note'));

  const gets = [];
  const puts = [];
  const marks = [];
  const context = {
    document: doc,
    window: { addEventListener() {} },
    console: { warn() {}, log() {} },
    setTimeout,
    clearTimeout,
    Option: class extends El { constructor(text, value) { super('option'); this.textContent = text; this.value = value; } },
    icon: () => '',
    esc: text => String(text),
    gigabytes: bytes => `${bytes} bytes`,
    syncDependents() {},
  };
  vm.createContext(context);
  vm.runInContext(`${errors}\n${saving}\n${card}`, context);
  vm.runInContext('INLINE_SETTLE_MS = 0', context);
  context.savedMark = (row, options) => marks.push({ row, error: options?.error });
  context.api = async (url, options = {}) => {
    if (options.method === 'PUT') {
      const body = JSON.parse(options.body);
      puts.push(body);
      if (gate) await gate(body);
      return put(body);
    }
    const user = new URL(url, 'http://x').searchParams.get('user') || 'anna';
    gets.push(user);
    return reply({
      user, people: ['anna', 'ben'], enabled: true, listeningOn: true, keptBytes: 0, mostPlayed: false, lists: listsFor(user),
    });
  };
  const run = code => vm.runInContext(code, context);
  const rows = () => lists.children;
  return { context, run, cardEl, firstRow, lists, most, person, noteLine, gets, puts, marks, rows };
}

test('three quick picks send one request with all three', async () => {
  const p = page();
  await p.run("loadKeepReady('anna')");
  const done = ['a', 'b', 'c'].map(id => p.run(`keepReadyChange({ toggle: '${id}' }, null)`));
  await Promise.all(done);

  assert.equal(p.puts.length, 1);
  assert.deepEqual(p.puts[0], { user: 'anna', lists: ['a', 'b', 'c'], mostPlayed: false });
  assert.equal(p.marks.length, 1);
  assert.equal(p.marks[0].error, undefined);
  assert.equal(p.marks[0].row, p.firstRow, 'the Saved tick sits on the card\'s first row, which a redraw keeps');
});

test('a pick made while a request is out goes in a second request with the whole set', async () => {
  let release;
  const held = new Promise(resolve => { release = resolve; });
  const p = page({ gate: async body => { if (body.lists.length === 1) await held; } });
  await p.run("loadKeepReady('anna')");

  const first = p.run("keepReadyChange({ toggle: 'a' }, null)");
  await until(() => p.puts.length === 1, 'the first request is out');
  const second = p.run("keepReadyChange({ toggle: 'b' }, null)");
  release();
  await Promise.all([first, second]);

  assert.deepEqual(p.puts.map(put => put.lists), [['a'], ['a', 'b']]);
});

test('the Most played switch alone sends one request, with the picks it already has', async () => {
  const p = page();
  await p.run("loadKeepReady('anna')");
  await p.run("keepReadyChange({ mostPlayed: true }, null)");
  assert.deepEqual(p.puts, [{ user: 'anna', lists: [], mostPlayed: true }]);
});

test('a pick and its undo inside the wait send nothing', async () => {
  const p = page();
  await p.run("loadKeepReady('anna')");
  await Promise.all([
    p.run("keepReadyChange({ toggle: 'a' }, null)"),
    p.run("keepReadyChange({ toggle: 'a' }, null)"),
  ]);
  assert.equal(p.puts.length, 0);
});

test('a refused save puts the picks back and says why on the first row', async () => {
  const p = page({ put: () => reply({ error: 'Octo could not write its settings.' }, 500) });
  await p.run("loadKeepReady('anna')");
  await p.run("keepReadyChange({ toggle: 'a' }, null)");

  assert.equal(p.run('keepReadyView.lists[0].picked'), false);
  assert.equal(p.rows()[0].getAttribute('aria-pressed'), 'false');
  assert.equal(p.marks.length, 1);
  assert.equal(p.marks[0].error.message, 'Octo could not write its settings.');
  assert.equal(p.gets.length, 1, 'a failed save reads nothing again');
});

test('a save that reads as engine text shows the fixed words instead', async () => {
  const p = page({ put: () => reply({ error: 'HTTP 500 from storage' }, 500) });
  await p.run("loadKeepReady('anna')");
  await p.run("keepReadyChange({ toggle: 'a' }, null)");
  assert.equal(p.marks[0].error.message, 'Not saved. Try again in a moment.');
});

test('two people save at the same time, each in its own run', async () => {
  let release;
  const held = new Promise(resolve => { release = resolve; });
  const p = page({ gate: async body => { if (body.user === 'anna') await held; } });
  await p.run("loadKeepReady('anna')");
  const anna = p.run("keepReadyChange({ toggle: 'a' }, null)");
  await until(() => p.puts.length === 1, 'anna\'s request is out');

  await p.run("loadKeepReady('ben')");
  const ben = p.run("keepReadyChange({ toggle: 'c' }, null)");
  await ben;
  assert.deepEqual(p.puts.map(put => [put.user, put.lists]), [['anna', ['a']], ['ben', ['c']]], 'ben did not wait for anna');

  release();
  await anna;
  assert.equal(p.run('inlineBusy("keep-ready:anna") || inlineBusy("keep-ready:ben")'), false);
});

test('switching person during a save keeps the new person on screen, whatever happens to the old save', async () => {
  let release;
  const held = new Promise(resolve => { release = resolve; });
  const p = page({ put: () => reply({ error: 'Octo could not write its settings.' }, 500), gate: async () => { await held; } });
  await p.run("loadKeepReady('anna')");
  const anna = p.run("keepReadyChange({ toggle: 'a' }, null)");
  await until(() => p.puts.length === 1, 'the request is out');

  await p.run("loadKeepReady('ben')");
  const benRows = [...p.rows()];
  assert.equal(p.run('keepReadyUser'), 'ben');

  release();
  await anna;
  assert.equal(p.run('keepReadyUser'), 'ben');
  assert.deepEqual([...p.rows()], benRows, 'the failed save did not redraw ben\'s rows');
  assert.equal(p.rows()[0].getAttribute('aria-pressed'), 'false');
  assert.equal(p.marks.length, 1, 'the failure is still told');

  // The same run succeeding does not read anna again while ben is on screen.
  let releaseSecond;
  const heldSecond = new Promise(resolve => { releaseSecond = resolve; });
  const q = page({ gate: async () => { await heldSecond; } });
  await q.run("loadKeepReady('anna')");
  const run = q.run("keepReadyChange({ toggle: 'a' }, null)");
  await until(() => q.puts.length === 1, 'the second request is out');
  await q.run("loadKeepReady('ben')");
  const readsBefore = q.gets.length;
  releaseSecond();
  await run;
  assert.equal(q.gets.length, readsBefore, 'no read for anna after her save, ben is on screen');
  assert.equal(q.run('keepReadyUser'), 'ben');
});

test('a read that lands during a save does not draw the old picks over it', async () => {
  let release;
  const held = new Promise(resolve => { release = resolve; });
  const p = page({ gate: async () => { await held; } });
  await p.run("loadKeepReady('anna')");
  const saved = p.run("keepReadyChange({ toggle: 'a' }, null)");
  await until(() => p.puts.length === 1, 'the request is out');
  const view = p.run('keepReadyView');
  const row = p.rows()[0];

  await p.run("loadKeepReady('anna')");
  assert.equal(p.run('keepReadyView'), view, 'the read was not stored while the save runs');
  assert.equal(p.rows()[0], row, 'and its rows were not drawn');
  assert.equal(p.run('keepReadyView.lists[0].picked'), true);

  release();
  await saved;
  assert.equal(p.gets.length >= 3, true, 'after the save the card reads the person again');
  assert.equal(p.run('keepReadyView.lists[0].picked'), false, 'the fake server still holds no picks, so the read now draws');
});
