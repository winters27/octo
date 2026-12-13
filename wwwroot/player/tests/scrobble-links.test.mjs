// The Scrobbling settings section (scrobble-links.js):
//   node --test wwwroot/player/tests/scrobble-links.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const read = rel => readFileSync(new URL(rel, import.meta.url), 'utf8');

function load(windowExtras = {}) {
  const listeners = new Map();
  const win = {
    location: { origin: 'https://music.example', pathname: '/player/' },
    addEventListener: (name, fn) => listeners.set(name, fn),
    removeEventListener: name => listeners.delete(name),
    ...windowExtras,
  };
  const sandbox = { window: win, setTimeout, clearTimeout, Date };
  vm.createContext(sandbox);
  vm.runInContext(read('../scrobble-links.js'), sandbox);
  return { api: sandbox.window.OctoScrobbleLinks, win, listeners };
}

const NO_KEY = "Last.fm isn't set up on this server yet. Ask your admin to add a Last.fm API key and shared secret in Octo's settings, then link your account here.";

function links(overrides = {}) {
  return {
    user: 'lee',
    scrobblingAllowed: true,
    lastFm: { available: true, linked: false, account: null, notice: null, lastSent: null, sending: true, ...(overrides.lastFm || {}) },
    listenBrainz: { linked: false, sharedToken: false, sending: true, trouble: null, valid: null, account: null, tokenPage: 'https://listenbrainz.org/settings/', ...(overrides.listenBrainz || {}) },
  };
}

function fakeHost() {
  const handlers = {};
  return {
    innerHTML: '',
    isConnected: true,
    addEventListener: (name, fn) => { handlers[name] = fn; },
    querySelector: () => null,
    handlers,
  };
}

function fakePane(host) {
  return { querySelector: sel => (sel === '[data-scrobble-links]' ? host : null) };
}

function clickOn(selector) {
  return { target: { closest: sel => (sel === selector ? {} : null) } };
}

function manualTimers() {
  const queue = [];
  return {
    set: (fn, ms) => { queue.push({ fn, ms }); return queue.length; },
    clear: () => {},
    runNext: () => { const next = queue.shift(); if (next) next.fn(); },
    pending: () => queue.length,
  };
}

const settle = () => new Promise(resolve => setImmediate(resolve));

test('the callback base is the page origin plus any folder Octo is served under', () => {
  const { api } = load();
  assert.equal(api.callbackBase({ origin: 'https://music.example', pathname: '/player/' }), 'https://music.example');
  assert.equal(api.callbackBase({ origin: 'https://home.example', pathname: '/octo/player/index.html' }), 'https://home.example/octo');
});

test('with no Last.fm key the person reads the plain message and gets no link button', () => {
  const { api } = load();
  const data = links({ lastFm: { available: false, message: NO_KEY } });
  const view = api.lastFmView(data);
  assert.equal(view.state, 'unavailable');
  assert.equal(view.action, null);
  const html = api.contentHtml(data, { state: 'ready' });
  assert.ok(html.includes('Ask your admin'), html);
  assert.ok(!html.includes('data-sl-lastfm-link'), html);
  assert.ok(!/api key"|name="api/i.test(html), html);
});

test('linked services show who they send to, and the shared ListenBrainz token is said plainly', () => {
  const { api } = load();
  const data = links({
    lastFm: { linked: true, account: 'lfm-lee', lastSent: { artist: 'Bladee', title: 'Obedient' } },
    listenBrainz: { linked: false, sharedToken: true },
  });
  const html = api.contentHtml(data, { state: 'ready' });
  assert.ok(html.includes('Scrobbling to lfm-lee.'), html);
  assert.ok(html.includes('Last sent: Bladee, Obedient'), html);
  assert.ok(html.includes('data-sl-lastfm-unlink'), html);
  assert.ok(html.includes('your admin set for this server'), html);
  assert.ok(html.includes('href="https://listenbrainz.org/settings/"'), html);
  assert.ok(html.includes('type="password"'), html);
  const invalid = api.listenBrainzView(links({ listenBrainz: { linked: true, valid: false } }));
  assert.equal(invalid.state, 'invalid');
  assert.ok(invalid.notes[0].text.includes('no longer accepts'));
});

test('text from the server is escaped', () => {
  const { api } = load();
  const html = api.contentHtml(links({ lastFm: { linked: true, account: '<img src=x onerror=1>' } }), { state: 'ready' });
  assert.ok(!html.includes('<img'), html);
  assert.ok(html.includes('&lt;img'), html);
});

test('a refused ListenBrainz token shows its reason inline and is not cleared away', async () => {
  const { api } = load();
  const host = fakeHost();
  const calls = [];
  const client = {
    call: async (name, params) => { calls.push([name, params]); return { scrobbleLinks: links() }; },
    post: async (name, params) => {
      calls.push([name, params]);
      const err = new Error('ListenBrainz rejected this token. Check or regenerate it.');
      err.octoCode = api.CODES.tokenRefused;
      throw err;
    },
  };
  const toasts = [];
  const view = api.mount(fakePane(host), { client, toast: (m, k) => toasts.push([m, k]), window: load().win, requireConnected: false });
  await view.ready;
  host.handlers.submit({
    preventDefault: () => {},
    target: { closest: () => ({ querySelector: () => ({ value: '  lee-bad  ' }) }) },
  });
  await settle();
  await settle();
  assert.equal(JSON.stringify(calls.find(c => c[0] === 'linkListenBrainz')), JSON.stringify(['linkListenBrainz', { token: 'lee-bad' }]));
  assert.ok(host.innerHTML.includes('rejected this token'), host.innerHTML);
  assert.ok(host.innerHTML.includes('role="alert"'), host.innerHTML);
  assert.ok(!host.innerHTML.includes('lee-bad'), host.innerHTML);
});

test("a household with its own listen server offers it by name, and the token goes with the one picked", async () => {
  const { api, win } = load();
  const alone = api.contentHtml(links(), { state: 'ready' });
  assert.ok(!alone.includes('data-sl-lb-server'), 'with only ListenBrainz there is nothing to pick');

  const home = links({ listenBrainz: { server: 'ListenBrainz', servers: ['ListenBrainz', 'koito.lan:4110'] } });
  const host = fakeHost();
  const posts = [];
  const toasts = [];
  const client = {
    call: async () => ({ scrobbleLinks: home }),
    post: async (name, params) => { posts.push([name, { ...params }]); return { scrobbleLink: { account: 'admin' } }; },
  };
  const view = api.mount(fakePane(host), { client, window: win, toast: m => toasts.push(m), requireConnected: false });
  await view.ready;
  assert.ok(host.innerHTML.includes('<option value="ListenBrainz" selected>'), host.innerHTML);
  assert.ok(host.innerHTML.includes('Find your token'), host.innerHTML);

  host.handlers.change({ target: { closest: () => ({ value: 'koito.lan:4110' }) } });
  assert.ok(host.innerHTML.includes('<option value="koito.lan:4110" selected>'), host.innerHTML);
  assert.ok(host.innerHTML.includes('API key from koito.lan:4110'), host.innerHTML);
  assert.ok(!host.innerHTML.includes('Find your token'), host.innerHTML);

  host.handlers.submit({ preventDefault() {}, target: { closest: () => ({ querySelector: () => ({ value: 'key' }) }) } });
  await settle();
  assert.deepEqual(posts, [['linkListenBrainz', { token: 'key', server: 'koito.lan:4110' }]]);
  assert.deepEqual(toasts, ['Linked to koito.lan:4110 as admin.']);
});

test('a link to a server of ones own names it, and says in its words why it stopped', () => {
  const { api } = load();
  const on = extra => api.listenBrainzView(links({ listenBrainz: { linked: true, server: 'koito.lan:4110', ...extra } })).notes.map(note => note.text);
  assert.deepEqual([...on({ valid: true, account: 'admin' })], ['Sending your listens to admin on koito.lan:4110.']);
  const down = 'Could not connect to koito.lan:4110: the connection was refused.';
  assert.deepEqual([...on({ valid: false, detail: down })], [down]);
  const shared = api.listenBrainzView(links({ listenBrainz: { sharedToken: true, server: 'koito.lan:4110' } }));
  assert.ok(shared.notes[0].text.includes('koito.lan:4110 account your admin set'), shared.notes[0].text);
});

test('Link Last.fm opens the tab on the click, sends it to last.fm, and finishes once linked', async () => {
  const tab = { location: { href: 'about:blank' }, closed: false, close() { this.closed = true; } };
  const opened = [];
  const { api, win, listeners } = load({ open: (url, target) => { opened.push([url, target]); return tab; } });
  const host = fakeHost();
  let linked = false;
  const calls = [];
  const client = {
    call: async (name, params) => {
      calls.push([name, params]);
      if (name === 'linkLastFm') return { lastFmLink: { url: 'https://www.last.fm/api/auth/?api_key=k&cb=x', expiresInSeconds: 600 } };
      return { scrobbleLinks: links({ lastFm: { linked, account: linked ? 'lfm-lee' : null } }) };
    },
    post: async () => ({}),
  };
  const toasts = [];
  const timers = manualTimers();
  const view = api.mount(fakePane(host), { client, toast: (m, k) => toasts.push([m, k]), window: win, timers, requireConnected: false });
  await view.ready;
  host.handlers.click(clickOn('[data-sl-lastfm-link]'));
  assert.deepEqual(opened, [['about:blank', '_blank']]);
  await settle();
  assert.equal(JSON.stringify(calls.find(c => c[0] === 'linkLastFm')), JSON.stringify(['linkLastFm', { callbackBase: 'https://music.example' }]));
  assert.equal(tab.location.href, 'https://www.last.fm/api/auth/?api_key=k&cb=x');
  assert.ok(host.innerHTML.includes('Waiting for you to approve Octo'), host.innerHTML);
  assert.ok(listeners.has('message'));

  timers.runNext();
  await settle();
  await settle();
  assert.equal(view.state().ui.waiting, true);

  linked = true;
  listeners.get('message')({ origin: 'https://elsewhere.example', data: { octo: 'lastfm-link', linked: true } });
  await settle();
  assert.equal(view.state().ui.waiting, true);
  listeners.get('message')({ origin: 'https://music.example', data: { octo: 'lastfm-link', linked: true } });
  await settle();
  await settle();
  assert.equal(view.state().ui.waiting, false);
  assert.ok(toasts.some(([m]) => m === 'Linked to Last.fm as lfm-lee.'), JSON.stringify(toasts));
  assert.ok(host.innerHTML.includes('Scrobbling to lfm-lee.'), host.innerHTML);
  assert.ok(!listeners.has('message'));
});

test('a blocked tab still gives the person a way to open last.fm', async () => {
  const { api, win } = load({ open: () => null });
  const host = fakeHost();
  const client = {
    call: async name => (name === 'linkLastFm'
      ? { lastFmLink: { url: 'https://www.last.fm/api/auth/?api_key=k&cb=x', expiresInSeconds: 600 } }
      : { scrobbleLinks: links() }),
    post: async () => ({}),
  };
  const view = api.mount(fakePane(host), { client, window: win, timers: manualTimers(), requireConnected: false });
  await view.ready;
  host.handlers.click(clickOn('[data-sl-lastfm-link]'));
  await settle();
  assert.ok(host.innerHTML.includes('blocked the last.fm tab'), host.innerHTML);
  assert.ok(host.innerHTML.includes('data-sl-lastfm-open'), host.innerHTML);
});

test('an Octo running beside Navidrome says where linking happens instead', async () => {
  const { api, win } = load();
  const host = fakeHost();
  const client = {
    call: async () => {
      const err = new Error('Linking from here needs Octo to run its own music server. Ask your admin to link Last.fm or ListenBrainz for you.');
      err.octoCode = api.CODES.notOcto;
      throw err;
    },
    post: async () => ({}),
  };
  const view = api.mount(fakePane(host), { client, window: win, requireConnected: false });
  await view.ready;
  assert.ok(host.innerHTML.includes('Ask your admin'), host.innerHTML);
  assert.ok(!host.innerHTML.includes('data-sl-retry'), host.innerHTML);
});

// A host whose token field is rebuilt with every paint, as innerHTML does
function liveHost() {
  const handlers = {};
  const doc = { activeElement: null };
  let html = '';
  let field = null;
  const host = {
    isConnected: true,
    ownerDocument: doc,
    paints: 0,
    addEventListener: (name, fn) => { handlers[name] = fn; },
    handlers,
    get innerHTML() { return html; },
    set innerHTML(next) {
      html = next;
      host.paints += 1;
      if (doc.activeElement === field) doc.activeElement = null;
      field = next.includes('data-sl-lb-token')
        ? { value: '', disabled: /data-sl-lb-token[^>]* disabled/.test(next), selectionStart: 0, selectionEnd: 0, focus() { doc.activeElement = this; }, setSelectionRange(a, b) { this.selectionStart = a; this.selectionEnd = b; } }
        : null;
    },
    querySelector: sel => (sel === '[data-sl-lb-token]' ? field : null),
  };
  return host;
}

test('waiting for Last.fm never wipes a half-typed ListenBrainz token or takes the keyboard away', async () => {
  const { api, win } = load({ open: () => ({ location: {}, closed: false }) });
  const host = liveHost();
  let lastSent = null;
  const client = {
    call: async name => (name === 'linkLastFm'
      ? { lastFmLink: { url: 'https://www.last.fm/api/auth/', expiresInSeconds: 600 } }
      : { scrobbleLinks: links({ listenBrainz: { trouble: lastSent } }) }),
    post: async () => ({ scrobbleLink: { account: 'lee' } }),
  };
  const timers = manualTimers();
  const view = api.mount(fakePane(host), { client, window: win, timers });
  await view.ready;
  host.handlers.click(clickOn('[data-sl-lastfm-link]'));
  await settle();
  const typing = host.querySelector('[data-sl-lb-token]');
  Object.assign(typing, { value: 'half-a-tok', selectionStart: 4, selectionEnd: 4 });
  typing.focus();

  const before = host.paints;
  timers.runNext();
  await settle();
  await settle();
  assert.equal(host.paints, before, 'a check that changes nothing leaves the page alone');
  assert.equal(host.ownerDocument.activeElement, typing);

  view.state();
  host.handlers.click(clickOn('[data-sl-lastfm-cancel]'));
  const after = host.querySelector('[data-sl-lb-token]');
  assert.notEqual(after, typing, 'the section was drawn again');
  assert.equal(after.value, 'half-a-tok');
  assert.equal(after.selectionStart, 4);
  assert.equal(host.ownerDocument.activeElement, after);

  host.handlers.submit({ preventDefault() {}, target: { closest: () => ({ querySelector: () => after }) } });
  assert.equal(host.querySelector('[data-sl-lb-token]').value, 'half-a-tok', 'it stays in sight while Octo checks it');
  await settle();
  await settle();
  assert.equal(host.querySelector('[data-sl-lb-token]').value, '', 'a linked token is cleared');
});

test('the owner gets the way to the dashboard wherever linking needs setting up there', () => {
  const { api } = load();
  const adminHref = path => `https://octo.test${path}`;
  const noKey = links({ lastFm: { available: false, message: NO_KEY } });
  const owner = api.contentHtml(noKey, { state: 'ready', owner: true, adminHref });
  assert.ok(owner.includes('href="https://octo.test/admin#lastfm"'), owner);
  const off = links({});
  Object.assign(off, { scrobblingAllowed: false, scrobblingOffMessage: 'Scrobbling is turned off for your account.', dashboardPage: 'users' });
  assert.ok(api.contentHtml(off, { state: 'ready', owner: true, adminHref }).includes('href="https://octo.test/admin#users"'));
  assert.ok(!api.contentHtml(off, { state: 'ready', owner: false, adminHref }).includes('/admin'));
  const listener = api.contentHtml(noKey, { state: 'ready', owner: false, adminHref });
  assert.ok(!listener.includes('/admin'), listener);
  const beside = api.contentHtml(null, { state: 'notOcto', message: 'x', owner: true, adminHref });
  assert.ok(beside.includes('/admin#lastfm') && beside.includes('/admin#listenbrainz'), beside);
});

test('a link that never reached Octo says so, not what the browser calls it', async () => {
  const { api, win } = load({ open: () => null });
  const host = fakeHost();
  const toasts = [];
  const client = {
    call: async name => {
      if (name === 'linkLastFm') throw new TypeError('Failed to fetch');
      return { scrobbleLinks: links() };
    },
    post: async () => { throw new TypeError('Failed to fetch'); },
  };
  const view = api.mount(fakePane(host), { client, window: win, toast: m => toasts.push(m), requireConnected: false });
  await view.ready;
  host.handlers.click(clickOn('[data-sl-lastfm-link]'));
  await settle();
  assert.deepEqual(toasts, [api.WORDS.noAnswer]);
  host.handlers.submit({ preventDefault() {}, target: { closest: () => ({ querySelector: () => ({ value: 'tok' }) }) } });
  await settle();
  assert.equal(view.state().ui.lbError, api.WORDS.noAnswer);
});

test('a linked ListenBrainz shows its status, Unlink and a quiet Replace token; the form opens on request', async () => {
  const { api, win } = load();
  const linked = links({ listenBrainz: { linked: true, valid: true, account: 'lee' } });
  const html = api.contentHtml(linked, { state: 'ready' });
  assert.match(html, /btn-ghost btn-sm" data-sl-lb-replace/);
  assert.ok(html.includes('data-sl-lb-unlink') && !html.includes('data-sl-lb-form') && !html.includes('Find your token'), html);
  assert.match(api.contentHtml(links(), { state: 'ready' }), /btn-primary btn-sm" data-sl-lb-submit/);
  assert.ok(api.contentHtml(links({ listenBrainz: { linked: true, valid: false } }), { state: 'ready' }).includes('data-sl-lb-form'), 'a refused token asks for a new one at once');

  const host = liveHost();
  const client = { call: async () => ({ scrobbleLinks: linked }), post: async () => ({ scrobbleLink: { account: 'lee' } }) };
  const view = api.mount(fakePane(host), { client, window: win });
  await view.ready;
  assert.equal(host.querySelector('[data-sl-lb-token]'), null);
  host.handlers.click(clickOn('[data-sl-lb-replace]'));
  const field = host.querySelector('[data-sl-lb-token]');
  assert.equal(host.ownerDocument.activeElement, field, 'ready to paste');
  assert.ok(host.innerHTML.includes('Find your token'));
  field.value = 'half';
  await view.reload();
  assert.equal(host.querySelector('[data-sl-lb-token]').value, 'half', 'a fresh answer leaves it open');
  host.handlers.click(clickOn('[data-sl-lb-keep]'));
  assert.equal(host.querySelector('[data-sl-lb-token]'), null);
  host.handlers.click(clickOn('[data-sl-lb-replace]'));
  const again = host.querySelector('[data-sl-lb-token]');
  again.value = 'new-token';
  host.handlers.submit({ preventDefault() {}, target: { closest: () => ({ querySelector: () => again }) } });
  await settle();
  await settle();
  assert.equal(host.querySelector('[data-sl-lb-token]'), null, 'it closes once the new token is kept');
});

test('a token typed while the account gets linked elsewhere stays on screen', async () => {
  const { api, win } = load();
  const host = liveHost();
  let answer = links();
  const view = api.mount(fakePane(host), { client: { call: async () => ({ scrobbleLinks: answer }) }, window: win });
  await view.ready;
  host.querySelector('[data-sl-lb-token]').value = 'half';
  answer = links({ listenBrainz: { linked: true, valid: true } });
  await view.reload();
  assert.equal(host.querySelector('[data-sl-lb-token]').value, 'half');
});
