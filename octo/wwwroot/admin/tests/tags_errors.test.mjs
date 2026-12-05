// Runs the genre preset, the genre re-tag, Mark explicit songs and Small covers requests of admin.js
// (from `// Fetched, never duplicated here` to `document.getElementById('genre-add-custom')`, from
// `// ---- Genre backfill` to `// ---- Tidy the library`, and from `// ---- Mark explicit songs` to
// `// ---- Library actions`) with the Errors block, against refused answers.
//   node --test octo/wwwroot/admin/tests/tags_errors.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../admin.js', import.meta.url), 'utf8').replace(/\r\n/g, '\n');

function slice(startText, endText) {
  const start = source.indexOf(startText);
  const end = source.indexOf(endText, start + 1);
  assert.ok(start > 0 && end > start, `${startText} to ${endText} is in admin.js`);
  return source.slice(start, end);
}

const errors = slice('// ── Errors', '// ── end Errors');
const preset = slice('// Fetched, never duplicated here', "document.getElementById('genre-add-custom')");
const backfill = slice('// ---- Genre backfill', '// ---- Tidy the library');
const explicitAndCovers = slice('// ---- Mark explicit songs', '// ---- Library actions');

const answer = (status, body) => ({
  ok: status >= 200 && status < 300,
  status,
  headers: { get: name => (String(name).toLowerCase() === 'content-type' ? 'application/json' : null) },
  json: async () => body,
  text: async () => JSON.stringify(body),
  clone() { return answer(status, body); },
});

function element() {
  const handlers = {};
  const el = {
    value: '',
    checked: false,
    hidden: false,
    disabled: false,
    innerHTML: '',
    textContent: '',
    dataset: {},
    handlers,
    addEventListener(type, handler) { handlers[type] = handler; },
    closest: () => el,
    querySelector: () => null,
    querySelectorAll: () => [],
  };
  return el;
}

function page() {
  const byId = {};
  const notes = [];
  const shared = element();
  const context = {
    console: { warn() {}, log() {}, error() {} },
    document: {
      getElementById: id => (byId[id] ??= element()),
      querySelector: () => shared,
      querySelectorAll: () => [],
      createElement: () => element(),
    },
    window: { matchMedia: () => ({ matches: true }) },
    note: (holder, text, kind) => notes.push({ text, kind }),
    noteOrToast: (holder, text, kind) => notes.push({ text, kind }),
    esc: text => String(text),
    icon: () => '',
    plural: (n, one, many) => `${n} ${n === 1 ? one : many}`,
    askConfirm: async () => true,
    askDialog: async () => '',
    browseAuthenticate: async () => false,
    syncSegment() {},
    syncSegments() {},
    setInterval: () => 1,
    clearInterval() {},
    setTimeout: callback => { callback(); return 1; },
    requestAnimationFrame: callback => callback(),
    genreRules: [],
    readGenreMappingRows() {},
    renderGenreMappings() {},
    normalizeGenreRule: rule => rule,
  };
  vm.createContext(context);
  vm.runInContext(errors, context);
  vm.runInContext(preset, context);
  vm.runInContext(backfill, context);
  vm.runInContext(explicitAndCovers, context);
  return { byId, notes, context };
}

const AGAIN = "Couldn't do that. Try again in a moment.";
const sites = [
  ['the broad preset', 'genre-preset-broad', 'Octo could not load the preset. Try again.'],
  ['a genre re-tag preview', 'genre-backfill-preview', 'Octo could not start it. Try again.'],
  ['cancelling a genre re-tag', 'genre-backfill-cancel', 'Octo could not stop it. Try again.'],
  ['resuming a genre re-tag', 'genre-backfill-resume', AGAIN],
  ['undoing a genre re-tag', 'genre-backfill-undo', AGAIN],
  ['looking up explicit songs', 'explicit-backfill-preview', 'Octo could not do that. Try again.'],
  ['a cover scan', 'cover-scan', 'Octo could not start it. Try again.'],
  ['resuming covers', 'cover-resume', AGAIN],
  ['undoing covers', 'cover-undo', AGAIN],
];

for (const [what, id, fallback] of sites) {
  test(`${what}: a 500 with no words shows the fallback, a refusal shows the server's words`, async () => {
    const view = page();
    view.context.api = async () => answer(500, {});
    await view.byId[id].handlers.click({ preventDefault() {} });
    assert.deepEqual(view.notes.at(-1), { text: fallback, kind: 'error' });

    view.context.api = async () => answer(409, { error: 'Another run is going. Wait for it to finish.' });
    await view.byId[id].handlers.click({ preventDefault() {} });
    assert.deepEqual(view.notes.at(-1), { text: 'Another run is going. Wait for it to finish.', kind: 'error' });
    assert.ok(view.notes.every(entry => !/HTTP|\b500\b|\b409\b/.test(entry.text)), 'no status code reaches the page');
  });
}

test('the broad preset says Octo did not answer when the request never arrives', async () => {
  const view = page();
  view.context.api = async () => { throw Object.assign(new Error('Failed to fetch'), { noAnswer: true }); };
  await view.byId['genre-preset-broad'].handlers.click();
  assert.equal(view.notes.at(-1).text, vm.runInContext('NO_ANSWER', view.context));
});
