// The dashboard's scripts ask for confirmation through askConfirm only: no call of the browser's
// own confirm, alert or prompt (with or without `window.`). The lint reads admin.js, crashes.js
// and listening.js with comments removed. A call a page has not been rebuilt past yet is listed in
// PENDING by file and whole trimmed line; the card that rewrites it deletes its entry.
//
//   node --test octo/wwwroot/admin/tests/one_confirm.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { pendingCheck, stripComments } from './lib/source_text.mjs';

const read = rel => readFileSync(new URL(rel, import.meta.url), 'utf8');

const NATIVE_DIALOG = /(?<![\w.$])(window\.)?(confirm|alert|prompt)\s*\(/g;
const CALL = /[A-Za-z_$][\w$]*\s*\(/g;

// Calls of the browser's own dialogs in one script: { hits: [{ file, lineText }], calls }.
function scan(file, source) {
  const code = stripComments(source);
  const lines = code.split('\n');
  const hits = [...code.matchAll(NATIVE_DIALOG)].map(match => ({ file, lineText: lines[code.slice(0, match.index).split('\n').length - 1].trim() }));
  return { hits, calls: (code.match(CALL) ?? []).length };
}

const FILES = ['admin.js', 'crashes.js', 'listening.js'];

// Calls of confirm, alert and prompt that are still in the pages.
const PENDING = [
  { file: 'admin.js', line: "if (!confirm(`Turn Family off? ${who}`)) return;", count: 1 },
];

test('no script asks through the browser\'s own dialogs, but the listed ones', () => {
  const scanned = FILES.map(file => scan(file, read(`../${file}`)));
  const calls = scanned.reduce((sum, one) => sum + one.calls, 0);
  assert.ok(calls >= 5000, `the scan read ${calls} call expressions, fewer than the floor of 5000`);
  const hits = scanned.flatMap(one => one.hits);
  const found = pendingCheck(hits, PENDING);
  assert.deepEqual(found ?? [], [], `the hits are\n${hits.map(hit => `  { file: '${hit.file}', line: ${JSON.stringify(hit.lineText)}, count: 1 },`).join('\n')}`);
});

test('the seeded bad script reports its three dialog calls and nothing else', () => {
  const bad = scan('confirm-bad.js', read('./fixtures/lint/confirm-bad.js'));
  assert.deepEqual(bad.hits.map(hit => hit.lineText), [
    'if (!confirm(`Turn it off?`)) return;',
    'window.alert(\'Saved\');',
    'const name = prompt(\'Name?\');',
  ]);
});
