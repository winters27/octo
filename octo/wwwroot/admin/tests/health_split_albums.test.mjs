// Runs the split albums parts of a Library health page (the fix-all button of `healthFixes`, and
// the join plans and Join button from `healthLines` to `renderHealthPreview`) over answers the
// server could send.
//
//   node --test 'octo/wwwroot/admin/tests/*.test.mjs'

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../admin.js', import.meta.url), 'utf8');

function slice(from, to) {
  const start = source.indexOf(from);
  const end = source.indexOf(to, start);
  assert.ok(start > 0 && end > start, `${from} is in admin.js`);
  return source.slice(start, end);
}

const fixesBlock = slice("// What a check offers: its fix-all button", '// Who can fix a check');
const plansBlock = slice('function healthLines(', 'function renderHealthPreview(');

function load(can = {}) {
  const context = {
    healthReport: { can },
    esc: text => String(text).replaceAll('&', '&amp;').replaceAll('<', '&lt;').replaceAll('>', '&gt;'),
    healthPlural: (n, word) => `${n} ${word}${n === 1 ? '' : 's'}`,
  };
  vm.createContext(context);
  vm.runInContext(
    `${fixesBlock}\n${plansBlock}\nglobalThis.fixes = healthFixes; globalThis.plans = healthAlbumPlans; globalThis.joinButton = healthJoinButton;`,
    context
  );
  return context;
}

const FOLDER = 'Your library server groups albums by folder. Songs in other folders keep showing apart after this join; to join them, put the album\'s songs in one folder or give them one MusicBrainz release id with a tag editor.';

function album(key, sheetLine) {
  return { key, heading: `${key}, shown as 2 albums`, reasons: [], words: 'Moves 1 song onto it.', diff: [], sheetLine };
}

test('no Fix all button when the server gives no label', () => {
  const page = load({ joinAlbums: true });
  assert.equal(page.fixes({ check: 'splitAlbums', fixAllLabel: null }).all, null);
  assert.equal(page.fixes({ check: 'splitAlbums', fixAllLabel: 'Join 1 album' }).all, 'Join 1 album');
});

test('the Join preview shows its album\'s line under its words, a step quieter', () => {
  const page = load();
  const shown = page.plans([album('Abbey Road', FOLDER)], { keys: ['Abbey Road'] });
  const words = shown.indexOf('Moves 1 song onto it.');
  const line = shown.indexOf(`<div class="set-info-d hw-hand">${FOLDER}</div>`);
  assert.ok(words > 0 && line > words, shown);
  assert.equal(page.plans([album('Abbey Road', null)], { keys: ['Abbey Road'] }).includes('hw-hand'), false);
});

test('the Fix all preview shows the line once, above its list', () => {
  const page = load();
  const shown = page.plans([album('Abbey Road', FOLDER), album('Let It Be', FOLDER), album('Help', null)], {});
  assert.equal(shown.split(FOLDER).length - 1, 1);
  assert.ok(shown.indexOf(FOLDER) < shown.indexOf('Abbey Road'), shown);
  assert.equal(page.plans([album('Help', null)], {}).includes('hw-hand'), false);
});

test('an album in two libraries has no Join button', () => {
  const page = load();
  const can = { joinAlbums: true };
  assert.equal(page.joinButton({ key: 'Kid A', crossLibrary: true }, can, ''), '');
  assert.match(page.joinButton({ key: 'Abbey Road', crossLibrary: false }, can, ''), /data-health-join="Abbey Road">Join this album/);
  assert.equal(page.joinButton({ key: 'Abbey Road' }, { joinAlbums: false }, ''), '');
});
