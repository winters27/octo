// Every `fix.tab` (and `fixTabs[].tab`) in the status-admin contract fixtures opens a page that
// exists in index.html. Pages only: whether the spot after a slash exists is checked elsewhere.
//
//   node --test octo/wwwroot/admin/tests/fix_tab_panes.test.mjs

import assert from 'node:assert/strict';
import { readdirSync, readFileSync } from 'node:fs';
import { test } from 'node:test';
import { atLeast } from './lib/source_text.mjs';

const dir = new URL('./fixtures/contract/', import.meta.url);
const files = readdirSync(dir).filter(name => /^status-admin.*\.json$/.test(name)).sort();
const indexHtml = readFileSync(new URL('../index.html', import.meta.url), 'utf8');
const panes = new Set([...indexHtml.matchAll(/<section\b[^>]*\bdata-pane="([^"]+)"/g)].map(match => match[1]));

// Every string under `fix.tab` and `fixTabs[].tab` in a parsed fixture.
function fixTabs(value, out = []) {
  if (Array.isArray(value)) value.forEach(item => fixTabs(item, out));
  else if (value && typeof value === 'object') {
    for (const [key, inner] of Object.entries(value)) {
      if (key === 'fix' && typeof inner?.tab === 'string') out.push(inner.tab);
      else if (key === 'fixTabs' && Array.isArray(inner)) inner.forEach(item => typeof item?.tab === 'string' && out.push(item.tab));
      else fixTabs(inner, out);
    }
  }
  return out;
}

// A value whose page (the part before any slash) is not a pane.
const paneProblems = (values, known) => values
  .filter(value => !known.has(value.split('/')[0]))
  .map(value => `${value}: no page "${value.split('/')[0]}" (pane only; its spot is not checked here)`);

test('the status-admin fixtures are there to read', () => {
  atLeast('status-admin fixtures', files, 5);
});

test('every fix tab in the status-admin fixtures opens a page that exists', () => {
  const values = files.flatMap(name => fixTabs(JSON.parse(readFileSync(new URL(name, dir), 'utf8')))).filter(value => !value.startsWith('<any'));
  atLeast('different fix tab values', new Set(values).size, 8);
  assert.deepEqual(paneProblems(values, panes), []);
});

test('a fix tab naming a missing page is reported', () => {
  assert.deepEqual(paneProblems(['nowhere/x', 'checks/acoustid-account'], new Set(['checks'])), [
    'nowhere/x: no page "nowhere" (pane only; its spot is not checked here)',
  ]);
});
