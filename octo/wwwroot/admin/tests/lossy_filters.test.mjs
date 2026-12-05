// Reads the lossy pane and runs admin.js's Better quality block on a fake page: three filters in
// the row, the rest in a More filters fold that counts what is set and opens while one is.
//
//   node --test octo/wwwroot/admin/tests/lossy_filters.test.mjs

import assert from 'node:assert/strict';
import { test } from 'node:test';
import { lossyPage, lossyPane } from './lib/lossy_page.mjs';

test('the row holds search, Format and Refresh; the fold holds the rest under labels', () => {
  const pane = lossyPane();
  const rowStart = pane.indexOf('<div class="lossy-filters">');
  const foldStart = pane.indexOf('<details class="set-more lossy-filter-fold" id="lossy-filter-fold">');
  const foldEnd = pane.indexOf('</details>', foldStart);
  assert.ok(rowStart > 0 && foldStart > rowStart && foldEnd > foldStart);
  const row = pane.slice(rowStart, foldStart);
  const fold = pane.slice(foldStart, foldEnd);
  for (const id of ['lossy-q', 'lossy-format', 'lossy-refresh']) assert.ok(row.includes(`id="${id}"`), id);
  for (const id of ['lossy-bitrate', 'lossy-match', 'lossy-added', 'lossy-genre', 'lossy-youtube', 'lossy-hide-tried']) {
    assert.ok(fold.includes(`id="${id}"`), id);
    assert.ok(!row.includes(`id="${id}"`), id);
  }
  assert.ok(fold.includes('<summary>More filters</summary>'));
  for (const label of ['Bitrate', 'AcoustID', 'Added', 'Genre']) assert.ok(fold.includes(`<span>${label}</span>`), label);
  for (const option of ['Any match', 'Unsure match', 'Not checked', 'Sure match']) assert.ok(fold.includes(`>${option}</option>`), option);
});

test('two filters set: the summary counts them and the fold opens', () => {
  const { run, byId, calls } = lossyPage();
  byId('lossy-bitrate').value = '128';
  byId('lossy-genre').value = 'Jazz';
  run('renderLossy()');
  const fold = byId('lossy-filter-fold');
  const summary = fold.querySelector('summary');
  assert.equal(summary.textContent, 'More filters · 2');
  assert.equal(summary.getAttribute('aria-label'), 'More filters, 2 set');
  assert.deepEqual(calls.openFoldOnce.at(-1), [fold, true]);
  assert.equal(fold.open, true);
});

test('only the search set: the summary has no count and nothing opens the fold', () => {
  const { run, byId, calls } = lossyPage();
  byId('lossy-q').value = 'blue';
  byId('lossy-youtube').checked = false;
  run('renderLossy()');
  const fold = byId('lossy-filter-fold');
  assert.equal(fold.querySelector('summary').textContent, 'More filters');
  assert.equal(fold.querySelector('summary').getAttribute('aria-label'), null);
  assert.deepEqual(calls.openFoldOnce.at(-1), [fold, false]);
  assert.equal(fold.open, false);
});

test('a checkbox inside the fold counts', () => {
  const { run, byId } = lossyPage();
  byId('lossy-hide-tried').checked = true;
  run('renderLossy()');
  assert.equal(byId('lossy-filter-fold').querySelector('summary').textContent, 'More filters · 1');
});
