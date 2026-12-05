// Every settings field of index.html has one control. A field moved to another page is moved, not
// copied: two controls with one name would both write the same stored key.
//
//   node --test octo/wwwroot/admin/tests/settings_unique.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { atLeast } from './lib/source_text.mjs';

const html = readFileSync(new URL('../index.html', import.meta.url), 'utf8');

const SETTING_NAME = /(?<![\w-])name="([A-Za-z]+\.[A-Za-z0-9_.]+)"/g;

function namesIn(text) {
  return [...text.matchAll(SETTING_NAME)].map(found => found[1]);
}

function repeated(names) {
  const seen = new Set();
  const again = new Set();
  for (const name of names) {
    if (seen.has(name)) again.add(name);
    seen.add(name);
  }
  return [...again];
}

test('the check names a field that appears twice', () => {
  const names = namesIn('<input name="A.One" /><input data-name="A.Skip" /><select name="B.Two"></select><input name="A.One" />');
  assert.deepEqual(names, ['A.One', 'B.Two', 'A.One']);
  assert.deepEqual(repeated(names), ['A.One']);
});

test('every name="Section.Key" in index.html appears once', () => {
  const names = namesIn(html);
  atLeast('settings names in index.html', names, 100);
  assert.deepEqual(repeated(names), []);
});
