// The Edit settings.json view (the Settings file block of admin.js), run in a vm against answers
// built from the settings-file contract fixtures: its route, the version sent back as If-Match, the
// 409, 428, 400 and 500 answers, the broken-file and missing-file lines, the save confirm, and the
// editor's unsaved mark.
//
//   node --test wwwroot/admin/tests/raw_config_save.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../admin.js', import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const fixture = name => JSON.parse(readFileSync(new URL(`./fixtures/contract/${name}`, import.meta.url), 'utf8'));

function between(from, to) {
  const start = source.indexOf(from);
  const end = source.indexOf(to, start + from.length);
  assert.ok(start > 0 && end > start, `${from} is in admin.js`);
  return source.slice(start, end);
}

const ERRORS = between('// ── Errors\n', '// ── end Errors\n');
const SETTINGS_FILE = between('// ── Settings file\n', '// ── end Settings file\n');

const CONFLICT = 'settings.json changed since you opened it. Reload to see the new text, or save yours over it.';
const TEXT = '{\n  "Lidarr": {}\n}\n';
const LOADED = { ...fixture('settings-file.json'), text: TEXT, source: 'file', version: 'v1', path: '/app/config/settings.json', install: 'docker', error: null };
const SAVED = version => ({ ok: true, version, bytes: 19 });

// A fake answer: `status` and a JSON body.
const reply = (status, body) => ({ ok: status >= 200 && status < 300, status, json: async () => body });

// A fake page element: the fields the block reads and writes, its class list and its listeners.
function element(extra = {}) {
  const classes = new Set();
  const handlers = {};
  return {
    hidden: false,
    disabled: false,
    value: '',
    textContent: '',
    innerHTML: '',
    classList: {
      add: name => classes.add(name),
      remove: name => classes.delete(name),
      contains: name => classes.has(name),
      toggle: (name, on = !classes.has(name)) => { if (on) classes.add(name); else classes.delete(name); return on; },
    },
    addEventListener: (type, fn) => { handlers[type] = fn; },
    handlers,
    ...extra,
  };
}

// The block run against a fake page. `answers` go out in order, one per api call (an Error is
// thrown instead); `confirms` are the confirm dialog's answers in order; `unsaved` holds the page
// titles of card forms with unsaved edits.
function world({ answers = [], confirms = [], unsaved = [] } = {}) {
  const calls = { api: [], confirm: [], loadSettings: 0, refreshStatus: 0, refreshLibraryStatus: 0, navDirty: 0, caret: [] };
  const editor = element({ focus() {}, setSelectionRange: (from, to) => calls.caret.push([from, to]) });
  const submit = element();
  const form = element({ querySelector: selector => (selector === 'button[type="submit"]' ? submit : null) });
  const ids = {
    'raw-editor': editor,
    'raw-error': element({ hidden: true }),
    'raw-form': form,
    'raw-saved-status': element(),
    'raw-unreadable': element({ hidden: true }),
    'raw-missing': element({ hidden: true }),
    'raw-reload': element(),
  };
  const cards = unsaved.map(title => ({
    closest: selector => (selector === 'section[data-pane]'
      ? { querySelector: tag => (tag === 'h1' ? { textContent: ` ${title} ` } : null) }
      : null),
  }));
  const context = {
    console: { warn() {} },
    document: {
      getElementById: id => ids[id] ?? null,
      // Only the card-form query is answered: a query that also takes the editor's form finds nothing.
      querySelectorAll: selector => (selector === 'form[data-section].unsaved' ? cards : []),
    },
  };
  vm.createContext(context);
  vm.runInContext(ERRORS, context);
  Object.assign(context, {
    api: async (url, options = {}) => {
      calls.api.push({ url, method: options.method ?? 'GET', headers: { ...options.headers }, body: options.body });
      const next = answers.shift();
      assert.ok(next, `an answer is ready for call ${calls.api.length} to ${url}`);
      if (next instanceof Error) throw next;
      return next;
    },
    askConfirm: async (title, body, label, danger) => {
      calls.confirm.push({ title, body, label, danger });
      return confirms.shift() ?? false;
    },
    loadSettings: async () => { calls.loadSettings += 1; },
    refreshStatus: () => { calls.refreshStatus += 1; },
    refreshLibraryStatus: () => { calls.refreshLibraryStatus += 1; },
    updateNavDirty: () => { calls.navDirty += 1; },
    icon: name => `<${name}>`,
    esc: text => String(text),
  });
  vm.runInContext(`${SETTINGS_FILE}\nthis.rawState = () => ({ dirty: rawDirty, version: rawVersion });`, context);
  const save = () => form.handlers.submit({ preventDefault() {} });
  const type = text => { editor.value = text; editor.handlers.input(); };
  return { context, calls, ids, editor, form, submit, save, type, rawState: () => context.rawState() };
}

test('the editor reads settings.json from its own route and sends its version back with each save', async () => {
  const w = world({ answers: [reply(200, LOADED), reply(200, SAVED('v2')), reply(200, SAVED('v3'))], confirms: [true, true] });
  assert.equal(await w.context.loadRawConfig(), true);
  assert.deepEqual(w.calls.api[0], { url: '/api/admin/settings-file', method: 'GET', headers: {}, body: undefined });
  assert.equal(w.editor.value, TEXT);
  assert.equal(w.ids['raw-unreadable'].hidden, true);
  assert.equal(w.ids['raw-missing'].hidden, true);
  await w.save();
  assert.equal(w.ids['raw-error'].hidden, true);
  assert.equal(w.rawState().dirty, false);
  assert.equal(w.calls.api[1].url, '/api/admin/settings-file');
  assert.equal(w.calls.api[1].method, 'PUT');
  assert.equal(w.calls.api[1].headers['If-Match'], 'v1');
  assert.equal(w.calls.api[1].body, TEXT);
  assert.match(w.ids['raw-saved-status'].innerHTML, /<span>Saved at .+, 19 bytes<\/span>/);
  assert.equal(w.calls.loadSettings, 1);
  assert.equal(w.calls.refreshStatus, 1);
  assert.equal(w.calls.refreshLibraryStatus, 1);
  assert.equal(w.submit.disabled, false);
  await w.save();
  assert.equal(w.calls.api[2].headers['If-Match'], 'v2', 'the next save sends the version the last one answered');
});

test('a 409 asks before saving over the file, and Save over it sends If-Match: *', async () => {
  const conflict = { ...fixture('settings-file-409.json'), error: CONFLICT, version: 'v9' };
  const w = world({ answers: [reply(200, LOADED), reply(409, conflict), reply(200, SAVED('v10'))], confirms: [true, true] });
  await w.context.loadRawConfig();
  w.type('{"Lidarr": {"BaseUrl": "http://lidarr:8686"}}');
  await w.save();
  assert.deepEqual(w.calls.confirm[1], { title: 'settings.json changed', body: CONFLICT, label: 'Save over it', danger: true });
  assert.equal(w.calls.api[2].headers['If-Match'], '*');
  assert.equal(w.rawState().dirty, false);
  assert.equal(w.rawState().version, 'v10');
});

test('a 409 the person declines keeps the edits and says how to see the new text', async () => {
  const conflict = { ...fixture('settings-file-409.json'), error: CONFLICT, version: 'v9' };
  const w = world({ answers: [reply(200, LOADED), reply(409, conflict)], confirms: [true, false] });
  await w.context.loadRawConfig();
  w.type('{"Lidarr": {}}');
  await w.save();
  assert.equal(w.calls.api.length, 2, 'nothing is sent again');
  assert.equal(w.ids['raw-error'].hidden, false);
  assert.equal(w.ids['raw-error'].textContent, 'Not saved. Reload from disk to see the new text.');
  assert.equal(w.rawState().dirty, true);
  assert.equal(w.form.classList.contains('unsaved'), true);
});

test('a file that was never read is saved with no If-Match, and the 428 shows the server words', async () => {
  const w = world({ answers: [reply(500, {}), reply(428, { error: 'Reload this page, then save again.' })], confirms: [true] });
  assert.equal(await w.context.loadRawConfig(), false);
  assert.equal(w.ids['raw-error'].textContent, 'Octo could not read settings.json. Try Reload from disk.');
  w.type('{}');
  await w.save();
  assert.equal(Object.hasOwn(w.calls.api[1].headers, 'If-Match'), false);
  assert.equal(w.ids['raw-error'].textContent, 'Reload this page, then save again.');
  assert.equal(w.ids['raw-error'].hidden, false);
});

test("a 400 shows the server's words and moves the caret to the line and column it names", async () => {
  const words = "This isn't valid JSON. Look near line 2, column 3.";
  const w = world({ answers: [reply(200, LOADED), reply(400, { error: words, line: 2, column: 3 })], confirms: [true] });
  await w.context.loadRawConfig();
  w.type('{\n  "a": 1\n}');
  await w.save();
  assert.equal(w.ids['raw-error'].textContent, words);
  assert.deepEqual(w.calls.caret, [[4, 4]]);
});

test('a failed save shows the server words, or the fallback, or the no-answer words', async () => {
  const cantWrite = "Octo couldn't save settings.json. Check that Octo can write to its config folder.";
  const unanswered = Object.assign(new Error('Failed to fetch'), { noAnswer: true });
  const w = world({
    answers: [reply(200, LOADED), reply(500, { error: cantWrite }), reply(500, { error: 'HTTP 500 Internal Server Error' }), unanswered],
    confirms: [true, true, true],
  });
  await w.context.loadRawConfig();
  w.type('{}');
  await w.save();
  assert.equal(w.ids['raw-error'].textContent, cantWrite);
  await w.save();
  assert.equal(w.ids['raw-error'].textContent, 'Octo could not save settings.json. Try again.');
  await w.save();
  assert.equal(w.ids['raw-error'].textContent, "Octo didn't answer. If it's restarting, wait a moment and try again.");
  assert.equal(w.rawState().dirty, true);
  assert.equal(w.submit.disabled, false);
});

test("a broken file shows its own text with the line and column; a missing one says where values come from", async () => {
  const broken = { ...fixture('settings-file-unreadable.json'), text: '{ "Lidarr": ', source: 'unreadable', version: 'v4', error: { line: 1, column: 13 } };
  const w = world({ answers: [reply(200, broken)] });
  await w.context.loadRawConfig();
  assert.equal(w.editor.value, '{ "Lidarr": ');
  assert.equal(w.ids['raw-unreadable'].hidden, false);
  assert.equal(w.ids['raw-unreadable'].textContent, "settings.json isn't valid JSON. Look near line 1, column 13, fix the text below, and save.");
  assert.equal(w.ids['raw-missing'].hidden, true);

  const missing = { ...fixture('settings-file.json'), text: '{}\n', source: 'missingFile', version: 'missing', error: null };
  const m = world({ answers: [reply(200, missing)] });
  await m.context.loadRawConfig();
  assert.equal(m.ids['raw-missing'].hidden, false);
  assert.equal(m.ids['raw-unreadable'].hidden, true);
});

test('the save confirm names each page with unsaved cards once, and never the editor itself', async () => {
  const w = world({ answers: [reply(200, LOADED), reply(200, SAVED('v2'))], confirms: [true], unsaved: ['Lidarr', 'Radio', 'Lidarr'] });
  await w.context.loadRawConfig();
  w.type('{"Lidarr": {}}');
  await w.save();
  assert.deepEqual(w.calls.confirm[0], {
    title: 'Save settings.json?',
    body: 'Octo saves exactly this text and applies it. A value in this file wins over the same value in your environment. Unsaved changes on Lidarr and Radio are lost, because every card reloads.',
    label: 'Save file',
    danger: true,
  });

  const clean = world({ answers: [reply(200, LOADED), reply(200, SAVED('v2'))], confirms: [true] });
  await clean.context.loadRawConfig();
  clean.type('{"Lidarr": {}}');
  await clean.save();
  assert.equal(clean.calls.confirm[0].body, 'Octo saves exactly this text and applies it. A value in this file wins over the same value in your environment.');
  assert.equal(clean.calls.confirm[0].danger, false);
  assert.doesNotMatch(clean.calls.confirm[0].body, /overrides|\.env/);
});

test('typing marks the editor unsaved with the sidebar dot; a save and a reload from disk clear it', async () => {
  const w = world({ answers: [reply(200, LOADED), reply(200, SAVED('v2')), reply(200, LOADED)], confirms: [true, true] });
  await w.context.loadRawConfig();
  const before = w.calls.navDirty;
  w.type('{"Lidarr": {}}');
  assert.equal(w.rawState().dirty, true);
  assert.equal(w.form.classList.contains('unsaved'), true);
  assert.ok(w.calls.navDirty > before, 'the sidebar dot is redrawn');
  await w.save();
  assert.equal(w.form.classList.contains('unsaved'), false);

  w.type('{"Lidarr": {"a": 1}}');
  assert.equal(w.form.classList.contains('unsaved'), true);
  await w.ids['raw-reload'].handlers.click();
  assert.deepEqual(w.calls.confirm[1], { title: 'Discard your edits?', body: 'settings.json is read again from disk.', label: 'Discard edits', danger: true });
  assert.equal(w.form.classList.contains('unsaved'), false);
  assert.equal(w.editor.value, TEXT);
  assert.match(w.ids['raw-saved-status'].innerHTML, /Reloaded from disk/);
});

test("the live check speaks the server's words, and a problem stops Save file before it asks", async () => {
  const w = world({ answers: [reply(200, LOADED)] });
  await w.context.loadRawConfig();
  assert.equal(w.context.rawJsonProblem(''), 'The text is empty. Write {} for a settings file with no settings.');
  assert.equal(w.context.rawJsonProblem('{\n  "a": 1,\n}'), "This isn't valid JSON. Look near line 3, column 1.");
  assert.equal(w.context.rawJsonProblem('[1]'), 'settings.json must be one JSON object, starting with { and ending with }.');
  assert.equal(w.context.rawJsonProblem('{"a": 1}'), '');
  w.type('[1]');
  assert.equal(w.ids['raw-error'].textContent, 'settings.json must be one JSON object, starting with { and ending with }.');
  assert.equal(w.ids['raw-error'].hidden, false);
  await w.save();
  assert.equal(w.calls.confirm.length, 0);
  assert.equal(w.calls.api.length, 1);
  w.type('{"a": 1}');
  assert.equal(w.ids['raw-error'].hidden, true);
});
