// The Navidrome admin sign-in: two lists asking together share one prompt and one request, and a
// list that is refused draws one card with a button instead of opening the sign-in box itself.
//
//   node --test wwwroot/admin/tests/admin_needed_card.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const admin = readFileSync(new URL('../admin.js', import.meta.url), 'utf8');
const start = admin.indexOf('// One sign-in at a time');
const end = admin.indexOf('// Whether this browser is signed in with the recovery code');
assert.ok(start > 0 && end > start, 'the sign-in block is in admin.js');
const block = admin.slice(start, end);

function world({ answer = { username: 'a', password: 'b' }, ok = true } = {}) {
  const calls = { prompts: 0, posts: 0, signedIn: [] };
  const context = {
    askCredentials: async () => { calls.prompts += 1; await Promise.resolve(); return answer; },
    api: async () => { calls.posts += 1; return { ok, json: async () => (ok ? { user: 'a' } : { error: 'Wrong password.' }) }; },
    showSignedIn: user => calls.signedIn.push(user),
    serverWords: (data, fallback) => data.error || fallback,
    esc: text => String(text),
    signedInWithCode: false,
    document: { createElement: () => ({ textContent: '', innerHTML: '' }) },
  };
  vm.createContext(context);
  vm.runInContext(block, context);
  return { context, calls };
}

test('two lists asking together make one prompt and one request, and both go on', async () => {
  const { context, calls } = world();
  const first = { textContent: '' };
  const second = { textContent: '' };
  const both = await Promise.all([context.browseAuthenticate(first), context.browseAuthenticate(second)]);
  assert.deepEqual(both, [true, true]);
  assert.equal(calls.prompts, 1);
  assert.equal(calls.posts, 1);
  assert.deepEqual(calls.signedIn, ['a']);
});

test('after one sign-in ends, the next asks again', async () => {
  const { context, calls } = world();
  await context.browseAuthenticate({ textContent: '' });
  await context.browseAuthenticate({ textContent: '' });
  assert.equal(calls.prompts, 2);
});

test('a canceled sign-in says so in the place that asked, for every caller', async () => {
  const { context } = world({ answer: null });
  const first = { textContent: '' };
  const second = { textContent: '' };
  const both = await Promise.all([context.browseAuthenticate(first), context.browseAuthenticate(second)]);
  assert.deepEqual(both, [false, false]);
  assert.equal(first.textContent, 'Sign-in canceled. This needs a Navidrome admin account.');
  assert.equal(second.textContent, first.textContent);
});

test('a refused password shows the server words', async () => {
  const { context } = world({ ok: false });
  const holder = { textContent: '' };
  assert.equal(await context.browseAuthenticate(holder), false);
  assert.equal(holder.textContent, 'Wrong password.');
});

test('the card waits for the button: nothing opens by itself, a click signs in and retries', async () => {
  const { context, calls } = world();
  let click = null;
  const holder = {
    innerHTML: '',
    querySelector: () => ({ addEventListener: (_, fn) => { click = fn; } }),
  };
  let retried = 0;
  context.needsAdminCard(holder, () => { retried += 1; });
  assert.match(holder.innerHTML, /This needs your Navidrome admin account\./);
  assert.match(holder.innerHTML, /Sign in with Navidrome/);
  assert.equal(calls.prompts, 0, 'no sign-in box before the button');
  await click();
  assert.equal(calls.prompts, 1);
  assert.equal(retried, 1);
});

test('a canceled click draws the card again with the words under it', async () => {
  const { context } = world({ answer: null });
  let click = null;
  const holder = { innerHTML: '', querySelector: () => ({ addEventListener: (_, fn) => { click = fn; } }) };
  context.needsAdminCard(holder, () => assert.fail('no retry after a cancel'));
  await click();
  assert.match(holder.innerHTML, /Sign-in canceled\./);
  assert.match(holder.innerHTML, /data-needs-admin/);
});

test('the recovery-code session is told why it is not enough', () => {
  const { context } = world();
  context.signedInWithCode = true;
  const holder = { innerHTML: '', querySelector: () => ({ addEventListener() {} }) };
  context.needsAdminCard(holder, () => {});
  assert.match(holder.innerHTML, /recovery code, which is not enough here/);
});

test('the pages that load a list on open ask with the card, not the box', () => {
  assert.match(admin, /needsAdminCard\(holder, \(\) => showSessionTable\(/);
  assert.match(admin, /needsAdminCard\(impEl\('imp-lists'\), loadImports\)/);
  assert.match(admin, /impFetch\('\/api\/admin\/imports\/people', \{\}, null, \{ ask: false \}\)/);
});
