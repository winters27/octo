// Runs the Fetched songs row (admin.js's `fetchedRow`, also what Library health lists) and the
// Questions page's Who column (`noticeWho`) against rows as the server serves them, with Show who
// asked on and off.
//
//   node --test octo/wwwroot/admin/tests/names_hidden.test.mjs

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

const plain = text => String(text ?? '');

test('a Fetched songs row names who asked, says Hidden for a name held back, and is blank with neither', () => {
  const context = {
    escapeHtml: plain,
    findArt: () => '',
    fmtSize: () => '',
    relTime: () => 'now',
    fetchedFindButton: () => '',
    renderTagReport: () => '',
    fetchedLog: () => '',
  };
  vm.createContext(context);
  vm.runInContext(slice('function fetchedRow(d) {', 'async function loadFetched('), context);
  const row = fields => context.fetchedRow({ title: 'Teardrop', format: 'flac', source: 'Soulseek', path: '/music/a.flac', ...fields });
  const sub = html => /<div class="dl-sub">(.*?)<\/div>/s.exec(html)[1];

  assert.equal(sub(row({ requestedBy: ['alice', 'bob'], nameHidden: false })), 'now · <span class="dl-asker">alice, bob</span>');
  assert.equal(sub(row({ requestedBy: null, nameHidden: true })), 'now · <span class="dl-asker dl-asker-hidden">Hidden</span>');
  assert.equal(sub(row({ requestedBy: null, nameHidden: false })), 'now');
  assert.equal(sub(row({})), 'now');
});

test('the Questions list names the person asked, says Hidden for a name held back, and is blank with neither', () => {
  // The list's own block: Show questions draws each row with the function it hands showSessionTable.
  const clicks = {};
  const drawn = [];
  const context = {
    esc: plain,
    noticeKinds: {},
    noticeStates: {},
    noticeScore: () => '',
    document: { getElementById: id => ({ addEventListener: (kind, handler) => { clicks[`${id} ${kind}`] = handler; } }) },
    showSessionTable: (list, url, headers, row) => drawn.push({ url, headers, row }),
  };
  vm.createContext(context);
  vm.runInContext(slice('function noticeWho(entry) {', '// A star rating that asked for an action'), context);
  clicks['notices-refresh click']();
  assert.equal(drawn.length, 1);
  assert.equal(drawn[0].url, '/api/admin/notices');
  const who = fields => {
    const cells = [...drawn[0].row({ artist: 'Massive Attack', title: 'Teardrop', kind: 'Review', reason: 'Unsure', state: 'Waiting', ...fields })
      .matchAll(/<span class="value">(.*?)<\/span>/g)].map(match => match[1]);
    return cells[drawn[0].headers.indexOf('Who') - 1];
  };

  assert.equal(who({ username: 'alice', nameHidden: false }), 'alice');
  assert.equal(who({ username: '', nameHidden: true }), 'Hidden');
  assert.equal(who({ username: '' }), '');
});
