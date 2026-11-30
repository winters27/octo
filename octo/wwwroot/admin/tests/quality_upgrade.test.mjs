// Runs admin.js's `loadQualityUpgrade` against scripted fakes of the page and the admin API: the
// routine words of the weekly upgrade stay on its status line, and what stopped it goes in the
// warning under the row.
//
//   node --test octo/wwwroot/admin/tests/quality_upgrade.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../admin.js', import.meta.url), 'utf8');
const html = readFileSync(new URL('../index.html', import.meta.url), 'utf8');

const start = source.indexOf('const upgradeOutcomes = {');
const end = source.indexOf("document.getElementById('lidarr-test-connection')", start);
assert.ok(start > 0 && end > start, 'loadQualityUpgrade is in admin.js');
const block = source.slice(start, end);

const FAILED = 'Octo could not read your library from Navidrome. Navidrome answered HTTP 500.';

function page(answer) {
  const status = { textContent: '' };
  const reason = { hidden: true, textContent: '' };
  const context = {
    document: { getElementById: id => ({ 'quality-upgrade-status': status, 'quality-upgrade-reason': reason }[id] ?? null) },
    api: async () => answer(),
  };
  vm.createContext(context);
  vm.runInContext(block, context);
  return { context, status, reason };
}
const says = body => () => ({ ok: true, json: async () => body });

test('what stopped the upgrade is a warning of its own, not part of the status line', async () => {
  const body = { perWeek: 5, off: null, lastRunUtc: '2026-11-27T12:00:00Z', lastOutcome: 'Applied', nextDueUtc: '2026-11-28T12:00:00Z', reason: FAILED };
  const { context, status, reason } = page(says(body));
  await context.loadQualityUpgrade();
  assert.equal(reason.hidden, false);
  assert.equal(reason.textContent, FAILED);
  assert.ok(status.textContent.startsWith('Last ran ') && status.textContent.includes('(upgraded).'));
  assert.ok(!status.textContent.includes('Navidrome'), status.textContent);
});

test('the warning goes once nothing stops the upgrade, or its answer cannot be read', async () => {
  for (const answer of [says({ perWeek: 5, reason: null }), () => ({ ok: false }), () => { throw new Error('offline'); }]) {
    const { context, reason } = page(answer);
    reason.hidden = false;
    reason.textContent = FAILED;
    await context.loadQualityUpgrade();
    assert.equal(reason.hidden, true);
    assert.equal(reason.textContent, '');
  }
});

test('the warning sits under the upgrade row as a warning band', () => {
  assert.match(
    html,
    /id="quality-upgrade-status"[^>]*><\/div><\/div>\s*<input [^>]*UpgradePerWeek[^>]*>\s*<\/div>\s*<div class="notice notice-warn" id="quality-upgrade-reason" role="status" hidden><\/div>/,
  );
});
