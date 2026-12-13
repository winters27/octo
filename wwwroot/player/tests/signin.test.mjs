// The web player's sign-in, in the look every sign-in shares (/brand/signin.css): its markup, the
// two ways in, where a refusal is said, and the files its service worker keeps.
//   node --test wwwroot/player/tests/signin.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const read = rel => readFileSync(new URL(rel, import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const appSrc = read('../app.js');
const html = read('../index.html');
const swSrc = read('../sw.js');
const screen = html.slice(html.indexOf('id="auth-screen"'), html.indexOf('<!-- ══ MAIN APP SHELL'));

const slice = (from, to) => {
  const start = appSrc.indexOf(from);
  const end = appSrc.indexOf(to, start);
  assert.ok(start >= 0 && end > start, from);
  return appSrc.slice(start, end);
};

// The sign-in's handlers over stand-in elements and a client that answers with `outcome`.
function world(outcome = null, hash = '', hostname = 'music.example.com') {
  const els = new Map();
  const $ = id => {
    if (!els.has(id)) els.set(id, { id, value: '', textContent: '', hidden: false, heard: {}, focused: 0, focus() { this.focused += 1; }, addEventListener(name, fn) { this.heard[name] = fn; } });
    return els.get(id);
  };
  const calls = { said: [], busy: [], sent: [], entered: 0, went: [] };
  const context = {
    $,
    URLSearchParams,
    ui: { authMode: 'password' },
    window: {
      location: { hostname, hash },
      history: { replaceState: (_, __, to) => calls.went.push(to) },
      OctoSignIn: { say: (_, words, field) => calls.said.push([words, field?.id || null]), busy: (_, __, words) => calls.busy.push(words) },
    },
    client: { async signIn(creds) { calls.sent.push({ ...creds }); if (outcome) throw outcome; } },
    enterApp: async () => { calls.entered += 1; },
  };
  vm.createContext(context);
  vm.runInContext(`${slice('  function isSubsonicAuthError(err)', '  function hasRadioDiscoveryExtension(')}\n${slice("    if ($('auth-where')", '    function setAccountMenuOpen(')}`, context);
  return { $, ui: context.ui, calls, submit: () => $('auth-form').heard.submit({ preventDefault() {} }) };
}

test('the sign-in names its server, labels every field and keeps what a password manager needs', () => {
  assert.equal(world().$('auth-where').textContent, 'Sign in to the music at music.example.com');
  for (const id of ['auth-user', 'auth-pass', 'auth-apikey']) {
    assert.match(screen, new RegExp(`<label for="${id}">[^<]+</label>\\s*<input [^>]*id="${id}"[^>]*placeholder=" "`));
  }
  assert.match(screen, /id="auth-user" name="username" autocomplete="username"/);
  assert.match(screen, /id="auth-pass" name="password" autocomplete="current-password"/);
  assert.match(screen, /<a href="\/admin">Open the dashboard<\/a>/);
  assert.doesNotMatch(screen, /octo_logo|auth-card|auth-seg|onerror/);
});

test('an address nobody would call a name is left out of the greeting', () => {
  for (const hostname of ['192.168.50.21', 'localhost', '127.0.0.1', 'nas', '[fe80::1]', '']) {
    assert.equal(world(null, '', hostname).$('auth-where').textContent, 'Sign in to your music', hostname);
  }
  assert.equal(world(null, '', 'demo.octoplayer.app').$('auth-where').textContent, 'Sign in to the music at demo.octoplayer.app');
  assert.equal(world(null, '', 'nas.local').$('auth-where').textContent, 'Sign in to the music at nas.local');
});

test('a link can fill the sign-in, which still waits for a press and leaves the address bar', async () => {
  const w = world(null, '#/signin?user=demo&password=d%26mo');
  assert.deepEqual([w.$('auth-user').value, w.$('auth-pass').value], ['demo', 'd&mo']);
  assert.deepEqual([w.calls.went, w.calls.sent], [['#/'], []]);
  await w.submit();
  assert.deepEqual(w.calls.sent, [{ mode: 'token', username: 'demo', password: 'd&mo' }]);
  assert.equal(w.$('auth-pass').value, '');

  const plain = world(null, '#/album/a1?user=demo&password=demo');
  assert.deepEqual([plain.$('auth-user').value, plain.$('auth-pass').value, plain.calls.went], ['', '', []]);
});

test('an API key and a password swap places, and a swap clears the last error', () => {
  const w = world();
  w.$('auth-mode-key').heard.click();
  assert.equal(w.ui.authMode, 'apiKey');
  assert.deepEqual(['auth-pass-fields', 'auth-key-fields', 'auth-mode-key', 'auth-mode-pass'].map(id => w.$(id).hidden), [true, false, true, false]);
  assert.equal(w.$('auth-apikey').focused, 1);
  w.$('auth-mode-pass').heard.click();
  assert.deepEqual(['auth-pass-fields', 'auth-key-fields', 'auth-mode-key', 'auth-mode-pass'].map(id => w.$(id).hidden), [false, true, false, true]);
  assert.deepEqual(w.calls.said, [['', null], ['', null]]);
});

test('a wrong password is said about the password, which is emptied for the next try', async () => {
  const w = world(Object.assign(new Error('Wrong username or password'), { code: 40 }));
  w.$('auth-user').value = 'mina';
  w.$('auth-pass').value = 'hunter22';
  await w.submit();
  assert.deepEqual(w.calls.sent, [{ mode: 'token', username: 'mina', password: 'hunter22' }]);
  assert.deepEqual(w.calls.busy, ['Checking', '']);
  assert.deepEqual(w.calls.said.at(-1), ['Wrong username or password', 'auth-pass']);
  assert.equal(w.$('auth-pass').value, '');
  assert.equal(w.$('auth-pass').focused, 1);
});

test('a server that does not answer keeps what was typed and says so plainly', async () => {
  for (const trouble of [new TypeError('Failed to fetch'), new Error('Server returned HTTP 502 for ping.'), new Error('Unexpected response from server.')]) {
    const w = world(trouble);
    w.$('auth-user').value = 'mina';
    w.$('auth-pass').value = 'hunter22';
    await w.submit();
    assert.deepEqual(w.calls.said.at(-1), ['Octo didn’t answer. Check your connection and try again.', null]);
    assert.equal(w.$('auth-pass').value, 'hunter22');
  }
});

test('a good sign-in empties both secrets and opens the player', async () => {
  const w = world();
  w.$('auth-mode-key').heard.click();
  w.$('auth-apikey').value = 'key';
  await w.submit();
  assert.deepEqual(w.calls.sent, [{ mode: 'apiKey', apiKey: 'key' }]);
  assert.equal(w.calls.entered, 1);
  assert.equal(w.$('auth-apikey').value, '');
});

test('the service worker keeps every file of the look, and serves it from the shell cache', () => {
  for (const file of ['signin.css', 'signin-light.css', 'signin.js', 'grain.png', 'octopus-backlit.svg']) {
    assert.ok(swSrc.includes(`'/brand/${file}'`), file);
  }
  const context = { self: { addEventListener() {}, location: {} } };
  vm.runInNewContext(`${swSrc}\nthis.cacheable = path => isCacheableShellRequest({ pathname: path });`, context);
  assert.equal(context.cacheable('/brand/grain.png'), true);
  assert.equal(context.cacheable('/rest/ping'), false);
});
