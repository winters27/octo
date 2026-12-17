// The shared files shown on both the dashboard and the Family pages (/apps.js, /admin/listening.js,
// /brand/signin.js) carry their English inline, in one `WORDS = { strings, plurals }` block each,
// so a page without the words loader (the dashboard, the player) still reads. That English must be
// the shared catalog's, key for key and form for form, and the three blocks plus the loader's own
// keys must be the whole shared catalog. Each file also falls back to that English by itself.
//
//   node --test wwwroot/admin/tests/i18n_shared_words.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';
import { Event, parseHtml } from './lib/mini_dom.mjs';

const read = rel => readFileSync(new URL(rel, import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const SHARED_FILES = ['../../apps.js', '../listening.js', '../../brand/signin.js'];
const LOADER_KEYS = ['shared.language.browser', 'shared.language.label'];
const EN = JSON.parse(read('../../i18n/shared/en.json'));
const RU = JSON.parse(read('../../i18n/shared/ru.json'));

function wordsOf(source) {
  const lines = source.split('\n');
  const start = lines.findIndex(line => /^ {2}(?:var|const) WORDS = \{$/.test(line));
  assert.ok(start >= 0, 'a WORDS block at two spaces');
  const end = lines.indexOf('  };', start);
  const body = lines.slice(start, end + 1).join('\n').replace(/^ {2}(?:var|const) WORDS = /, '(').replace(/;$/, ')');
  return JSON.parse(JSON.stringify(vm.runInNewContext(body)));
}

const BLOCKS = Object.fromEntries(SHARED_FILES.map(file => [file, wordsOf(read(file))]));

test('each shared file\'s inline English is the shared catalog\'s, key for key and form for form', () => {
  for (const [file, words] of Object.entries(BLOCKS)) {
    assert.deepEqual(Object.keys(words).sort(), ['plurals', 'strings'], file);
    for (const [key, value] of Object.entries(words.strings)) assert.equal(value, EN.strings[key], `${file}: ${key}`);
    for (const [key, forms] of Object.entries(words.plurals)) assert.deepEqual(forms, EN.plurals[key], `${file}: ${key}`);
    assert.ok(Object.keys(words.strings).length > 0, `${file} holds words`);
  }
});

test('the three blocks and the loader\'s own keys are the whole shared catalog, with no key twice', () => {
  const strings = Object.values(BLOCKS).flatMap(words => Object.keys(words.strings));
  const plurals = Object.values(BLOCKS).flatMap(words => Object.keys(words.plurals));
  assert.equal(new Set(strings).size, strings.length, 'no string key in two files');
  assert.equal(new Set(plurals).size, plurals.length, 'no plural key in two files');
  assert.deepEqual([...strings, ...LOADER_KEYS].sort(), Object.keys(EN.strings).sort());
  assert.deepEqual(plurals.sort(), Object.keys(EN.plurals).sort());
  assert.deepEqual(Object.keys(RU.strings).sort(), Object.keys(EN.strings).sort());
  assert.deepEqual(Object.keys(RU.plurals).sort(), Object.keys(EN.plurals).sort());
});

test('each shared file reads its words through the loader when there is one, and falls back to its English when not', () => {
  for (const file of SHARED_FILES) {
    const source = read(file);
    assert.match(source, /OctoI18n/, `${file} asks the loader`);
    assert.match(source, /WORDS\.strings\[key\]/, `${file} falls back to its own English`);
  }
});

test('the sign-in eye says its English with no loader and the shared Russian with one', () => {
  const run = i18n => {
    const doc = parseHtml('<html><body><form><div class="hz-row"><input type="password"><button type="button" data-hz-eye="password"></button></div><div class="hz-row"><input type="password"><button type="button" data-hz-eye="key"></button></div></form></body></html>');
    doc.documentElement = doc.querySelector('html');
    doc.documentElement.style.setProperty = () => {};
    for (const input of doc.querySelectorAll('input')) {
      Object.defineProperty(input, 'type', { get() { return this.getAttribute('type'); }, set(value) { this.setAttribute('type', value); } });
    }
    const context = { document: doc, devicePixelRatio: 1, matchMedia: () => ({ matches: false, addEventListener() {} }) };
    if (i18n) context.OctoI18n = i18n;
    context.window = context;
    vm.createContext(context);
    vm.runInContext(read('../../brand/signin.js'), context);
    const eyes = [...doc.querySelectorAll('[data-hz-eye]')];
    eyes.forEach(eye => eye.dispatchEvent(new Event('click', { bubbles: true })));
    const shown = eyes.map(eye => eye.getAttribute('aria-label'));
    eyes.forEach(eye => eye.dispatchEvent(new Event('click', { bubbles: true })));
    return [...shown, ...eyes.map(eye => eye.getAttribute('aria-label'))];
  };
  const keys = ['shared.signin.hide_password', 'shared.signin.hide_api_key', 'shared.signin.show_password', 'shared.signin.show_api_key'];
  assert.deepEqual(run(null), keys.map(key => EN.strings[key]));
  assert.deepEqual(run({ t: key => RU.strings[key] }), keys.map(key => RU.strings[key]));
});
