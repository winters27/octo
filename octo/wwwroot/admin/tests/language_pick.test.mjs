// Runs the tag language pick of admin.js (from `const TAG_LANGUAGES = [` to `// ---- Genre backfill`)
// against a fake select and code box, and reads its markup and the two places that call it.
//   node --test octo/wwwroot/admin/tests/language_pick.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const read = name => readFileSync(new URL(name, import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const source = read('../admin.js');
const html = read('../index.html');

const start = source.indexOf('const TAG_LANGUAGES = [');
const end = source.indexOf('// ---- Genre backfill', start);
assert.ok(start > 0 && end > start, 'the tag language pick is in admin.js');
const block = source.slice(start, end);

class FakeEvent {
  constructor(type, init = {}) {
    this.type = type;
    this.bubbles = Boolean(init.bubbles);
  }
}

function load(code = '') {
  const handlers = {};
  const pick = { value: '', addEventListener(type, handler) { handlers[type] = handler; } };
  const input = {
    value: code,
    events: [],
    focused: 0,
    dispatchEvent(event) { this.events.push({ type: event.type, bubbles: event.bubbles }); return true; },
    focus() { this.focused += 1; },
  };
  const row = { hidden: true };
  const byId = { 'f-tag-language-pick': pick, 'f-metadata-language': input, 'tag-language-code-row': row };
  const context = { document: { getElementById: id => byId[id] ?? null }, Event: FakeEvent };
  vm.createContext(context);
  const { syncLanguagePick, languages } = vm.runInContext(`${block}\n;({ syncLanguagePick, languages: TAG_LANGUAGES })`, context);
  const choose = value => {
    pick.value = value;
    handlers.change({ target: pick });
  };
  return { pick, input, row, syncLanguagePick, choose, languages: Array.from(languages) };
}

test('a saved listed code picks its language and hides the code box', () => {
  const page = load('de');
  page.syncLanguagePick();
  assert.equal(page.pick.value, 'de');
  assert.equal(page.row.hidden, true);

  const spaced = load(' FR ');
  spaced.syncLanguagePick();
  assert.equal(spaced.pick.value, 'fr');
});

test('an unlisted code picks Other and shows the code box', () => {
  const page = load('nl');
  page.syncLanguagePick();
  assert.equal(page.pick.value, 'other');
  assert.equal(page.row.hidden, false);
  assert.equal(page.input.value, 'nl');
});

test('no code is Automatic', () => {
  const page = load('');
  page.syncLanguagePick();
  assert.equal(page.pick.value, '');
  assert.equal(page.row.hidden, true);
});

test('picking a language writes its code and fires input, so the card turns unsaved', () => {
  const page = load('');
  page.syncLanguagePick();
  page.choose('fr');
  assert.equal(page.input.value, 'fr');
  assert.deepEqual(page.input.events, [{ type: 'input', bubbles: true }]);
  assert.equal(page.row.hidden, true);
});

test('Other empties a listed code and focuses the box; an unlisted code stays', () => {
  const listed = load('fr');
  listed.syncLanguagePick();
  listed.choose('other');
  assert.equal(listed.input.value, '');
  assert.deepEqual(listed.input.events, [{ type: 'input', bubbles: true }]);
  assert.equal(listed.row.hidden, false);
  assert.equal(listed.input.focused, 1);

  const own = load('nl');
  own.syncLanguagePick();
  own.choose('other');
  assert.equal(own.input.value, 'nl');
  assert.equal(own.input.events.length, 0);
  assert.equal(own.input.focused, 1);
});

test('Undo puts the select back with the code', () => {
  const page = load('nl');
  page.syncLanguagePick();
  page.choose('de');
  assert.equal(page.input.value, 'de');
  page.input.value = 'nl';
  page.syncLanguagePick();
  assert.equal(page.pick.value, 'other');
  assert.equal(page.row.hidden, false);
});

test('the select offers Automatic, the listed languages and Other, and is never saved', () => {
  const select = html.match(/<select([^>]*)id="f-tag-language-pick"([^>]*)>([\s\S]*?)<\/select>/);
  assert.ok(select, 'the select is in index.html');
  assert.ok(!/\bname=/.test(select[1] + select[2]), 'the select has no name');
  const values = [...select[3].matchAll(/value="([^"]*)"/g)].map(match => match[1]);
  const page = load();
  assert.deepEqual(values, ['', ...page.languages, 'other']);

  const row = html.indexOf('<div class="set-row stack sub" id="tag-language-code-row" hidden>');
  const field = html.indexOf('name="Metadata.Language"');
  const nextRow = html.indexOf('<div class="set-row', row + 1);
  assert.ok(row > 0 && field > row && field < nextRow, 'the saved field sits in the hidden code row');
  assert.equal(html.split('name="Metadata.Language"').length - 1, 1);
});

test('loadSettings and revertForm move the select with the saved code', () => {
  assert.ok(source.includes('  syncGenreUnknownRow();\n  syncLanguagePick();\n  renderLibraryActions(currentSettings?.LibraryActions?.Actions);'), 'loadSettings');
  const revert = source.indexOf('function revertForm(form) {');
  const call = source.indexOf('  syncLibraryActionsNotice();\n  syncLanguagePick();\n  syncDependents();');
  assert.ok(revert > 0 && call > revert, 'revertForm step 4');
  assert.equal(source.split('\n  syncLanguagePick();\n').length - 1, 2, 'called in exactly those two places');
});
