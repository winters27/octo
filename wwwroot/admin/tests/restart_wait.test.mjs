// Restart: "back online" waits until the page has seen Octo go away, or until long enough has
// passed that it must have restarted already, so an answer from the old process never counts.
//
//   node --test wwwroot/admin/tests/restart_wait.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';

const admin = readFileSync(new URL('../admin.js', import.meta.url), 'utf8');
const handler = admin.slice(admin.indexOf("document.getElementById('restart-btn').addEventListener"), admin.indexOf('// Pinned tag stations.'));

test('an answer counts as back only after a failed poll or a long enough wait', () => {
  assert.match(handler, /let sawItGo = false;/);
  assert.match(handler, /if \(r\.ok && \(sawItGo \|\| waitedForExit\)\)/);
  assert.match(handler, /if \(!r\.ok\) sawItGo = true;/);
  assert.match(handler, /catch \{ sawItGo = true; \}/);
});

test('a restart that never finishes says where to look', () => {
  assert.match(handler, /Octo hasn't come back after a minute\. Its log on the server says why\./);
});
