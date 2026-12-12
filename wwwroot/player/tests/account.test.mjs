// Your account: the password form's checks, the change Octo answers (signed with the current
// password, new one sent as enc: hex in a form post), the Navidrome way when its Subsonic API says
// 501 (sign in, read the record, send it back with both passwords), honest refusals, and the page.
//   node --test wwwroot/player/tests/account.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const read = rel => readFileSync(new URL(rel, import.meta.url), 'utf8');

function load() {
  const sandbox = { window: {}, URL, TextEncoder, URLSearchParams, setTimeout, clearTimeout };
  vm.createContext(sandbox);
  for (const file of ['subsonic.js', 'player-pages.js', 'account.js']) {
    vm.runInContext(read(`../${file}`), sandbox, { filename: file });
  }
  return sandbox.window;
}

function failure(message, extra = {}) {
  return Object.assign(new Error(message), extra);
}

function jsonReply(status, body) {
  return { ok: status >= 200 && status < 300, status, json: async () => body };
}

function fakeFetch(routes) {
  const calls = [];
  const fetchImpl = async (url, init = {}) => {
    calls.push({ url, method: init.method || 'GET', headers: init.headers || {}, body: init.body ? JSON.parse(init.body) : null });
    const key = `${init.method || 'GET'} ${url}`;
    const answer = routes[key];
    if (!answer) throw new Error(`unexpected ${key}`);
    return typeof answer === 'function' ? answer(init) : answer;
  };
  return { fetchImpl, calls };
}

test('the form names each problem beside its field', () => {
  const { OctoAccountPage: A } = load();
  assert.equal(A.checkForm({ current: 'old-pass-1', next: 'new-pass-22', confirm: 'new-pass-22' }), null);
  const all = A.checkForm({});
  assert.equal(all.current, A.WORDS.currentMissing);
  assert.equal(all.next, A.WORDS.tooShort);
  assert.equal(A.checkForm({ current: 'x', next: 'short', confirm: 'short' }).next, A.WORDS.tooShort);
  assert.equal(A.checkForm({ current: 'x', next: '        ', confirm: '        ' }).next, A.WORDS.tooShort);
  assert.equal(A.checkForm({ current: 'same-pass-1', next: 'same-pass-1', confirm: 'same-pass-1' }).next, A.WORDS.same);
  const mismatch = A.checkForm({ current: 'a', next: 'new-pass-22', confirm: 'new-pass-23' });
  assert.deepEqual(Object.keys(mismatch), ['confirm']);
  assert.equal(mismatch.confirm, A.WORDS.mismatch);
});

test('with Octo the change is one form post signed with the current password', async () => {
  const win = load();
  const A = win.OctoAccountPage;
  const sent = [];
  const client = {
    postForm: async (endpoint, params, opts) => {
      sent.push({ endpoint, params, session: opts.customSession });
      return { status: 'ok' };
    },
  };
  const result = await A.changePassword(
    { client, subsonic: win.OctoSubsonic, fetchImpl: async () => { throw new Error('Navidrome is never asked'); } },
    { username: 'listener', current: 'Old pass ü', next: 'New pass ü 9' },
  );
  assert.deepEqual(JSON.parse(JSON.stringify(result)), { ok: true, via: 'octo' });
  assert.equal(sent.length, 1);
  assert.equal(sent[0].endpoint, 'changePassword');
  assert.equal(sent[0].params.username, 'listener');
  assert.equal(sent[0].params.password, `enc:${Buffer.from('New pass ü 9', 'utf8').toString('hex')}`);
  const session = sent[0].session;
  assert.equal(session.mode, 'token');
  assert.equal(session.username, 'listener');
  assert.equal(session.token, win.OctoSubsonic.md5Hex(`Old pass ü${session.salt}`), 'signed with the typed current password');
});

test('a wrong current password is refused by the server and lands on its field', async () => {
  const win = load();
  const A = win.OctoAccountPage;
  const client = { postForm: async () => { throw failure('Wrong username or password', { code: 40 }); } };
  const result = await A.changePassword(
    { client, subsonic: win.OctoSubsonic, fetchImpl: async () => { throw new Error('never'); } },
    { username: 'listener', current: 'nope', next: 'New pass 99' },
  );
  assert.equal(result.ok, false);
  assert.equal(result.field, 'current');
  assert.equal(result.words, A.WORDS.currentWrong);

  const refused = await A.changePassword(
    { client: { postForm: async () => { throw failure('User is not authorized for the given operation', { code: 50 }); } }, subsonic: win.OctoSubsonic, fetchImpl: null },
    { username: 'kid', current: 'pass-word-1', next: 'New pass 99' },
  );
  assert.equal(refused.ok, false);
  assert.equal(refused.field, undefined);
  assert.equal(refused.words, win.OctoPlayerPages.WORDS.notAllowed);

  const short = await A.changePassword(
    { client: { postForm: async () => { throw failure('Password must be at least 8 characters.', { code: 0 }); } }, subsonic: win.OctoSubsonic, fetchImpl: null },
    { username: 'kid', current: 'pass-word-1', next: 'New pass 99' },
  );
  assert.equal(short.words, 'Password must be at least 8 characters.', "the server's own reason reaches the person");
});

test("with Navidrome the change goes through Navidrome's own user API, the way its web app does it", async () => {
  const win = load();
  const A = win.OctoAccountPage;
  const record = { id: 'u-1', userName: 'listener', name: 'Lis Tener', email: 'l@home.test', isAdmin: false, libraries: [{ id: 1 }] };
  const { fetchImpl, calls } = fakeFetch({
    'POST /auth/login': jsonReply(200, { id: 'u-1', token: 'jwt-1', username: 'listener' }),
    'GET /api/user/u-1': jsonReply(200, record),
    'PUT /api/user/u-1': jsonReply(200, { ...record }),
  });
  const client = { postForm: async () => { throw failure('Server returned HTTP 501 for changePassword.'); } };
  const result = await A.changePassword(
    { client, subsonic: win.OctoSubsonic, fetchImpl },
    { username: 'listener', current: 'old-pass-1', next: 'new-pass-22' },
  );
  assert.deepEqual(JSON.parse(JSON.stringify(result)), { ok: true, via: 'navidrome' });
  assert.deepEqual(calls.map(c => `${c.method} ${c.url}`), ['POST /auth/login', 'GET /api/user/u-1', 'PUT /api/user/u-1']);
  assert.deepEqual(calls[0].body, { username: 'listener', password: 'old-pass-1' });
  assert.equal(calls[1].headers['X-ND-Authorization'], 'Bearer jwt-1');
  assert.equal(calls[2].headers['X-ND-Authorization'], 'Bearer jwt-1');
  const put = calls[2].body;
  assert.equal(put.name, 'Lis Tener', 'the whole record goes back, so nothing else is blanked');
  assert.equal(put.email, 'l@home.test');
  assert.deepEqual(put.libraries, [{ id: 1 }]);
  assert.equal(put.currentPassword, 'old-pass-1');
  assert.equal(put.password, 'new-pass-22');
  assert.equal(put.changePassword, true);
});

test("Navidrome's refusals read as plain words", async () => {
  const win = load();
  const A = win.OctoAccountPage;
  const notImplemented = { postForm: async () => { throw failure('Server returned HTTP 501 for changePassword.'); } };
  const run = routes => A.changePassword(
    { client: notImplemented, subsonic: win.OctoSubsonic, fetchImpl: fakeFetch(routes).fetchImpl },
    { username: 'listener', current: 'old-pass-1', next: 'new-pass-22' },
  );
  const signedIn = jsonReply(200, { id: 'u-1', token: 'jwt-1' });
  const record = jsonReply(200, { id: 'u-1', userName: 'listener' });

  const wrong = await run({ 'POST /auth/login': jsonReply(401, { error: 'Invalid username or password' }) });
  assert.equal(wrong.field, 'current');
  const editingOff = await run({ 'POST /auth/login': signedIn, 'GET /api/user/u-1': record, 'PUT /api/user/u-1': jsonReply(403, {}) });
  assert.equal(editingOff.words, A.WORDS.editingOff);
  const mismatch = await run({
    'POST /auth/login': signedIn,
    'GET /api/user/u-1': record,
    'PUT /api/user/u-1': jsonReply(400, { errors: { currentPassword: 'ra.validation.passwordDoesNotMatch' } }),
  });
  assert.equal(mismatch.field, 'current');
  const down = await run({ 'POST /auth/login': jsonReply(502, null) });
  assert.equal(down.words, win.OctoPlayerPages.WORDS.noAnswer);
  const gone = await A.changePassword(
    { client: notImplemented, subsonic: win.OctoSubsonic, fetchImpl: async () => { throw new TypeError('Failed to fetch'); } },
    { username: 'listener', current: 'old-pass-1', next: 'new-pass-22' },
  );
  assert.equal(gone.words, win.OctoPlayerPages.WORDS.noAnswer);
});

function fakeStage() {
  return { innerHTML: '', querySelector: () => null, querySelectorAll: () => [], addEventListener: () => {} };
}

function pageCtx(stage, session, profile) {
  return {
    stage: () => stage,
    client: { getSession: () => session },
    esc: s => String(s ?? '').replace(/[&<>"']/g, c => `&#${c.charCodeAt(0)};`),
    stateCard: (title, body) => `<div class="state-card"><h3>${title}</h3><p>${body}</p></div>`,
    profile: async () => profile,
    live: () => true,
    animateStage: () => {},
    toast: () => {},
  };
}

test('the page shows who is signed in and a form password managers understand', async () => {
  const { OctoAccountPage: A } = load();
  const stage = fakeStage();
  await A.render(pageCtx(stage, { mode: 'token', username: 'brandon' }, { adminRole: true }));
  const html = stage.innerHTML;
  assert.match(html, /<h1>Your account<\/h1>/);
  assert.match(html, /Signed in as <strong>brandon<\/strong>/);
  assert.match(html, /name="username" autocomplete="username" value="brandon" hidden readonly/);
  assert.match(html, /name="current" autocomplete="current-password"/);
  assert.equal((html.match(/autocomplete="new-password"/g) || []).length, 2);
  assert.match(html, /At least 8 characters\./);
  assert.match(html, /<button type="submit" class="btn btn-primary"[^>]*>Change password<\/button>/);
  assert.match(html, /role="alert"/);

  const keyOnly = fakeStage();
  await A.render(pageCtx(keyOnly, { mode: 'apiKey', apiKey: 'k', username: 'API Key' }, null));
  assert.doesNotMatch(keyOnly.innerHTML, /data-acct-form/);
  assert.match(keyOnly.innerHTML, /Sign in with your password/);
});

test('too many wrong tries says how long to wait, in the words of a person already signed in', async () => {
  const win = load();
  const A = win.OctoAccountPage;
  const asked = { username: 'listener', current: 'nope', next: 'New pass 99' };
  const octo = await A.changePassword(
    { client: { postForm: async () => { throw failure('Too many sign-in attempts. Try again later.', { code: 0 }); } }, subsonic: win.OctoSubsonic, fetchImpl: null },
    asked,
  );
  assert.equal(octo.words, A.WORDS.tooMany);
  assert.match(octo.words, /password attempts.*15 minutes/);
  const { fetchImpl } = fakeFetch({ 'POST /auth/login': jsonReply(429, {}) });
  const navidrome = await A.changePassword(
    { client: { postForm: async () => { throw failure('Server returned HTTP 501 for changePassword.'); } }, subsonic: win.OctoSubsonic, fetchImpl },
    asked,
  );
  assert.equal(navidrome.words, A.WORDS.tooManyNavidrome);
});
