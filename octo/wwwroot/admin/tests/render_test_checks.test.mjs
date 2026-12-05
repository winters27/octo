// renderTestChecks: the one drawing of a test route's answer ({ok, message, checks}), run against
// a hand-made answer of that shape and a list inside a hidden row.
//
//   node --test octo/wwwroot/admin/tests/render_test_checks.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';
import { parseHtml } from './lib/mini_dom.mjs';

const source = readFileSync(new URL('../admin.js', import.meta.url), 'utf8');
const found = source.indexOf('function renderTestChecks(listId, answer) {');
assert.ok(found > 0, 'renderTestChecks is in admin.js');
const block = source.slice(found, source.indexOf('\n}\n', found) + 3);

const answer = {
  ok: false,
  message: 'Mornye needs a folder.',
  checks: [
    { state: 'ok', text: 'Mornye answered.' },
    { state: 'fail', text: 'The folder <b>/music</b> is not shared.' },
    { state: 'info-ish', text: 'Version unknown.' },
  ],
};

function page(markup = '<div class="set-row" id="row" hidden><ul id="list" class="test-checks"></ul></div>') {
  const doc = parseHtml(`<body>${markup}</body>`);
  const context = {
    document: doc,
    icon: name => `<svg class="icon" aria-hidden="true"><use href="#${name}"/></svg>`,
    esc: text => String(text ?? '').replace(/[&<>"']/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' })[c]),
  };
  vm.createContext(context);
  vm.runInContext(block, context);
  return { doc, draw: (id, result) => context.renderTestChecks(id, result), list: doc.getElementById('list'), row: doc.getElementById('row') };
}

const lines = list => Array.from(list.querySelectorAll('li'));
const glyph = li => li.querySelector('use').getAttribute('href');
const contract = name => JSON.parse(readFileSync(new URL(`./fixtures/contract/${name}`, import.meta.url), 'utf8'));

test('a message and three checks draw in Mornye\'s markup: glyph, hidden words and the text', () => {
  const { draw, list } = page();
  draw('list', contract('soulseek-test.json'));
  const rows = lines(list);
  assert.equal(rows.length, 4, 'the message, then one line per check');
  assert.equal(rows[0].className, 'test-check info');
  assert.equal(rows[0].textContent, 'slskd is ready.');
  assert.deepEqual(rows.slice(1).map(li => li.className), ['test-check ok', 'test-check ok', 'test-check ok']);
  assert.equal(glyph(rows[1]), '#i-check-circle-fill');
  assert.equal(rows[1].querySelector('.visually-hidden').textContent, 'Passed: ');
  assert.equal(rows[1].textContent, 'Passed: slskd answers at this address.');
});

test('a failed check draws the missing glyph and words, and its text is escaped', () => {
  const { draw, list } = page();
  draw('list', contract('navidrome-test.json'));
  assert.deepEqual(lines(list).map(li => li.className), ['test-check ok', 'test-check fail'], 'a null message draws no line');
  assert.equal(glyph(lines(list)[1]), '#i-x-circle-fill');
  assert.equal(lines(list)[1].textContent, "Missing: That account isn't a Navidrome admin.");
  draw('list', answer);
  const failed = lines(list)[2];
  assert.equal(failed.className, 'test-check fail');
  assert.equal(glyph(failed), '#i-x-circle-fill');
  assert.equal(failed.querySelector('.visually-hidden').textContent, 'Missing: ');
  assert.equal(failed.querySelector('b'), null, 'the text is text, never markup');
  assert.equal(failed.textContent, 'Missing: The folder <b>/music</b> is not shared.');
});

test('an unknown state draws as a warning', () => {
  const { draw, list } = page();
  draw('list', answer);
  const unknown = lines(list)[3];
  assert.equal(unknown.className, 'test-check warn');
  assert.equal(glyph(unknown), '#i-warning-circle-fill');
  assert.equal(unknown.querySelector('.visually-hidden').textContent, 'Warning: ');
});

test('an answer with no message draws only its checks, and no checks draws only the message', () => {
  const { draw, list } = page();
  draw('list', contract('navidrome-test.json'));
  assert.deepEqual(lines(list).map(li => li.className), ['test-check ok', 'test-check fail']);
  draw('list', { ok: false, message: 'Not reachable.' });
  assert.deepEqual(lines(list).map(li => li.textContent), ['Not reachable.']);
  draw('list', { ok: false, message: 'Not reachable.', checks: [] });
  assert.equal(lines(list).length, 1);
});

test('the list\'s row shows after a draw and hides again after an empty answer', () => {
  const { draw, list, row } = page();
  assert.equal(row.hidden, true, 'the row starts hidden');
  draw('list', answer);
  assert.equal(row.hidden, false);
  draw('list', { checks: [] });
  assert.equal(lines(list).length, 0, 'an old pass list never stays beside "Test failed"');
  assert.equal(row.hidden, true);
  draw('list', undefined);
  assert.equal(row.hidden, true, 'no answer at all draws nothing');
});

test('a list with no row around it draws without throwing, and an unknown list is ignored', () => {
  const { draw, list } = page('<ul id="list"></ul>');
  assert.doesNotThrow(() => draw('list', answer));
  assert.equal(lines(list).length, 4);
  assert.doesNotThrow(() => draw('no-such-list', answer));
});

test('the page marks the Mornye test row hidden and keeps the old drawing for its own caller', () => {
  const html = readFileSync(new URL('../index.html', import.meta.url), 'utf8');
  const row = parseHtml(html).getElementById('spotiflac-test-row');
  assert.equal(row.hasAttribute('hidden'), true);
  assert.equal(row.querySelector('#spotiflac-test').className, 'test-checks');
  assert.ok(source.includes('function renderSpotiflacTest(checks) {'), 'the old drawing stays until its caller moves over');
});
