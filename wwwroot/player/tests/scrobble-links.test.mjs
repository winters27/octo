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
