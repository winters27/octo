// Runs admin.js's Errors block and Better quality block on a fake page and a fake admin API: each
// failed read or write shows the server's own words when it sent some, else the page's sentence.
//
//   node --test octo/wwwroot/admin/tests/lossy_errors.test.mjs

import assert from 'node:assert/strict';
import { test } from 'node:test';
import { lossyPage, press, songs } from './lib/lossy_page.mjs';

const bare500 = () => new Response('', { status: 500 });
const words = (status, error) => new Response(JSON.stringify({ error }), { status, headers: { 'Content-Type': 'application/json' } });

function page(answer) {
  const asked = [];
  const built = lossyPage({ withErrors: true, fakes: { api: async (url, options) => { asked.push(url); return answer(url, options); } } });
  return { ...built, asked };
}

test('the list read that fails says so, or passes on the server words', async () => {
  let built = page(bare500);
  await built.run('loadLossy()');
  assert.equal(built.byId('lossy-list').innerHTML, '<state error>Octo could not read your library. Try Refresh.</state>');
  built = page(() => words(503, 'Navidrome is busy scanning. Try again in a minute.'));
  await built.run('loadLossy()');
  assert.equal(built.byId('lossy-list').innerHTML, '<state error>Navidrome is busy scanning. Try again in a minute.</state>');
});

test('queueing, taking back and clearing each say what failed in a toast', async () => {
  const cases = [
    ['lossy-go', 'Octo could not queue these songs. Try again.'],
    ['lossy-cancel', 'Octo could not take these songs back. Try again.'],
    ['lossy-clear', 'Octo could not clear the finished songs. Try again.'],
  ];
  for (const [id, fallback] of cases) {
    const built = page(bare500);
    built.lossy.rows = songs(2);
    built.lossy.picked.add('s0');
    built.lossy.view = { jobs: [{ id: 's1', state: 'queued' }] };
    await press(built.byId(id));
    assert.deepEqual(built.calls.toast, [[fallback, 'error']], id);
  }
});

test('a refusal with words shows the words', async () => {
  const built = page(() => words(400, 'No songs picked.'));
  built.lossy.rows = songs(1);
  built.lossy.picked.add('s0');
  await press(built.byId('lossy-go'));
  assert.deepEqual(built.calls.toast, [['No songs picked.', 'error']]);
});

test('no answer at all says Octo did not answer', async () => {
  const built = page(() => { const error = new TypeError('fetch failed'); error.noAnswer = true; throw error; });
  built.lossy.view = { jobs: [] };
  await press(built.byId('lossy-clear'));
  assert.deepEqual(built.calls.toast, [[built.run('NO_ANSWER'), 'error']]);
});

test('an upgrades read error keeps loaded songs visible and shows the failure instead of a false sign-in gate', async () => {
  const built = page(async url => {
    if (url.startsWith('/api/admin/lossy')) {
      return new Response(JSON.stringify({ songs: songs(2) }), { status: 200, headers: { 'Content-Type': 'application/json' } });
    }
    return words(503, 'Upgrade queue is busy.');
  });
  await built.run('loadLossy()');
  assert.ok(built.byId('lossy-list').innerHTML.includes('Song 0'), 'loaded songs stay drawn');
  assert.equal(built.byId('lossy-gate').hidden, false);
  assert.equal(built.byId('lossy-gate').innerHTML, 'Upgrade queue is busy.');
  assert.equal(built.byId('lossy-go').disabled, true);
});
