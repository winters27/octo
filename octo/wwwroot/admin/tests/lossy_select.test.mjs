// Runs admin.js's Better quality block on a fake page: one select button whose label carries how
// many songs it takes, counting the songs already picked.
//
//   node --test octo/wwwroot/admin/tests/lossy_select.test.mjs

import assert from 'node:assert/strict';
import { test } from 'node:test';
import { lossyPage, lossyPane, press, songs, source } from './lib/lossy_page.mjs';

test('with few songs the button takes all of them', () => {
  const { lossy, run, byId } = lossyPage();
  lossy.rows = songs(12);
  run('renderLossy()');
  assert.equal(byId('lossy-all').hidden, false);
  assert.equal(byId('lossy-all').textContent, 'Select all 12 that match');
});

test('the count is what one press still takes after earlier picks, and pressing picks that many', async () => {
  const { lossy, run, byId } = lossyPage();
  lossy.rows = songs(5000);
  for (const row of lossy.rows.slice(0, 500)) lossy.picked.add(row.id);
  run('renderLossy()');
  assert.equal(byId('lossy-all').textContent, `Select ${(1500).toLocaleString()} more that match`);
  await press(byId('lossy-all'));
  assert.equal(lossy.picked.size, 2000);
  assert.equal(byId('lossy-all').hidden, true);
});

test('the button hides when nothing more can be picked', () => {
  const { lossy, run, byId } = lossyPage();
  lossy.rows = songs(3);
  for (const row of lossy.rows) lossy.picked.add(row.id);
  run('renderLossy()');
  assert.equal(byId('lossy-all').hidden, true);
});

test('the number box is gone, the header box stays, and every id in the pane is unique', () => {
  const pane = lossyPane();
  assert.doesNotMatch(pane, /id="lossy-(amount|amount-group|of|status)"/);
  assert.doesNotMatch(source, /'lossy-amount'|'lossy-of'|'lossy-amount-group'/);
  const { lossy, run, byId } = lossyPage();
  lossy.rows = songs(2);
  run('renderLossy()');
  assert.ok(byId('lossy-list').innerHTML.includes('id="lossy-pick-all"'));
  const ids = [...pane.matchAll(/\sid="([^"]+)"/g)].map(found => found[1]);
  assert.deepEqual(ids.filter((id, i) => ids.indexOf(id) !== i), []);
  for (const drawn of ['lossy-pick-all', 'lossy-more', 'lossy-unfilter']) assert.ok(!ids.includes(drawn), drawn);
  assert.equal(ids.filter(id => id === 'lossy-count').length, 1);
  assert.ok(ids.includes('lossy-total'));
});
