// The Status page's "Turn on" switch for a download check: after it saves, the settings page's own
// switch for the same setting counts as saved (so its card does not turn unsaved), and a refusal
// says why in the server's words. Runs the block of admin.js between `const TURN_ON_CHECK_FAILED`
// and the list's change listener, with a rebaseSaved that records what it was given.
//
//   node --test octo/wwwroot/admin/tests/download_check_rebase.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('../admin.js', import.meta.url), 'utf8');

const errorHelpers = (() => {
  const start = source.indexOf('// ── Errors');
  const end = source.indexOf('// ── end Errors');
  assert.ok(start > 0 && end > start, 'the Errors block is in admin.js');
  return vm.runInNewContext(`${source.slice(start, end)}\n({ NO_ANSWER, failure, serverWords, failureWords, peopleText });`, { console: { warn() {} } });
})();

const start = source.indexOf('const TURN_ON_CHECK_FAILED');
const end = source.indexOf("document.getElementById('download-checks-list')?.addEventListener('change'", start);
assert.ok(start > 0 && end > start, 'turnOnDownloadCheck is in admin.js');
const block = source.slice(start, end);

function page({ reply = { status: 200, body: {} }, boxes = [] } = {}) {
  const calls = { posts: [], notes: [], rebased: [], refreshed: 0 };
  const context = {
    document: { querySelectorAll: selector => (selector === '[name="Soulseek.VerifyDownloads"]' ? boxes : []) },
    ...errorHelpers,
    api: async (url, options = {}) => {
      calls.posts.push({ url, body: JSON.parse(options.body) });
      return { ok: reply.status === 200, status: reply.status, json: async () => reply.body };
    },
    note: (anchor, message, kind) => calls.notes.push({ message, kind }),
    refreshStatus: async () => { calls.refreshed += 1; },
    rebaseSaved: (form, box) => calls.rebased.push({ form, box }),
    currentSettings: { Soulseek: { VerifyDownloads: false, MinMatchScore: 85 } },
  };
  vm.createContext(context);
  vm.runInContext(block, context);
  const input = { checked: true, disabled: false, dataset: { turnOn: 'Soulseek.VerifyDownloads' }, closest: () => null };
  return { context, calls, input };
}

test('the settings page switch counts the new value as saved, so its card stays as clean as it was', async () => {
  const form = { dataset: { section: 'checks' } };
  const inCard = { checked: false, closest: selector => (selector === 'form[data-section]' ? form : null) };
  const outside = { checked: false, closest: () => null };
  const { context, calls, input } = page({ boxes: [inCard, outside] });
  await context.turnOnDownloadCheck(input);
  assert.equal(inCard.checked, true);
  assert.equal(outside.checked, true);
  assert.equal(calls.rebased.length, 1, 'only a switch inside a card is rebased');
  assert.equal(calls.rebased[0].form, form);
  assert.equal(calls.rebased[0].box, inCard);
  assert.equal(calls.refreshed, 1);
});

test('a refusal puts the switch back, rebases nothing and says why', async () => {
  const box = { checked: false, closest: () => ({}) };
  const { context, calls, input } = page({ reply: { status: 409, body: { error: 'settings.json is not valid JSON.' } }, boxes: [box] });
  await context.turnOnDownloadCheck(input);
  assert.equal(input.checked, false);
  assert.equal(input.disabled, false);
  assert.deepEqual(calls.rebased, []);
  assert.equal(calls.refreshed, 0);
  assert.deepEqual(calls.notes, [{ message: 'Not saved: settings.json is not valid JSON.', kind: 'error' }]);
});

test('a refusal with no words from the server uses the plain fallback, never an HTTP code', async () => {
  const { context, calls, input } = page({ reply: { status: 500, body: {} } });
  await context.turnOnDownloadCheck(input);
  assert.deepEqual(calls.notes, [{ message: 'Not saved: Try again in a moment.', kind: 'error' }]);
});
