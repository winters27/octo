// The sign-in screen: it opens on the recovery code while no Navidrome address is saved, builds
// the recovery words from the session's hint, shows the server's words on a refusal, lands on
// Music server after a first sign-in with the code, and the Restart question warns a code
// session what it will sign in with next.
//
//   node --test wwwroot/admin/tests/signin_first_run.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const admin = readFileSync(new URL('../admin.js', import.meta.url), 'utf8');

function slice(from, to) {
  const start = admin.indexOf(from);
  const end = admin.indexOf(to, start);
  assert.ok(start >= 0 && end > start, `${from} is in admin.js`);
  return admin.slice(start, end);
}

const errorsBlock = slice('// ── Errors', '// ── end Errors');
const gateBlock = slice('// The session body the page last read', 'const ready = ensureSignedIn();');
const signedInBlock = slice('// Whether this browser is signed in with the recovery code', 'async function loadSignedIn');
const restartNote = slice('// The sentence the Restart question adds', "document.getElementById('restart-btn')");

const escapeHtml = s => String(s ?? '').replace(/[&<>"']/g, c =>
  ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));

function element() {
  return { hidden: false, textContent: '', innerHTML: '', value: '', inert: false, focus() { this.focused = true; } };
}

// A page with the gate's elements and a scripted session and sign-in.
function page({ session, signIn = { status: 200, body: { user: 'admin', recovery: true, navidromeSet: false } }, hash = '' }) {
  const ids = ['signin-gate', 'gate-user', 'gate-pass', 'gate-code', 'gate-error', 'gate-use-code', 'gate-navidrome',
    'gate-recovery', 'gate-recovery-text', 'gate-form', 'signin-off-banner'];
  const elements = Object.fromEntries(ids.map(id => [id, element()]));
  const calls = { shown: [], opened: [] };
  const context = {
    console: { warn() {} },
    escapeHtml,
    location: { hash },
    fetch: async (url, options) => {
      if (url === '/api/admin/browse/session') {
        return { ok: true, status: 200, json: async () => (calls.signedIn ? { signedIn: true } : session) };
      }
      if (signIn === 'down') throw new TypeError('Failed to fetch');
      calls.sent = { url, body: JSON.parse(options.body) };
      calls.signedIn = signIn.status === 200;
      return { ok: signIn.status === 200, status: signIn.status, json: async () => signIn.body };
    },
    document: {
      getElementById: id => elements[id] ?? null,
      querySelector: () => ({ inert: false }),
    },
    showSignedIn: (...args) => calls.shown.push(args),
    openTab: address => calls.opened.push(address),
  };
  vm.createContext(context);
  vm.runInContext(errorsBlock, context);
  vm.runInContext(gateBlock, context);
  return { context, elements, calls };
}

const tick = () => new Promise(resolve => setImmediate(resolve));
const hint = { logCommand: 'docker logs octo', catCommand: 'docker exec octo cat /app/config/admin-recovery-code', file: '/app/config/admin-recovery-code' };

test('recovery words: the four cases of the hint', () => {
  const { context } = page({ session: {} });
  const words = session => context.recoveryWords(session);
  assert.equal(words({ navidromeSet: false, recoveryHint: hint }),
    "Octo hasn't found your Navidrome server yet, so sign in this first time with the one-time code. It's at the end of Octo's log (<code>docker logs octo</code>) and in the file <code>/app/config/admin-recovery-code</code>.");
  assert.equal(words({ navidromeSet: false, recoveryHint: { file: 'C:\\Octo\\admin-recovery-code' } }),
    "Octo hasn't found your Navidrome server yet, so sign in this first time with the one-time code. It's at the end of Octo's log and in the file <code>C:\\Octo\\admin-recovery-code</code>.");
  assert.equal(words({ navidromeSet: true, recoveryHint: hint }),
    'Your recovery code is in the file <code>/app/config/admin-recovery-code</code>. To show it: <code>docker exec octo cat /app/config/admin-recovery-code</code>. Each code works once.');
  assert.equal(words({ navidromeSet: true, recoveryHint: { file: '/etc/octo/admin-recovery-code' } }),
    'Your recovery code is in the file <code>/etc/octo/admin-recovery-code</code>. Each code works once.');
  assert.ok(words({ navidromeSet: true, recoveryHint: { file: '<b>x</b>' } }).includes('&lt;b&gt;'), 'a value is escaped');
});

test('with no Navidrome address the gate opens on the recovery code and offers no way back', async () => {
  const { context, elements } = page({ session: { signedIn: false, navidromeSet: false, recoveryHint: hint } });
  context.signInGate();
  await tick();
  assert.equal(elements['gate-recovery'].hidden, false);
  assert.equal(elements['gate-navidrome'].hidden, true);
  assert.equal(elements['gate-use-code'].hidden, true);
  assert.match(elements['gate-recovery-text'].innerHTML, /^Octo hasn't found your Navidrome server yet/);
});

test('with a Navidrome address the gate opens on Navidrome and the toggle shows the recovery words', async () => {
  const { context, elements } = page({ session: { signedIn: false, navidromeSet: true, recoveryHint: hint } });
  context.signInGate();
  await tick();
  assert.equal(elements['gate-navidrome'].hidden, false);
  assert.equal(elements['gate-recovery'].hidden, true);
  assert.equal(elements['gate-use-code'].hidden, false);
  elements['gate-use-code'].onclick();
  assert.equal(elements['gate-recovery'].hidden, false);
  assert.match(elements['gate-recovery-text'].innerHTML, /^Your recovery code is in the file/);
});

test("a refused sign-in shows the server's words, the fallback for engine text, and NO_ANSWER when nothing answers", async () => {
  const refused = page({ session: { navidromeSet: true }, signIn: { status: 401, body: { error: 'That code is not right.' } } });
  refused.context.signInGate();
  await tick();
  refused.elements['gate-user'].value = 'a';
  refused.elements['gate-pass'].value = 'b';
  await refused.elements['gate-form'].onsubmit({ preventDefault() {} });
  assert.equal(refused.elements['gate-error'].textContent, 'That code is not right.');

  const engine = page({ session: { navidromeSet: true }, signIn: { status: 500, body: { error: 'HTTP 500 from reqwest' } } });
  engine.context.signInGate();
  await tick();
  engine.elements['gate-user'].value = 'a';
  engine.elements['gate-pass'].value = 'b';
  await engine.elements['gate-form'].onsubmit({ preventDefault() {} });
  assert.equal(engine.elements['gate-error'].textContent, "Couldn't sign in. Try again in a moment.");

  const down = page({ session: { navidromeSet: true }, signIn: 'down' });
  down.context.signInGate();
  await tick();
  down.elements['gate-user'].value = 'a';
  down.elements['gate-pass'].value = 'b';
  await down.elements['gate-form'].onsubmit({ preventDefault() {} });
  assert.equal(down.elements['gate-error'].textContent, vm.runInContext('NO_ANSWER', down.context));
});

async function firstRun(hash, answer) {
  const world = page({ session: { signedIn: false, signInOff: false, navidromeSet: false, recoveryHint: hint }, hash,
    signIn: { status: 200, body: { user: 'admin', recovery: true, ...answer } } });
  const done = world.context.ensureSignedIn();
  await tick();
  world.elements['gate-code'].value = 'ABCD';
  await world.elements['gate-form'].onsubmit({ preventDefault() {} });
  await done;
  return world;
}

test('a first sign-in with the code and no Navidrome address lands on Music server, unless a link went elsewhere', async () => {
  assert.deepEqual((await firstRun('', { navidromeSet: false })).calls.opened, ['subsonic']);
  assert.deepEqual((await firstRun('#status', { navidromeSet: false })).calls.opened, ['subsonic']);
  assert.deepEqual((await firstRun('#library', { navidromeSet: false })).calls.opened, []);
  assert.deepEqual((await firstRun('', { navidromeSet: true })).calls.opened, []);
});

test('the footer remembers a code session and the Restart question says what comes next', () => {
  const context = {
    forgetFamilySupport() {},
    signedInAs: null,
    currentSettings: null,
    document: { getElementById: () => ({ hidden: false, textContent: '' }) },
  };
  vm.createContext(context);
  vm.runInContext(signedInBlock, context);
  vm.runInContext(restartNote, context);
  context.showSignedIn('admin', false);
  assert.equal(context.restartSignInNote(), '', 'an account sign-in adds nothing');
  context.showSignedIn('admin', true);
  assert.equal(context.restartSignInNote(),
    "\n\nYou'll sign in again after the restart, with a new recovery code. Octo prints it in its log when it starts.");
  context.currentSettings = { Subsonic: { Url: 'http://navidrome:4533' } };
  assert.equal(context.restartSignInNote(),
    "\n\nYou'll sign in again after the restart, with your Navidrome admin account.");
  context.currentSettings = { Subsonic: { Url: '   ' } };
  assert.match(context.restartSignInNote(), /new recovery code/, 'a blank address is no address');
  context.showSignedIn(null, false);
  assert.equal(context.restartSignInNote(), '');
});

test('the Restart handler puts the sentence before the unsaved note', () => {
  assert.match(admin, /\$\{restartSignInNote\(\)\}\$\{unsavedNote\}/);
});

test('the sign-in page keeps no recovery words of its own', () => {
  const html = readFileSync(new URL('../index.html', import.meta.url), 'utf8');
  assert.ok(!html.includes('docker exec octo cat'), 'the command comes from the session hint');
  assert.ok(html.includes('id="gate-recovery-text"'));
  assert.ok(html.includes('Sign in with your Navidrome admin account (the first account you made in Navidrome). Octo checks it with Navidrome and never keeps the password.'));
});

// session-first.js in the head, with a session answered when the test says so.
function headScript() {
  const marks = {};
  const asked = [];
  const context = {
    AbortSignal: { timeout: ms => ms },
    window: {},
    document: { documentElement: { setAttribute: (name, value) => { marks[name] = value; }, removeAttribute: name => { delete marks[name]; } } },
    fetch: (url, options) => new Promise((resolve, reject) => {
      asked.push({ url, wait: options.signal, answer: body => resolve({ json: async () => body }), fail: () => reject(new Error('down')) });
    }),
  };
  vm.createContext(context);
  vm.runInContext(readFileSync(new URL('../session-first.js', import.meta.url), 'utf8'), context);
  return { window: context.window, asked: asked[0], state: () => marks['data-session'] };
}

test('the dashboard stays out of sight until the answer is that it may show', async () => {
  for (const [session, state] of [[{ signedIn: true }, undefined], [{ signInOff: true }, undefined], [{ signedIn: false }, 'sign-in'],
    [{ signedIn: false, needsBootstrap: true }, 'sign-in first-admin']]) {
    const head = headScript();
    assert.equal(head.state(), 'asking');
    head.asked.answer(session);
    assert.deepEqual(await head.window.OctoSession.first, session);
    assert.equal(head.state(), state, JSON.stringify(session));
  }
  const down = headScript();
  assert.equal(down.asked.wait, 10000);
  down.asked.fail();
  assert.equal(Object.keys(await down.window.OctoSession.first).length, 0);
  assert.equal(down.state(), 'sign-in');
  down.window.OctoSession.show();
  assert.equal(down.state(), undefined);
});

test('the page asks before its styles load, hides everything but the sign-in, and asks only once', async () => {
  const html = readFileSync(new URL('../index.html', import.meta.url), 'utf8');
  assert.ok(html.indexOf('/admin/session-first.js') < html.indexOf('rel="stylesheet"'));
  const css = readFileSync(new URL('../admin.css', import.meta.url), 'utf8');
  assert.ok(css.includes('html[data-session] body > :not(.signin-gate) { visibility: hidden; }'));
  const world = page({ session: {} });
  let shown = 0;
  let fetched = 0;
  const { fetch } = world.context;
  world.context.fetch = (...args) => { fetched += 1; return fetch(...args); };
  world.context.window = { OctoSession: { first: Promise.resolve({ signedIn: false, navidromeSet: true }), show: () => { shown += 1; } } };
  world.context.ensureSignedIn();
  await tick();
  assert.deepEqual([shown, fetched, world.elements['signin-gate'].hidden], [1, 0, false]);
});

// The shared sign-in look (brand/signin.js), recording what the gate asks of it.
function withLook(options) {
  const world = page(options);
  const asked = [];
  for (const id of ['gate-title', 'gate-where', 'gate-desc', 'gate-submit', 'gate-bootstrap', 'gate-boot-hint',
    'gate-boot-user', 'gate-boot-name', 'gate-boot-pass', 'gate-boot-confirm']) world.elements[id] = element();
  world.context.location.host = 'music.example:5274';
  world.context.window = { OctoSignIn: {
    say: (error, words, field) => { error.textContent = words; if (words) asked.push(['say', words, field ?? null]); },
    busy: (form, button, words) => asked.push(['busy', words, world.elements['gate-use-code'].disabled]),
  } };
  return { ...world, asked, submit: () => world.elements['gate-form'].onsubmit({ preventDefault() {} }) };
}

test('a wrong password is checked, emptied and said in its own row; anything else leaves it typed', async () => {
  for (const [signIn, words, left] of [
    [{ status: 401, body: { error: 'Invalid username or password.' } }, 'Wrong username or password.', ''],
    [{ status: 401, body: { error: 'That username or password is wrong. Use the one you sign in to Navidrome with.' } }, 'Wrong username or password.', ''],
    [{ status: 401, body: { error: 'That account is not an administrator.' } }, 'That account is not an administrator.', 'typed'],
    [{ status: 429, body: { error: 'Too many wrong sign-ins. Try again in 15 minutes.' } }, 'Too many wrong sign-ins. Try again in 15 minutes.', 'typed'],
    ['down', null, 'typed'],
  ]) {
    const world = withLook({ session: { navidromeSet: true, recoveryHint: hint }, signIn });
    world.context.signInGate();
    await tick();
    assert.equal(world.elements['gate-title'].textContent, 'Welcome back');
    assert.equal(world.elements['gate-where'].textContent, 'Sign in to the dashboard at music.example:5274');
    world.elements['gate-user'].value = 'mina';
    world.elements['gate-pass'].value = 'typed';
    await world.submit();
    const [checking, done, said] = world.asked;
    assert.deepEqual([checking[1], done[1]], ['Checking', '']);
    assert.equal(world.elements['gate-use-code'].disabled, false);
    assert.equal(said[1], words ?? vm.runInContext('NO_ANSWER', world.context));
    assert.equal(said[2], left ? null : world.elements['gate-pass']);
    assert.equal(world.elements['gate-pass'].value, left);
  }
});

test('the first admin is welcomed, and a missing name, a short or a different password is said where it is', async () => {
  const world = withLook({ session: { navidromeSet: true }, signIn: { status: 200, body: { user: { username: 'mina' } } } });
  world.context.signInGate({ serverMode: 'octo', needsBootstrap: true });
  await tick();
  const at = id => world.elements[id];
  assert.deepEqual([at('gate-title').textContent, at('gate-submit').textContent, at('gate-boot-hint').hidden, at('gate-use-code').hidden],
    ['Welcome to Octo', 'Create the admin', false, true]);
  await world.submit();
  at('gate-boot-user').value = 'mina';
  at('gate-boot-pass').value = 'short';
  await world.submit();
  at('gate-boot-pass').value = 'long enough';
  at('gate-boot-confirm').value = 'another one';
  await world.submit();
  assert.deepEqual(world.asked.map(a => a[2]), [at('gate-boot-user'), at('gate-boot-pass'), at('gate-boot-confirm')]);
  assert.equal(at('gate-boot-confirm').value, '');
  assert.equal(world.calls.sent, undefined, 'nothing was sent');
  at('gate-boot-confirm').value = 'long enough';
  await world.submit();
  assert.deepEqual(world.calls.sent, { url: '/api/admin/accounts/bootstrap', body: { username: 'mina', displayName: null, password: 'long enough' } });
  assert.equal(at('signin-gate').hidden, true);
});
