// Runs admin.js's Recently removed block (now on Library health) against trash answers shaped like
// the server's, and reads index.html for where the section sits.
//
//   node --test octo/wwwroot/admin/tests/trash_on_health.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../admin.js', import.meta.url), 'utf8');
const html = readFileSync(new URL('../index.html', import.meta.url), 'utf8');

function cut(text, from, to, name) {
  const start = text.indexOf(from);
  const end = text.indexOf(to, start + from.length);
  assert.ok(start > 0 && end > start, `${from} is in ${name}, before ${to}`);
  return text.slice(start, end);
}
const between = (from, to) => cut(source, from, to, 'admin.js');

const ERRORS = between('// ── Errors', '// ── end Errors');
const TRASH = between('// ── Recently removed', '// Charts card: Popular right now');
const FETCH = between('async function parityFetch(', 'const parityJson = ');
const FOLLOW = between('function followHealthRun(run, undoCount) {', 'async function pollHealthRun() {');
const HEALTH_PANE = cut(html, '<section data-pane="health">', '<section data-pane="libraryactions">', 'index.html');
const ACTIONS_PANE = cut(html, '<section data-pane="libraryactions">', '<!-- ─── LIDARR', 'index.html');

const esc = text => String(text ?? '').replace(/[&<>"']/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
const settle = () => new Promise(resolve => setImmediate(resolve));

// A fetch Response as admin.js reads it; no body means the server sent none.
function respond(status, body) {
  return {
    ok: status >= 200 && status < 300,
    status,
    headers: { get: name => (String(name).toLowerCase() === 'content-type' && body !== undefined ? 'application/json' : null) },
    json: async () => { if (body === undefined) throw new SyntaxError('Unexpected end of JSON input'); return body; },
    text: async () => (body === undefined ? '' : JSON.stringify(body)),
    clone() { return respond(status, body); },
  };
}

function trashPage() {
  const listeners = {};
  const element = id => ({ innerHTML: '', textContent: '', addEventListener: (kind, fn) => { listeners[`${id} ${kind}`] = fn; } });
  const els = {};
  for (const id of ['trash-list', 'trash-summary', 'trash-refresh', 'health-foot-keep']) els[id] = element(id);
  const pane = { active: false };
  pane.classList = { contains: () => pane.active };
  let observed = null;
  const calls = [];
  const notes = [];
  const toasts = [];
  let answers = [];
  const context = {
    console,
    findEl: id => els[id] ?? null,
    document: {
      getElementById: id => els[id] ?? null,
      querySelector: selector => (selector === 'section[data-pane="health"]' ? pane : null),
    },
    MutationObserver: class { constructor(fn) { observed = fn; } observe() {} },
    ready: Promise.resolve(),
    stateBlock: (kind, text) => `[${kind}] ${text}`,
    escapeHtml: esc,
    icon: () => '',
    relTime: () => '2 days ago',
    note: (anchor, text, kind) => notes.push({ anchor, text, kind }),
    toast: (text, kind) => toasts.push({ text, kind }),
    parityJson: body => ({ method: 'POST', body: JSON.stringify(body) }),
    parityError: async () => 'parityError words',
  };
  vm.createContext(context);
  vm.runInContext(ERRORS, context);
  context.parityFetch = async (path, options, holder, flags) => { calls.push({ path, flags }); return answers.shift(); };
  vm.runInContext(TRASH, context);
  return {
    context, els, listeners, calls, notes, toasts,
    answer: (...next) => { answers = next; },
    open: () => { pane.active = true; observed(); },
  };
}

const song = {
  id: 's1', key: 'k1', title: 'Teardrop', artist: 'Massive Attack', album: 'Mezzanine',
  removedAt: '2026-12-01T10:00:00Z', removedBy: 'Library health', via: 'dashboard', goneAt: null, kind: 'removed', sidecars: [],
};

test('Recently removed sits on Library health, after the findings and outside them', () => {
  assert.ok(HEALTH_PANE.includes('<div class="set-section" id="trash-section" data-spot="recently-removed">'));
  const body = HEALTH_PANE.indexOf('<div id="health-body">');
  const foot = HEALTH_PANE.indexOf('id="health-foot"');
  const trash = HEALTH_PANE.indexOf('id="trash-section"');
  assert.ok(body > 0 && foot > body && trash > foot, 'body, then the foot line, then the trash');
  assert.ok(!HEALTH_PANE.slice(body, foot).includes('trash-section'));
  for (const id of ['trash-section', 'trash-list', 'trash-summary']) assert.ok(!ACTIONS_PANE.includes(id), `${id} left Library actions`);
  assert.ok(HEALTH_PANE.includes('<div class="set-info-d" id="trash-summary">Needs your Navidrome admin sign-in.</div>'));
  assert.ok(HEALTH_PANE.includes(`<p class="set-desc health-foot" id="health-foot"><span id="health-foot-keep">Fixes move files to Octo's trash.</span> Put them back from <a class="link-button" href="#health/recently-removed">Recently removed below</a>.`));
  assert.ok(!html.includes('health-trash-link') && !source.includes('health-trash-link'));
});

test('opening Library health reads the trash with no sign-in box; a missing sign-in shows a line and Sign in', async () => {
  const t = trashPage();
  t.answer(respond(401, { error: 'Sign in first.' }));
  t.open();
  await settle();
  assert.equal(t.calls.length, 1);
  assert.equal(t.calls[0].path, '/api/admin/trash');
  assert.equal(t.calls[0].flags.ask, false);
  assert.equal(t.els['trash-summary'].innerHTML, 'Needs your Navidrome admin sign-in. <button type="button" class="link-button" data-trash-signin>Sign in</button>');
  assert.equal(t.els['trash-list'].innerHTML, '');

  // Sign in is a person asking, so the same read may now prompt.
  t.answer(respond(200, { songs: [], keepDays: 30 }));
  t.listeners['trash-summary click']({ target: { closest: selector => (selector === '[data-trash-signin]' ? {} : null) } });
  await settle();
  assert.equal(t.calls[1].flags.ask, true);
  // Refresh asks too.
  t.answer(respond(200, { songs: [], keepDays: 30 }));
  t.listeners['trash-refresh click']({});
  await settle();
  assert.equal(t.calls[2].flags.ask, true);
});

test('every removal is drawn, dashboard fixes included, with no rehearsal notice and a Change how long link', async () => {
  const t = trashPage();
  t.answer(respond(200, { songs: [song], keepDays: 30, dryRun: true }));
  await t.context.loadTrash();
  const list = t.els['trash-list'].innerHTML;
  assert.ok(list.includes('Teardrop') && list.includes('data-trash-restore="s1"'));
  assert.ok(list.includes('Removed 2 days ago by Library health'));
  assert.doesNotMatch(list, /rehears|notice/i);
  assert.equal(t.els['trash-summary'].innerHTML, '1 song in the trash. The sweep deletes a song 30 days after it was removed. <a class="link-button" href="#libraryactions/history">Change how long</a>');
  assert.equal(t.els['health-foot-keep'].textContent, "Fixes move files to Octo's trash for 30 days.");
});

test('the foot line names the keep days, one day, or that removed files stay', async () => {
  for (const [keepDays, words] of [[1, "Fixes move files to Octo's trash for 1 day."], [0, "Fixes move files to Octo's trash, where they stay."]]) {
    const t = trashPage();
    t.answer(respond(200, { songs: [], keepDays }));
    await t.context.loadTrash();
    assert.equal(t.els['health-foot-keep'].textContent, words);
    assert.equal(t.els['trash-list'].innerHTML, '[empty] Nothing has been removed lately.');
  }
});

test('a trash read that fails says what to do, or shows the server\'s words', async () => {
  const t = trashPage();
  t.answer(respond(500));
  await t.context.loadTrash();
  assert.equal(t.els['trash-summary'].textContent, 'Needs your Navidrome admin sign-in.');
  assert.equal(t.els['trash-list'].innerHTML, '[error] Octo could not read the trash. Try Refresh.');
  t.answer(respond(403, { error: 'Only a Navidrome admin can see the trash.' }));
  await t.context.loadTrash();
  assert.equal(t.els['trash-list'].innerHTML, '[error] Only a Navidrome admin can see the trash.');
});

test('a Put back that did not apply is an error note, never an info note', async () => {
  const t = trashPage();
  const button = { disabled: false, dataset: { trashRestore: 's1' } };
  const target = { closest: selector => (selector === '[data-trash-restore]' ? button : null) };

  t.answer(respond(200, { state: 'rehearsed', detail: 'Would put Teardrop back.' }));
  await t.listeners['trash-list click']({ target });
  assert.deepEqual(t.notes.map(n => [n.text, n.kind]), [['Would put Teardrop back.', 'error']]);
  assert.equal(button.disabled, false);

  t.answer(respond(200, { state: 'skipped' }));
  await t.listeners['trash-list click']({ target });
  assert.deepEqual([t.notes[1].text, t.notes[1].kind], ['Octo could not put this song back. Try again.', 'error']);

  t.answer(respond(500));
  await t.listeners['trash-list click']({ target });
  assert.deepEqual([t.notes[2].text, t.notes[2].kind], ['Octo could not put this song back. Try again.', 'error']);

  t.answer(respond(200, { state: 'applied', detail: 'Put back.' }), respond(200, { songs: [], keepDays: 30 }));
  await t.listeners['trash-list click']({ target });
  assert.equal(t.toasts.at(-1).text, 'Put back. Navidrome shows it after its next scan.');
  assert.equal(t.calls.at(-1).path, '/api/admin/trash');
});

test('parityFetch asks for a sign-in on a 401 only when ask is not false', async () => {
  let prompts = 0;
  const context = { browseAuthenticate: async () => { prompts += 1; return false; } };
  vm.createContext(context);
  vm.runInContext(FETCH, context);
  context.api = async () => respond(401);
  assert.equal((await context.parityFetch('/api/admin/trash', {}, null, { ask: false })).status, 401);
  assert.equal(prompts, 0);
  await context.parityFetch('/api/admin/trash', {}, null);
  assert.equal(prompts, 1);
});

test('a fix that ends reads Recently removed again with no sign-in box; a lookup does not', () => {
  const reads = [];
  const context = {
    clearTimeout: () => {},
    healthTimer: null,
    renderHealthRun: () => {},
    healthPaneOpen: () => true,
    healthHandledRun: 'earlier',
    ambientStoreGet: () => null,
    renderHealthLookups: () => {},
    HEALTH_CLOSED_LOOKUP_KEY: 'octo.health.closedLookup',
    showHealthResult: () => {},
    loadTrash: flags => reads.push(flags),
  };
  vm.createContext(context);
  vm.runInContext(FOLLOW, context);
  const now = new Date().toISOString();
  context.followHealthRun({ id: 'r1', state: 'done', kind: 'fix', summary: 'Fixed 2 songs.', finishedUtc: now }, 1);
  assert.equal(reads.length, 1);
  assert.equal(reads[0].ask, false);
  context.followHealthRun({ id: 'r2', state: 'done', kind: 'lookup', finishedUtc: now }, 0);
  assert.equal(reads.length, 1);
});

test('the Recently removed marker line stays, for the slices that end at it', () => {
  assert.match(source, /\n\/\/ ── Recently removed/);
});
