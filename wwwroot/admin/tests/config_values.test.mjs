// The Values in use view (the Config words, Values in use and Settings file views blocks of
// admin.js), run in a vm against answers built from the config-sources contract fixture: the From
// words per row kind and install, the filters, "Not set", the pinned notice and Let .env decide,
// the read on every show, a failed read, and a broken settings.json.
//
//   node --test wwwroot/admin/tests/config_values.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const read = name => readFileSync(new URL(`../${name}`, import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const source = read('admin.js');
const html = read('index.html');
const css = read('admin.css');
const FIXTURE = JSON.parse(readFileSync(new URL('./fixtures/contract/config-sources.json', import.meta.url), 'utf8'));

function between(from, to) {
  const start = source.indexOf(from);
  const end = source.indexOf(to, start + from.length);
  assert.ok(start > 0 && end > start, `${from} is in admin.js`);
  return source.slice(start, end);
}

const ERRORS = between('// ── Errors\n', '// ── end Errors\n');
const ESCAPE = between('function escapeHtml(s) {', 'function relTime(iso) {');
const WORDS = between('// ── Config words\n', '// ── end Config words\n');
const VALUES = between('// ── Values in use\n', '// ── end Values in use\n');
const VIEWS = between('// ── Settings file views\n', '// ── end Settings file views\n');

// One fixture row of the kind `test` picks.
function kind(test, what) {
  const row = FIXTURE.keys.find(test);
  assert.ok(row, `config-sources.json holds ${what}`);
  return row;
}

// One row of each kind the fixture guarantees, with names and values set here.
const ROWS = {
  pinned: { ...kind(r => r.Pinned === true, 'a pinned row'), Key: 'Lidarr:BaseUrl', Value: 'http://lidarr:8686' },
  sameAsDefault: { ...kind(r => r.Source === 'file' && r.SameAsDefault === true && !r.Pinned, 'a file row equal to its default'), Key: 'Server:Port', Value: '5274' },
  file: { ...kind(r => r.Source === 'file' && r.SameAsDefault === false && !r.Pinned && !r.IsSecret, 'a plain file row'), Key: 'Library:Path', Value: '/music' },
  environment: { ...kind(r => r.Source === 'environment' && !r.IsSecret, 'an environment row'), Key: 'Navidrome:Url', Value: 'http://navidrome:4533' },
  default: { ...kind(r => r.Source === 'default' && !r.IsSecret, 'a default row'), Key: 'Radio:Size', Value: '50' },
  secret: { ...kind(r => r.IsSecret === true, 'a secret row'), Key: 'Lidarr:ApiKey', Value: '(saved, not shown)' },
};

const DOCKER_ENV = 'Environment (docker-compose.yml or .env)';
const UNPIN_CONFLICT = 'settings.json changed meanwhile. The list is up to date now; press Let .env decide again.';

// A config-sources answer: the fixture with `keys`, its pinned list, and the version set here.
function answer(keys = Object.values(ROWS), extra = {}) {
  return { ...FIXTURE, keys, pinned: keys.filter(row => row.Pinned).map(row => row.Key), fileSource: 'file', version: 'cs1', ...extra };
}

const reply = (status, body) => ({ ok: status >= 200 && status < 300, status, json: async () => body });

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
      contains: name => classes.has(name),
      toggle: (name, on = !classes.has(name)) => { if (on) classes.add(name); else classes.delete(name); return on; },
    },
    addEventListener: (type, fn) => { handlers[type] = fn; },
    handlers,
    ...extra,
  };
}

// The table: every child it was given (rows and state lines), each able to remove itself.
function table() {
  const children = [];
  return element({
    children,
    querySelectorAll: () => children.slice(),
    appendChild: child => {
      children.push(child);
      child.remove = () => children.splice(children.indexOf(child), 1);
    },
  });
}

// The blocks run against a fake page. `answers` go out in order, one per api call (an Error is
// thrown instead); `confirms` are the confirm dialog's answers.
function world({ answers = [], confirms = [], install = 'docker' } = {}) {
  const calls = { api: [], confirm: [], notes: [], rawLoads: 0, loadSettings: 0, refreshStatus: 0, refreshLibraryStatus: 0 };
  const hooks = {};
  const ids = {
    'config-table': table(),
    'config-search': element(),
    'config-from-filter': element(),
    'config-from-pick': element(),
    'config-unreadable': element({ hidden: true }),
    'config-pinned': element({ hidden: true }),
    'config-pinned-words': element(),
    'config-unpin': element(),
    'config-unpin-held': element({ hidden: true }),
    'config-env-rank': element(),
  };
  const context = {
    console: { warn() {} },
    document: { getElementById: id => ids[id] ?? null, createElement: () => ({ className: '', innerHTML: '' }) },
    currentSettings: { _meta: { Install: install, ConfigFilePath: '/app/config/settings.json' } },
    rawDirty: false,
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
    askConfirm: async (title, body, label) => {
      calls.confirm.push({ title, body, label });
      return confirms.shift() ?? false;
    },
    noteOrToast: (anchor, text, tone) => calls.notes.push({ text, tone, afterCalls: calls.api.length }),
    loadRawConfig: async () => { calls.rawLoads += 1; return true; },
    loadSettings: async () => { calls.loadSettings += 1; },
    refreshStatus: () => { calls.refreshStatus += 1; },
    refreshLibraryStatus: () => { calls.refreshLibraryStatus += 1; },
    stateBlock: (tone, text) => `[${tone}] ${text}`,
    pageViews: { onShow: (pane, view, fn) => { hooks[`${pane}/${view}`] = fn; } },
  });
  vm.runInContext(`${ESCAPE}\n${WORDS}\n${VALUES}\n${VIEWS}`, context);
  const show = () => hooks['raw/values']();
  return { context, calls, ids, hooks, show };
}

const text = markup => markup.replace(/<wbr>/g, '').replace(/<[^>]*>/g, '')
  .replace(/&lt;/g, '<').replace(/&gt;/g, '>').replace(/&quot;/g, '"').replace(/&#39;/g, "'").replace(/&amp;/g, '&');

// The drawn rows, cell by cell.
function shown(w) {
  return w.ids['config-table'].children.filter(child => child.className === 'config-row').map(row => {
    const cells = [...row.innerHTML.matchAll(/<span class="([^"]*)">([\s\S]*?)<\/span>/g)];
    return { key: text(cells[0][2]), valueClass: cells[1][1], value: text(cells[1][2]), fromClass: cells[2][1], from: text(cells[2][2]) };
  });
}
const states = w => w.ids['config-table'].children.filter(child => child.className === 'config-loading').map(child => child.innerHTML);
const fromOf = (w, key) => shown(w).find(row => row.key === key)?.from;

test('the From column gives each fixture row kind its words on a Docker install', async () => {
  const w = world({ answers: [reply(200, answer())] });
  await w.show();
  assert.equal(w.calls.api[0].url, '/api/admin/config-sources');
  assert.equal(fromOf(w, 'Lidarr:BaseUrl'), 'settings.json');
  assert.equal(fromOf(w, 'Server:Port'), 'settings.json (same as default)');
  assert.equal(fromOf(w, 'Library:Path'), 'settings.json');
  assert.equal(fromOf(w, 'Navidrome:Url'), DOCKER_ENV);
  assert.equal(fromOf(w, 'Radio:Size'), 'Default');
  assert.ok(shown(w).every(row => row.fromClass === 'from config-from'));
  assert.equal(shown(w).find(row => row.key === 'Lidarr:ApiKey').valueClass, 'value secret');
});

test('a native install names no compose file: the From word, Which one wins and the pinned notice', async () => {
  const w = world({ answers: [reply(200, answer())], install: 'native' });
  await w.show();
  assert.equal(fromOf(w, 'Navidrome:Url'), 'Environment');
  assert.equal(w.ids['config-pinned-words'].textContent, '1 setting in settings.json repeats what your environment sets, so changing it in the environment does nothing.');
  w.context.fillConfigWhere({ Install: 'native', ConfigFilePath: '/var/lib/octo/settings.json' });
  assert.equal(w.ids['config-env-rank'].innerHTML, 'Environment variables.');
  for (const words of [fromOf(w, 'Navidrome:Url'), w.ids['config-pinned-words'].textContent, w.ids['config-env-rank'].innerHTML]) {
    assert.doesNotMatch(words, /docker-compose|\.env/);
  }

  const docker = world({ answers: [reply(200, answer())] });
  await docker.show();
  assert.equal(docker.ids['config-pinned-words'].textContent, '1 setting in settings.json repeats what your environment sets, so changing it in docker-compose.yml or .env does nothing.');
  docker.context.fillConfigWhere({ Install: 'docker', ConfigFilePath: '/app/config/settings.json' });
  assert.equal(docker.ids['config-env-rank'].innerHTML, 'Environment variables, from <code>docker-compose.yml</code> or <code>.env</code>.');
});

test('a row from an older server with no SameAsDefault reads as settings.json', async () => {
  const older = { ...ROWS.sameAsDefault, Key: 'Old:Row' };
  delete older.SameAsDefault;
  const w = world({ answers: [reply(200, answer([older]))] });
  await w.show();
  assert.equal(fromOf(w, 'Old:Row'), 'settings.json');
});

test('the From filter: settings.json keeps both file words, and each choice keeps only its rows', async () => {
  const w = world({ answers: [reply(200, answer())] });
  await w.show();
  const filter = w.ids['config-from-filter'];
  const keys = () => shown(w).map(row => row.key);
  filter.value = 'file';
  filter.handlers.change();
  for (const key of ['Lidarr:BaseUrl', 'Server:Port', 'Library:Path']) assert.ok(keys().includes(key), key);
  for (const key of ['Navidrome:Url', 'Radio:Size']) assert.ok(!keys().includes(key), key);
  filter.value = 'environment';
  filter.handlers.change();
  assert.ok(keys().includes('Navidrome:Url'));
  assert.ok(shown(w).every(row => row.from === DOCKER_ENV));
  filter.value = 'default';
  filter.handlers.change();
  assert.ok(keys().includes('Radio:Size'));
  assert.ok(shown(w).every(row => row.from === 'Default'));
  filter.value = '';
  filter.handlers.change();
  assert.equal(shown(w).length, Object.keys(ROWS).length);
});

test('"Not set" shows only for an empty value, and a list shows its JSON', async () => {
  const rows = [
    { ...ROWS.file, Key: 'A:Empty', Value: '' },
    { ...ROWS.file, Key: 'A:Zero', Value: '0' },
    { ...ROWS.file, Key: 'A:Text', Value: '["x","y"]' },
    { ...ROWS.file, Key: 'A:List', Value: ['x', 'y'] },
  ];
  const w = world({ answers: [reply(200, answer(rows))] });
  await w.show();
  assert.deepEqual(shown(w).map(row => [row.key, row.value, row.valueClass]), [
    ['A:Empty', 'Not set', 'value empty'],
    ['A:Zero', '0', 'value'],
    ['A:Text', '["x","y"]', 'value'],
    ['A:List', '["x","y"]', 'value'],
  ]);
  assert.ok(w.ids['config-table'].children.every(child => !child.innerHTML.includes('(unset)')));
});

test('Find a setting matches a name or a value in any case, and says when nothing matches', async () => {
  const w = world({ answers: [reply(200, answer())] });
  await w.show();
  const search = w.ids['config-search'];
  search.value = 'LIDARR';
  search.handlers.input();
  assert.deepEqual(shown(w).map(row => row.key).sort(), ['Lidarr:ApiKey', 'Lidarr:BaseUrl']);
  search.value = 'navidrome:4533';
  search.handlers.input();
  assert.deepEqual(shown(w).map(row => row.key), ['Navidrome:Url']);
  search.value = 'no such setting';
  search.handlers.input();
  assert.equal(shown(w).length, 0);
  assert.deepEqual(states(w), ['[empty] No setting matches.']);
});

test('the pinned notice counts the pinned keys, and hides when there are none', async () => {
  const second = { ...ROWS.pinned, Key: 'Navidrome:User', Value: 'admin' };
  const w = world({ answers: [reply(200, answer([...Object.values(ROWS), second])), reply(200, answer([ROWS.file]))] });
  await w.show();
  assert.equal(w.ids['config-pinned'].hidden, false);
  assert.equal(w.ids['config-pinned-words'].textContent, '2 settings in settings.json repeat what your environment sets, so changing them in docker-compose.yml or .env does nothing.');
  await w.show();
  assert.equal(w.ids['config-pinned'].hidden, true);
});

test('Let .env decide sends the pinned keys with the list version, lists what was kept, and reloads', async () => {
  const done = { removed: ['Lidarr:BaseUrl'], kept: [{ key: 'Lidarr:ApiKey', why: 'Its value no longer matches the environment.' }], version: 'v2' };
  const w = world({ answers: [reply(200, answer()), reply(200, done), reply(200, answer([ROWS.file]))], confirms: [true] });
  await w.show();
  await w.ids['config-unpin'].handlers.click();
  assert.equal(w.calls.confirm[0].title, 'Let .env decide?');
  assert.equal(w.calls.confirm[0].body, 'Lidarr:BaseUrl\n\nThey are removed from settings.json. Each keeps the same value, now read from your environment.');
  assert.equal(w.calls.confirm[0].label, 'Let .env decide');
  assert.equal(w.calls.api[1].url, '/api/admin/settings-file/unpin');
  assert.equal(w.calls.api[1].method, 'POST');
  assert.equal(w.calls.api[1].headers['If-Match'], 'cs1');
  assert.deepEqual(JSON.parse(w.calls.api[1].body), { keys: ['Lidarr:BaseUrl'] });
  assert.equal(w.calls.api[2].url, '/api/admin/config-sources');
  assert.deepEqual(w.calls.notes, [{ text: 'Lidarr:ApiKey: Its value no longer matches the environment.', tone: 'info', afterCalls: 3 }]);
  assert.equal(w.calls.rawLoads, 1, 'a clean editor reads the file again');
  assert.equal(w.calls.loadSettings, 1, 'unpinning reloads settings');
  assert.equal(w.calls.refreshStatus, 1, 'unpinning refreshes status');
  assert.equal(w.calls.refreshLibraryStatus, 1, 'unpinning refreshes library status');
  assert.equal(w.ids['config-unpin'].disabled, false);
});

test('a 409 from Let .env decide reads the list again before its words show', async () => {
  const w = world({ answers: [reply(200, answer()), reply(409, { error: UNPIN_CONFLICT, version: 'v5' }), reply(200, answer())], confirms: [true] });
  await w.show();
  await w.ids['config-unpin'].handlers.click();
  assert.equal(w.calls.api[2].url, '/api/admin/config-sources');
  assert.deepEqual(w.calls.notes, [{ text: UNPIN_CONFLICT, tone: 'error', afterCalls: 3 }]);
  assert.equal(w.calls.rawLoads, 0);
});

test('a failed Let .env decide shows the fallback for engine text', async () => {
  const w = world({ answers: [reply(200, answer()), reply(500, { error: 'HTTP 500 Internal Server Error' })], confirms: [true] });
  await w.show();
  await w.ids['config-unpin'].handlers.click();
  assert.deepEqual(w.calls.notes.map(n => [n.text, n.tone]), [['Octo could not change settings.json. Try again.', 'error']]);
});

test('Let .env decide is held while the editor has unsaved edits', async () => {
  const w = world({ answers: [reply(200, answer())] });
  await w.show();
  w.context.rawDirty = true;
  w.context.syncUnpinHold();
  assert.equal(w.ids['config-unpin'].disabled, true);
  assert.equal(w.ids['config-unpin-held'].hidden, false);
  await w.ids['config-unpin'].handlers.click();
  assert.equal(w.calls.confirm.length, 0);
  assert.equal(w.calls.api.length, 1);
  w.context.rawDirty = false;
  w.context.syncUnpinHold();
  assert.equal(w.ids['config-unpin'].disabled, false);
  assert.equal(w.ids['config-unpin-held'].hidden, true);
});

test('each show of Values in use reads again, so a save elsewhere shows; Edit reads the file', async () => {
  const changed = { ...ROWS.file, Value: '/music/new', Source: 'environment', SameAsDefault: false, Pinned: false };
  const w = world({ answers: [reply(200, answer([ROWS.file])), reply(200, answer([changed]))] });
  await w.show();
  assert.equal(w.calls.api.length, 1);
  assert.equal(shown(w)[0].value, '/music');
  // A card is saved on another page here; nothing on this view is told.
  await w.hooks['raw/edit']();
  assert.equal(w.calls.rawLoads, 1);
  await w.show();
  assert.equal(w.calls.api.length, 2);
  assert.equal(shown(w)[0].value, '/music/new');
  assert.equal(shown(w)[0].from, DOCKER_ENV);
});

test('a read again keeps the search and the From filter', async () => {
  const w = world({ answers: [reply(200, answer()), reply(200, answer()), reply(200, answer())] });
  await w.show();
  w.ids['config-search'].value = 'lidarr';
  await w.show();
  assert.deepEqual(shown(w).map(row => row.key).sort(), ['Lidarr:ApiKey', 'Lidarr:BaseUrl']);
  w.ids['config-search'].value = '';
  w.ids['config-from-filter'].value = 'default';
  await w.show();
  assert.ok(shown(w).length > 0);
  assert.ok(shown(w).every(row => row.from === 'Default'));
});

test('a failed read after a good one clears the old rows and the notice, and shows why', async () => {
  const unanswered = Object.assign(new Error('Failed to fetch'), { noAnswer: true });
  const w = world({ answers: [reply(200, answer()), reply(500, {}), unanswered] });
  await w.show();
  assert.ok(shown(w).length > 0);
  assert.equal(w.ids['config-pinned'].hidden, false);
  await w.show();
  assert.equal(shown(w).length, 0);
  assert.equal(w.ids['config-pinned'].hidden, true);
  assert.deepEqual(states(w), ['[error] Octo could not read the values in use. Try again.']);
  await w.show();
  assert.deepEqual(states(w), ["[error] Octo didn't answer. If it's restarting, wait a moment and try again."]);
});

test('a broken settings.json resets the From filter, says so, and hides From and the pinned notice', async () => {
  const w = world({ answers: [reply(200, answer()), reply(200, answer(undefined, { fileSource: 'unreadable' }))] });
  await w.show();
  w.ids['config-from-filter'].value = 'default';
  await w.show();
  assert.equal(w.ids['config-from-filter'].value, '');
  assert.equal(w.ids['config-unreadable'].hidden, false);
  assert.equal(w.ids['config-table'].classList.contains('no-from'), true);
  assert.equal(w.ids['config-from-pick'].hidden, true);
  assert.equal(w.ids['config-pinned'].hidden, true);
  assert.equal(shown(w).length, Object.keys(ROWS).length, 'every row shows');
  assert.match(html, /<div class="notice notice-warn" id="config-unreadable" role="status" hidden><span>settings\.json can't be read\. Values below are what Octo last loaded\. <button type="button" class="link-button" data-open-tab="raw\/edit">Edit settings\.json<\/button><\/span><\/div>/);
  assert.ok(css.includes('#config-table.no-from .from { display: none; }'));
});

test('the page has the search, the From filter and the three column heads', () => {
  assert.match(html, /id="config-search" type="search" placeholder="Find a setting"/);
  assert.match(html, /<option value="">Anywhere<\/option>\s*<option value="file">settings\.json<\/option>\s*<option value="environment">Environment<\/option>\s*<option value="default">Default<\/option>/);
  assert.match(html, /<span>Setting<\/span>\s*<span>Value<\/span>\s*<span class="from">From<\/span>/);
});
