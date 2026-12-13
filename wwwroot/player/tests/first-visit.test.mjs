// What someone who isn't signed in finds: the sign-in, or one button on a server nobody can sign in
// to yet, and a link to the dashboard only where the dashboard opens.
//   node --test wwwroot/player/tests/first-visit.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const read = rel => readFileSync(new URL(rel, import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const source = read('../first-visit.js');
const appSrc = read('../app.js');
const html = read('../index.html');

const sandbox = { window: {}, AbortController };
vm.createContext(sandbox);
vm.runInContext(source, sandbox, { filename: 'first-visit.js' });
const FirstVisit = sandbox.window.OctoFirstVisit;

const json = body => ({ ok: true, status: 200, type: 'basic', json: async () => body });
const status = code => ({ ok: code < 300, status: code, type: 'basic', json: async () => { throw new SyntaxError('not JSON'); } });
const gateway = { ok: false, status: 0, type: 'opaqueredirect', json: async () => { throw new TypeError('opaque'); } };

const NEW_SERVER = { startupMode: 'octo', serverMode: 'octo', needsBootstrap: true, navidromeSet: false };
const OCTO = { ...NEW_SERVER, needsBootstrap: false };
const NAVIDROME = { startupMode: 'navidrome', serverMode: 'navidrome', needsBootstrap: false, navidromeSet: true };
const NO_NAVIDROME = { ...NAVIDROME, navidromeSet: false };

const tick = () => new Promise(resolve => setImmediate(resolve));

// The sign-in screen's elements over a server that answers `session` and `page`, with timers the
// test fires and answers it can hold back.
function visit({ session, page = status(200), hostname = 'nas', seen = null, held = false } = {}) {
  const server = { session, page };
  const asked = [];
  const heard = {};
  const waiting = [];
  const timers = new Map();
  let nextTimer = 0;
  const stored = new Map(seen ? [[FirstVisit.SEEN_KEY, seen]] : []);
  const doc = {
    hidden: false,
    activeElement: null,
    addEventListener: (name, fn) => { heard[name] = fn; },
    getElementById: id => els[id],
  };
  const el = id => {
    const classes = new Set();
    return {
      id,
      hidden: false,
      textContent: '',
      classList: { add: c => classes.add(c), remove: c => classes.delete(c), contains: c => classes.has(c) },
      contains: other => id === 'auth-form' && other?.id === 'auth-user',
      focus() { doc.activeElement = this; },
    };
  };
  const els = Object.fromEntries(['auth-screen', 'auth-title', 'auth-where', 'auth-form', 'auth-setup', 'auth-help',
    'auth-help-words', 'auth-dashboard', 'auth-user'].map(id => [id, el(id)]));
  els['auth-setup'].hidden = true;
  els['auth-dashboard'].hidden = true;
  const win = { location: { hostname }, addEventListener: (name, fn) => { heard[name] = fn; } };
  const fetchImpl = async (url, options) => {
    asked.push({ url, method: options.method || 'GET', credentials: options.credentials, redirect: options.redirect });
    if (held) await new Promise((resolve, reject) => {
      waiting.push(resolve);
      options.signal.addEventListener('abort', () => reject(new DOMException('gone', 'AbortError')));
    });
    const answer = url === '/admin' ? server.page : server.session;
    const given = typeof answer === 'function' ? answer(options) : answer;
    if (!given) throw new TypeError('Failed to fetch');
    return given;
  };
  const first = FirstVisit.create({
    doc,
    win,
    fetchImpl,
    storage: { getItem: key => stored.get(key) ?? null, setItem: (key, value) => stored.set(key, value) },
    timers: {
      setTimeout: (fn, ms) => { timers.set(++nextTimer, { fn, ms }); return nextTimer; },
      clearTimeout: id => timers.delete(id),
    },
  });
  return {
    first,
    server,
    asked,
    heard,
    doc,
    els,
    stored,
    timers,
    answerAll: () => waiting.splice(0).forEach(go => go()),
    fire: ms => [...timers].filter(([, timer]) => timer.ms === ms).forEach(([id, timer]) => { timers.delete(id); timer.fn(); }),
    shown: () => ({
      title: els['auth-title'].textContent,
      where: els['auth-where'].textContent,
      form: !els['auth-form'].hidden,
      setup: els['auth-setup'].hidden ? '' : els['auth-setup'].textContent,
      help: els['auth-help'].hidden ? '' : els['auth-help-words'].textContent,
      dashboardLink: !els['auth-dashboard'].hidden,
    }),
  };
}

test('a server with no accounts shows one button to the first admin and no sign-in', async () => {
  const v = visit({ session: json(NEW_SERVER) });
  await v.first.arrive();
  assert.deepEqual(v.shown(), {
    title: 'Welcome to Octo',
    where: 'This server has no accounts yet. Create the first admin, then come back here to listen.',
    form: false,
    setup: 'Create the first admin',
    help: 'Does someone else run this server? Ask them to finish setting it up.',
    dashboardLink: false,
  });
});

test('a server in front of Navidrome with no address saved shows one button to finish setting up', async () => {
  const v = visit({ session: json(NO_NAVIDROME) });
  await v.first.arrive();
  assert.equal(v.shown().setup, 'Finish setting up');
  assert.equal(v.shown().form, false);
  assert.match(v.shown().where, /isn’t connected to Navidrome yet/);
});

test('nothing links to a dashboard that does not open from here', async () => {
  for (const session of [NEW_SERVER, NO_NAVIDROME, OCTO, NAVIDROME]) {
    for (const page of [status(404), status(403), null]) {
      const v = visit({ session: json(session), page });
      await v.first.arrive();
      assert.equal(v.shown().setup, '', session.startupMode);
      assert.equal(v.shown().dashboardLink, false, session.startupMode);
    }
  }
  const split = visit({ session: status(404), page: status(404) });
  await split.first.arrive();
  assert.deepEqual(split.shown(), {
    title: 'Welcome to Octo',
    where: 'Sign in to your music',
    form: true,
    setup: '',
    help: 'No account yet? Ask whoever runs this server. Its dashboard doesn’t open from this address.',
    dashboardLink: false,
  });
});

test('a server that can be signed in to says whose account to use', async () => {
  const octo = visit({ session: json(OCTO) });
  await octo.first.arrive();
  assert.deepEqual([octo.shown().form, octo.shown().setup, octo.shown().help, octo.shown().dashboardLink],
    [true, '', 'Need to set up an account or scan your library?', true]);
  const navidrome = visit({ session: json(NAVIDROME) });
  await navidrome.first.arrive();
  assert.deepEqual([navidrome.shown().form, navidrome.shown().help, navidrome.shown().dashboardLink],
    [true, 'Use your Navidrome username and password. Running this server?', true]);
});

test('a mode saved for the next restart changes nothing yet', async () => {
  const v = visit({ session: json({ ...NAVIDROME, serverMode: 'octo', needsBootstrap: true }) });
  await v.first.arrive();
  assert.equal(v.shown().form, true);
});

test('only a browser that has signed in before is welcomed back', async () => {
  const v = visit({ session: json(OCTO) });
  await v.first.arrive();
  assert.equal(v.shown().title, 'Welcome to Octo');
  v.first.remember();
  await v.first.arrive();
  assert.equal(v.shown().title, 'Welcome back');
});

test('no cookie is sent at first, and a gateway that signs people in is asked again with it', async () => {
  const direct = visit({ session: json(OCTO) });
  await direct.first.arrive();
  assert.deepEqual(direct.asked.map(a => [a.method, a.url, a.credentials, a.redirect]), [
    ['GET', '/api/admin/browse/session', 'omit', 'manual'],
    ['HEAD', '/admin', 'omit', 'manual'],
  ]);

  const signedIn = visit({ session: options => (options.credentials === 'omit' ? gateway : json(NEW_SERVER)), page: gateway });
  await signedIn.first.arrive();
  assert.equal(signedIn.shown().setup, 'Create the first admin');

  for (const page of [gateway, status(401)]) {
    const stranger = visit({ session: page, page });
    await stranger.first.arrive();
    assert.deepEqual([stranger.shown().form, stranger.shown().help, stranger.shown().dashboardLink],
      [true, 'Running this server?', true]);
  }
});

test('the screen waits for the answer, but never longer than the hold', async () => {
  const v = visit({ session: json(NEW_SERVER), held: true });
  const arriving = v.first.arrive();
  assert.ok(v.els['auth-screen'].classList.contains('is-asking'));
  v.els['auth-user'].focus();
  v.fire(FirstVisit.HOLD_MS);
  assert.ok(!v.els['auth-screen'].classList.contains('is-asking'));
  assert.equal(v.shown().form, true);
  await tick();
  v.answerAll();
  await arriving;
  assert.equal(v.shown().setup, 'Create the first admin');
  assert.equal(v.doc.activeElement.id, 'auth-title', 'focus leaves the hidden form');
  assert.equal(v.timers.size, 0);
});

test('a server that never answers leaves a plain sign-in', async () => {
  const v = visit({ session: json(NEW_SERVER), held: true });
  const arriving = v.first.arrive();
  await tick();
  v.fire(FirstVisit.ANSWER_LIMIT_MS);
  await arriving;
  assert.deepEqual([v.shown().form, v.shown().setup, v.shown().help, v.shown().dashboardLink],
    [true, '', 'No account yet? Ask whoever runs this server.', false]);
  assert.ok(!v.els['auth-screen'].classList.contains('is-asking'));
});

test('coming back after the first admin was made opens the sign-in', async () => {
  for (const back of [v => v.heard.visibilitychange(), v => v.heard.pageshow({ persisted: true })]) {
    const v = visit({ session: json(NEW_SERVER) });
    await v.first.arrive();
    v.server.session = json(OCTO);
    back(v);
    await tick();
    await tick();
    assert.equal(v.shown().form, true);
    assert.equal(v.doc.activeElement.id, 'auth-user');
    const before = v.asked.length;
    back(v);
    await tick();
    assert.equal(v.asked.length, before, 'a server that is ready is not asked again');
  }
});

test('an address nobody would call a name is left out of the greeting', () => {
  for (const hostname of ['192.168.50.21', 'localhost', '127.0.0.1', 'nas', '[fe80::1]', '', undefined]) {
    assert.equal(FirstVisit.signInPlace(hostname), 'Sign in to your music', hostname);
  }
  assert.equal(FirstVisit.signInPlace('demo.octoplayer.app'), 'Sign in to the music at demo.octoplayer.app');
  assert.equal(FirstVisit.signInPlace('nas.local'), 'Sign in to the music at nas.local');
});

test('the page has every element this draws, and the app asks on the sign-in and remembers a sign-in', () => {
  for (const [, id] of source.matchAll(/\$\('([^']+)'\)/g)) assert.ok(html.includes(`id="${id}"`), id);
  assert.match(html, /id="auth-setup" href="\/admin" hidden/);
  assert.match(html, /id="auth-dashboard" href="\/admin" hidden/);
  assert.ok(html.indexOf('/player/first-visit.js') < html.indexOf('/player/app.js'));
  assert.match(appSrc, /ui\.firstVisit\?\.arrive\(\);/);
  assert.match(appSrc, /ui\.firstVisit\?\.remember\(\);/);
});
