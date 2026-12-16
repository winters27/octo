// What the web player does around Connect's strip (engine.js, connect-ui.js, app.js, index.html,
// player.css): the queue saves it owes and sends on leaving, the saved-queue preload that never
// overwrites a newer local start, the sound unlock inside a strip tap, the strip's words and
// height, and the toasts kept above it:
//   node --test wwwroot/player/tests/connect-strip.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const read = rel => readFileSync(new URL(rel, import.meta.url), 'utf8');
const appSrc = read('../app.js');
const indexHtml = read('../index.html');
const playerCss = read('../player.css');

const sandbox = { window: {}, setTimeout, clearTimeout, setInterval, clearInterval, URLSearchParams, TextEncoder };
vm.createContext(sandbox);
vm.runInContext('globalThis.__clock = 0; const realNow = Date.now; Date.now = () => (globalThis.__clock || realNow());', sandbox);
for (const file of ['../prefs.js', '../dsp.js', '../subsonic.js', '../radio_mix.js', '../engine.js', '../connect.js', '../connect-ui.js']) {
  vm.runInContext(read(file), sandbox);
}
const Eng = sandbox.window.OctoPlayerEngine;
const C = sandbox.window.OctoConnect;
const U = sandbox.window.OctoConnectUi;
const setClock = ms => vm.runInContext(`globalThis.__clock = ${ms};`, sandbox);

async function flush() {
  for (let i = 0; i < 10; i += 1) await new Promise(resolve => setImmediate(resolve));
}

function fakeAudio() {
  const listeners = new Map();
  const el = {
    src: '',
    paused: true,
    currentTime: 0,
    duration: 200,
    volume: 1,
    muted: false,
    plays: 0,
    addEventListener(type, fn) {
      if (!listeners.has(type)) listeners.set(type, []);
      listeners.get(type).push(fn);
    },
    removeEventListener() {},
    emit(type) { for (const fn of listeners.get(type) || []) fn(); },
    removeAttribute(name) { if (name === 'src') this.src = ''; },
    load() {},
    play() {
      this.plays += 1;
      this.paused = false;
      return Promise.resolve();
    },
    pause() { this.paused = true; },
  };
  return el;
}

function savingClient({ save = null, saved = null } = {}) {
  const saves = [];
  const reads = [];
  const client = {
    saves,
    reads,
    isSignedIn: () => true,
    getQuality: () => ({ key: 'original', shortLabel: 'Original' }),
    streamUrl: id => `/rest/stream?id=${id}`,
    coverArtUrl: id => `/rest/getCoverArt?id=${id}`,
    scrobble: () => Promise.resolve(),
    savePlayQueueByIndex: (ids, index, positionMs, opts = {}) => {
      saves.push({ ids: Array.from(ids), index, positionMs, keepalive: Boolean(opts.keepalive) });
      return save ? save(saves.length) : Promise.resolve(null);
    },
    getPlayQueueByIndex: () => {
      reads.push(1);
      return Promise.resolve(typeof saved === 'function' ? saved() : saved);
    },
  };
  return client;
}

const tracks = ids => ids.map(id => ({ id, title: `Song ${id}`, duration: 200 }));

test('leaving saves the queue only when this browser played or changed it since its last save', async () => {
  const client = savingClient({ saved: { entry: tracks(['a', 'b']), currentIndex: 1, position: 5000, changed: '2026-12-16T18:00:00.000Z' } });
  const eng = Eng.createEngine({ audio: fakeAudio(), client });
  await eng.restoreSavedQueue();
  assert.equal(eng.owesSave(), false, 'the preloaded queue is not owed');
  await eng.flushOwedSave();
  assert.equal(client.saves.length, 0);
  eng.playTracks(tracks(['c', 'd']), 0);
  assert.equal(eng.owesSave(), true);
  await eng.flushOwedSave();
  assert.equal(client.saves.length, 1);
  assert.equal(client.saves[0].keepalive, true);
  assert.deepEqual(client.saves[0].ids, ['c', 'd']);
  await eng.flushOwedSave();
  assert.equal(client.saves.length, 1, 'nothing owed after the save');
});

test('a failed save is retried, but never over a newer queue saved by another device', async () => {
  let fail = false;
  let serverChanged = '2026-12-16T18:00:00.000Z';
  const client = savingClient({
    save: () => (fail ? Promise.reject(new Error('offline')) : Promise.resolve('2026-12-16T18:00:00.000Z')),
    saved: () => ({ entry: tracks(['z']), currentIndex: 0, changed: serverChanged }),
  });
  const eng = Eng.createEngine({ audio: fakeAudio(), client });
  eng.playTracks(tracks(['a']), 0);
  await eng.saveQueueNow();
  eng.playTracks(tracks(['b']), 0);
  fail = true;
  assert.equal(await eng.saveQueueNow(), false);
  fail = false;
  assert.equal(await eng.retryOwedSave(), 'sent', 'the retry goes out while the server has nothing newer');
  assert.equal(client.saves.length, 3);

  eng.playTracks(tracks(['c']), 0);
  fail = true;
  await eng.saveQueueNow();
  fail = false;
  serverChanged = '2026-12-16T18:05:00.000Z';
  assert.equal(await eng.retryOwedSave(), 'skip');
  assert.equal(client.saves.length, 4);
  assert.equal(eng.owesSave(), false);
});

test('a failed save is dropped after an hour', async () => {
  setClock(1800000000000);
  let fail = true;
  const client = savingClient({
    save: () => (fail ? Promise.reject(new Error('offline')) : Promise.resolve(null)),
    saved: () => null,
  });
  const eng = Eng.createEngine({ audio: fakeAudio(), client });
  eng.playTracks(tracks(['a']), 0);
  await eng.saveQueueNow();
  setClock(1800000000000 + 30 * 60 * 1000);
  fail = false;
  assert.equal(await eng.retryOwedSave(), 'sent', 'within the hour the retry goes out');

  fail = true;
  eng.playTracks(tracks(['b']), 0);
  await eng.saveQueueNow();
  const sent = client.saves.length;
  setClock(1800000000000 + 30 * 60 * 1000 + 61 * 60 * 1000);
  fail = false;
  assert.equal(await eng.retryOwedSave(), 'drop');
  assert.equal(client.saves.length, sent);
  setClock(0);
});

test('a save on a server without octoChanged needs no fetch of the queue after it', async () => {
  const client = savingClient({ save: () => Promise.resolve(null) });
  const eng = Eng.createEngine({ audio: fakeAudio(), client });
  eng.playTracks(tracks(['a']), 0);
  assert.equal(await eng.saveQueueNow(), true);
  assert.equal(client.reads.length, 0);
});

test('the saved-queue preload gives way to anything loaded here while it was being fetched', async () => {
  let release;
  const gate = new Promise(resolve => { release = resolve; });
  const client = savingClient();
  client.getPlayQueueByIndex = () => gate;
  const eng = Eng.createEngine({ audio: fakeAudio(), client });
  const restoring = eng.restoreSavedQueue();
  eng.playTracks(tracks(['mine']), 0);
  release({ entry: tracks(['old1', 'old2']), currentIndex: 1, position: 9000 });
  await restoring;
  assert.equal(eng.getSnapshot().track.id, 'mine');
});

function chromiumAudio() {
  const listeners = new Map();
  const queued = new Set();
  let srcAttr = null;
  const el = {
    paused: true,
    currentTime: 0,
    duration: 200,
    volume: 1,
    muted: false,
    plays: 0,
    error: null,
    get src() {
      if (srcAttr === null) return '';
      return srcAttr === '' ? 'http://localhost/player/' : srcAttr;
    },
    set src(value) { srcAttr = String(value); },
    hasAttribute: name => name === 'src' && srcAttr !== null,
    removeAttribute(name) { if (name === 'src') srcAttr = null; },
    addEventListener(type, fn) {
      if (!listeners.has(type)) listeners.set(type, []);
      listeners.get(type).push(fn);
    },
    removeEventListener() {},
    emit(type) { for (const fn of listeners.get(type) || []) fn(); },
    queue(type) {
      const task = { type };
      queued.add(task);
      setImmediate(() => {
        if (queued.delete(task)) el.emit(type);
      });
    },
    load() {
      queued.clear();
      el.error = null;
      if (srcAttr === '') {
        el.error = { code: 4 };
        el.queue('error');
      }
    },
    play() {
      el.plays += 1;
      if (el.paused) {
        el.paused = false;
        el.queue('play');
      }
      return Promise.resolve();
    },
    pause() {
      if (el.paused) return;
      el.paused = true;
      el.queue('pause');
    },
  };
  return el;
}

test('a strip tap unlocks sound on every idle element without telling anyone it played', async () => {
  const deckA = chromiumAudio();
  const deckB = chromiumAudio();
  const radio = chromiumAudio();
  const changes = [];
  const eng = Eng.createEngine({ audio: deckA, audioB: deckB, radioAudio: radio, client: savingClient(), onChange: snap => changes.push(snap.playing) });
  eng.unlockAudio();
  await flush();
  assert.equal(deckA.plays, 1);
  assert.equal(deckB.plays, 1);
  assert.equal(radio.plays, 1);
  assert.equal(deckA.hasAttribute('src'), false);
  assert.equal(changes.includes(true), false);
  eng.playTracks(tracks(['a']), 0);
  await flush();
  assert.equal(eng.getSnapshot().playing, true, 'a real play after the unlock still counts');
});

test('a strip tap with the saved queue preloaded never plays the preloaded song', async () => {
  const deckA = chromiumAudio();
  const deckB = chromiumAudio();
  const radio = chromiumAudio();
  const client = savingClient({ saved: { entry: tracks(['old1', 'old2']), currentIndex: 1, position: 9000 } });
  const eng = Eng.createEngine({ audio: deckA, audioB: deckB, radioAudio: radio, client });
  await eng.restoreSavedQueue();
  assert.equal(eng.getSnapshot().track.id, 'old2');
  eng.unlockAudio();
  await flush();
  assert.equal(eng.getSnapshot().playing, false);
  assert.equal(deckA.hasAttribute('src'), false);
  assert.equal(deckA.plays, 1, 'only the silent unlock played');
});

test('a strip Resume started while the saved-queue preload is still fetching keeps the moved queue playing', async () => {
  let release;
  const gate = new Promise(resolve => { release = resolve; });
  const client = savingClient();
  client.getPlayQueueByIndex = () => gate;
  const deckA = chromiumAudio();
  const deckB = chromiumAudio();
  const radio = chromiumAudio();
  const idle = { setTimeout: () => 0, clearTimeout() {}, setInterval: () => 0, clearInterval() {} };
  let bridge = null;
  const eng = Eng.createEngine({ audio: deckA, audioB: deckB, radioAudio: radio, client, onChange: snap => bridge?.changed(snap) });
  bridge = C.createBridge({
    connect: { isOnline: () => true, publish: () => Promise.resolve({ ok: true }), serverNow: () => null },
    engine: eng,
    client,
    identity: { name: 'Me' },
    settings: { enabled: () => true, pauseWhenElsewhere: () => true },
    timers: idle,
  });
  const restoring = eng.restoreSavedQueue();
  eng.unlockAudio();
  bridge.startLocal({ type: 'loadTransfer', queueTrackIds: ['moved'], queueTracks: [{ index: 0, trackId: 'moved', title: 'Moved', duration: 200 }], startIndex: 0, positionMs: 95000, play: true, positionAtServerMs: null });
  await flush();
  assert.equal(eng.getSnapshot().playing, true);
  release({ entry: tracks(['old1', 'old2']), currentIndex: 1, position: 9000 });
  await restoring;
  await flush();
  const snap = eng.getSnapshot();
  assert.equal(snap.track?.id, 'moved');
  assert.deepEqual(snap.queue.map(t => t.id), ['moved']);
  assert.equal(snap.playing, true);
  assert.equal(bridge.starting(), true, 'the start is still waiting for sound, not stopped');
  await eng.restoreSavedQueue();
  assert.equal(eng.getSnapshot().track?.id, 'moved', 'a preload that begins after the start leaves it too');
});

test('the engine empties an element\'s src only inside detachElement', () => {
  const engineSrc = read('../engine.js').replace(/\r\n/g, '\n');
  const start = engineSrc.indexOf('function detachElement(el) {');
  assert.ok(start > 0);
  const end = engineSrc.indexOf('\n    }\n', start);
  assert.ok(end > start);
  const outside = engineSrc.slice(0, start) + engineSrc.slice(end);
  assert.equal((outside.match(/\.src = ''/g) || []).length, 0, 'an empty src resolves to the page and fires an error that reloads the queued song');
});

test('after a strip tap, a song promoted onto the second deck that pauses reads paused', async () => {
  const deckA = chromiumAudio();
  const deckB = chromiumAudio();
  const radio = chromiumAudio();
  const eng = Eng.createEngine({ audio: deckA, audioB: deckB, radioAudio: radio, client: savingClient() });
  eng.unlockAudio();
  await flush();
  eng.playTracks(tracks(['a', 'b']), 0);
  await flush();
  assert.equal(eng.getSnapshot().playing, true);
  deckA.currentTime = 199.98;
  deckA.emit('timeupdate');
  await flush();
  assert.equal(eng.getSnapshot().track.id, 'b');
  assert.equal(deckB.paused, false, 'the second deck plays the promoted song');
  eng.pause();
  await flush();
  assert.equal(eng.getSnapshot().playing, false);
});

test('the owed save on leaving uses the queue call the server lists, with no second try', async () => {
  const sent = [];
  const client = {
    isSignedIn: () => true,
    getQuality: () => ({ key: 'original', shortLabel: 'Original' }),
    streamUrl: id => `/rest/stream?id=${id}`,
    scrobble: () => Promise.resolve(),
    savePlayQueueByIndex: (ids, index, positionMs, opts = {}) => {
      sent.push(['byIndex', Boolean(opts.keepalive)]);
      return Promise.reject(new Error('gone'));
    },
    savePlayQueue: (ids, current, positionMs, opts = {}) => {
      sent.push(['byId', Boolean(opts.keepalive)]);
      return Promise.resolve(null);
    },
  };
  let byIndex = false;
  const eng = Eng.createEngine({ audio: fakeAudio(), client, savesByIndex: () => byIndex });
  eng.playTracks(tracks(['a']), 0);
  await eng.flushOwedSave();
  assert.deepEqual(sent, [['byId', true]]);

  sent.length = 0;
  byIndex = true;
  eng.playTracks(tracks(['b']), 0);
  await eng.flushOwedSave();
  assert.deepEqual(sent, [['byIndex', true]], 'nothing else goes out while the page unloads');
  assert.match(appSrc, /savesByIndex: \(\) => \(ui\.extensionsRead \? hasOpenSubsonicExtension\(ui\.extensions, 'indexBasedQueue'\) : null\)/);
});

test('the sound probe reads the deck\'s own clock, past the transcode offset', () => {
  const deck = fakeAudio();
  const eng = Eng.createEngine({ audio: deck, client: savingClient() });
  eng.playTracks(tracks(['a']), 0);
  deck.currentTime = 12.5;
  const probe = eng.soundProbe();
  assert.equal(probe.positionMs, 12500);
  assert.equal(probe.radio, false);
  assert.equal(probe.durationMs, 200000);
});

test('the sound probe says failed once the deck gives up on a song, and a new song starts clean', () => {
  const deck = fakeAudio();
  const eng = Eng.createEngine({ audio: deck, client: savingClient() });
  eng.playTracks(tracks(['a']), 0);
  assert.equal(eng.soundProbe().failed, false);
  deck.emit('error');
  assert.equal(eng.soundProbe().failed, false, 'the first error retries the song');
  deck.emit('error');
  assert.equal(eng.soundProbe().failed, true);
  eng.playTracks(tracks(['b']), 0);
  assert.equal(eng.soundProbe().failed, false);
});

test('a media key Play is a play the person started here', () => {
  const handlers = {};
  const hooks = [];
  const eng = Eng.createEngine({
    audio: fakeAudio(),
    client: savingClient(),
    navigatorObj: { mediaSession: { setActionHandler: (name, fn) => { handlers[name] = fn; } } },
    onPersonPlay: info => hooks.push(info.newList),
  });
  eng.playTracks(tracks(['a']), 0);
  eng.pause();
  handlers.play();
  assert.deepEqual(hooks, [false]);
});

test('leaving the page saves what is owed before Connect signs off, and coming back retries a failed save', () => {
  assert.match(appSrc, /window\.addEventListener\('pagehide', \(\) => \{[\s\S]*?localEngine\.flushOwedSave\(\);\s*remote\.release\(\);\s*connect\.leave\(\);/);
  assert.match(appSrc, /if \(doc\.hidden\) \{[\s\S]*?localEngine\.flushOwedSave\(\);[\s\S]*?localEngine\.retryOwedSave\(\);/);
  assert.match(appSrc, /window\.addEventListener\('online', \(\) => \{[\s\S]*?localEngine\.retryOwedSave\(\);/);
  assert.match(appSrc, /ui\.supportsConnectPlaces = hasExt\('octoConnect', 2\);/);
});

test('the strip\'s age sits outside its live region, and toasts sit above the strips by their measured height', () => {
  assert.match(indexHtml, /<span id="connect-offer-words" role="status"><\/span><span class="connect-offer-age" id="connect-offer-age" hidden><\/span>/);
  assert.doesNotMatch(indexHtml, /id="connect-banner" role="status"/);
  assert.match(playerCss, /body\.has-strip \.toast-host \{[^}]*bottom: calc\(var\(--dock-gap\) \+ var\(--dock-h\) \+ var\(--strip-h, 0px\) \+ 20px\);/);
  assert.match(playerCss, /bottom: calc\(var\(--mobile-tab-h\) \+ var\(--dock-h\) \+ var\(--strip-h, 0px\) \+ 40px \+ env\(safe-area-inset-bottom\)\);/);
  const offerCss = playerCss.slice(playerCss.indexOf('.connect-offer {'), playerCss.indexOf('.connect-earlier-title'));
  assert.doesNotMatch(offerCss, /#[0-9a-f]{3,8}\b/i, 'the strip uses the player\'s tokens');
});

function fakeElement(id, height = 0, focus = () => {}) {
  let html = '';
  let first = null;
  const el = {
    id,
    hidden: true,
    textContent: '',
    dataset: {},
    attrs: {},
    classList: { toggle() {} },
    getBoundingClientRect: () => ({ height }),
    setAttribute(name, value) { this.attrs[name] = value; },
    addEventListener() {},
    get innerHTML() { return html; },
    set innerHTML(value) {
      html = String(value);
      const act = html.match(/data-offer-act="(\w+)"/);
      first = act ? { parent: el, dataset: { offerAct: act[1] }, focus() { focus(this); } } : null;
    },
    querySelector: () => first,
    contains: node => node === el || node?.parent === el,
    focus() { focus(el); },
  };
  return el;
}

function stripHarness(offer, notice = null, { stripVisible = () => true } = {}) {
  const els = new Map();
  const props = {};
  const classes = new Set();
  const doc = {
    hidden: false,
    activeElement: null,
    body: {
      style: { setProperty: (k, v) => { props[k] = v; } },
      classList: { toggle: (name, on) => (on ? classes.add(name) : classes.delete(name)) },
    },
    getElementById: id => els.get(id) || null,
    addEventListener() {},
  };
  const focus = node => { doc.activeElement = node; };
  for (const [id, h] of [['connect-banner', 64], ['connect-autoplay', 44], ['connect-banner-control', 0], ['connect-offer', 0],
    ['connect-offer-words', 0], ['connect-offer-age', 0], ['connect-offer-sub', 0], ['connect-offer-notice', 0],
    ['connect-offer-lead', 0], ['connect-offer-actions', 0], ['connect-offer-close', 0], ['dock-devices-btn', 0],
    ['connect-autoplay-label', 0], ['connect-autoplay-play', 0], ['connect-autoplay-pause', 0]]) {
    els.set(id, fakeElement(id, h, focus));
  }
  const view = { selfDeviceId: 'me', selfBaseDeviceId: 'x_me', activeDeviceId: 'pc', devices: [{ deviceId: 'me' }, { deviceId: 'pc', name: 'Home PC', playing: true }], places: [] };
  const lost = [];
  const toasts = [];
  const timeouts = [];
  let target = null;
  const offers = {
    offer: () => offer,
    notice: () => notice,
    earlier: () => [],
    input: () => ({ serverNow: 0 }),
    setControlling() {},
    lost: change => lost.push(change),
    movingTo() {},
  };
  const ui = U.createConnectUi({
    doc,
    connect: { getView: () => view, getStatus: () => 'online', getStopReason: () => '', transfer: async () => ({ ok: true }) },
    remote: {
      targetId: () => target,
      device: () => (target ? { deviceId: target, name: 'Home PC', online: true } : null),
      release() { target = null; },
      control(id) { target = id; },
      snapshot: () => null,
    },
    identity: { name: 'Me' },
    getSettings: () => ({ enabled: true }),
    localSnapshot: () => ({ playing: false }),
    supported: () => true,
    signedIn: () => true,
    renderChrome() {},
    toast: (text, kind) => toasts.push([text, kind]),
    esc: s => String(s),
    offers,
    stripVisible,
    timers: {
      setTimeout: (fn, ms) => { timeouts.push({ fn, ms }); return timeouts.length; },
      clearTimeout() {},
      setInterval: () => 0,
      clearInterval() {},
    },
  });
  return {
    ui,
    els,
    props,
    classes,
    doc,
    lost,
    toasts,
    timeouts,
    setOffer(next) { offer = next; },
    control(id) { target = id; },
  };
}

const place = {
  baseDeviceId: 'x_pc',
  deviceId: 'c_pc',
  name: 'Home PC',
  platform: 'windows',
  live: false,
  playing: false,
  session: 1,
  positionMs: 134000,
  current: { trackId: 's1', title: 'Nightcall', artist: 'Kavinsky' },
};

test('the strip says where the music was with its place and age, and its height lifts the toasts', () => {
  const h = stripHarness({ kind: 'last_played', place, ageMs: 2 * 3600000 });
  h.ui.sync();
  assert.equal(h.els.get('connect-banner').hidden, false);
  assert.equal(h.els.get('connect-offer-words').textContent, 'Last played on Home PC');
  assert.equal(h.els.get('connect-offer-age').textContent, '2 hr ago');
  assert.equal(h.els.get('connect-offer-sub').textContent, 'Nightcall · 2:14 in');
  assert.match(h.els.get('connect-offer-actions').innerHTML, /data-offer-act="take"[^>]*>Resume</);
  assert.equal(h.props['--strip-h'], '64px');
  assert.ok(h.classes.has('has-strip'));
  assert.match(h.els.get('dock-devices-btn').attrs['aria-label'], /Playing on Home PC/);
});

test('the strip for a device playing now offers Move here and Control, and a lost device without a place only says so', () => {
  const playing = stripHarness({ kind: 'playing', place: { ...place, live: true, playing: true } });
  playing.ui.sync();
  assert.equal(playing.els.get('connect-offer-words').textContent, 'Playing on Home PC');
  assert.equal(playing.els.get('connect-offer-sub').textContent, 'Nightcall · Kavinsky');
  assert.match(playing.els.get('connect-offer-actions').innerHTML, /Move playback here[\s\S]*Control/);

  const lost = stripHarness({ kind: 'lost', playHere: false, lost: { base: 'x_pc', name: 'Home PC', trackId: null } });
  lost.ui.sync();
  assert.equal(lost.els.get('connect-offer-words').textContent, 'Home PC went offline');
  assert.equal(lost.els.get('connect-offer-actions').hidden, true);

  const none = stripHarness({ kind: 'none' }, { code: 'cant_reach', device: 'Home PC' });
  none.ui.sync();
  assert.equal(none.els.get('connect-offer-notice').textContent, "Can't reach your server. Try again in a moment.");
});

test('the Lost strip keeps its close button at the end of the same row as every other strip state', () => {
  assert.match(indexHtml, /<span class="connect-offer-actions" id="connect-offer-actions" hidden><\/span>\s*<button type="button" class="icon-btn-sm connect-strip-close" id="connect-offer-close"[^>]*>\s*<svg[^>]*><use href="#pi-close"\/><\/svg>\s*<\/button>\s*<\/div>/);
  const states = [
    { kind: 'playing', place: { ...place, live: true, playing: true } },
    { kind: 'last_played', place, ageMs: 60000 },
    { kind: 'lost', playHere: true, lost: { base: 'x_pc', name: 'Living Room PC', trackId: 's1', title: 'Tone 02', positionMs: 29000 } },
  ];
  for (const offer of states) {
    const h = stripHarness(offer);
    h.ui.sync();
    const actions = h.els.get('connect-offer-actions');
    assert.equal(actions.hidden, false, offer.kind);
    assert.doesNotMatch(actions.innerHTML, /dismiss|connect-strip-close/, `${offer.kind}: the close button stays outside the actions`);
    assert.equal(h.els.get('connect-offer-close').hidden, false, offer.kind);
  }
  const lost = stripHarness(states[2]);
  lost.ui.sync();
  assert.match(lost.els.get('connect-offer-actions').innerHTML, />Play here from 0:29</);

  const desktop = playerCss.slice(playerCss.indexOf('.connect-offer {'), playerCss.indexOf('.connect-earlier-title'));
  const rule = selector => desktop.match(new RegExp(`(?:^|\\n)${selector.replace(/[.]/g, '\\.')} \\{([^}]*)\\}`))?.[1] || '';
  assert.match(rule('.connect-offer'), /flex-wrap: nowrap;/);
  assert.match(rule('.connect-offer-text'), /min-width: 0;/);
  for (const line of ['.connect-offer-head', '.connect-offer-sub']) {
    assert.match(rule(line), /white-space: nowrap;/, line);
    assert.match(rule(line), /text-overflow: ellipsis;/, line);
  }
  assert.match(rule('.connect-offer-actions'), /flex-shrink: 0;/);
  assert.doesNotMatch(playerCss, /lost/i, 'no strip rule applies to one state only');
});

test('controlling another device hides the offer strip it was showing', () => {
  const h = stripHarness({ kind: 'playing', place: { ...place, live: true, playing: true } });
  h.ui.sync();
  assert.equal(h.els.get('connect-offer').hidden, false);
  h.control('pc');
  h.ui.sync();
  assert.equal(h.els.get('connect-offer').hidden, true);
  assert.equal(h.els.get('connect-banner-control').hidden, false);
});

test('a lost device and a slow move still speak by toast while the strip is out of sight', async () => {
  const change = { base: 'x_pc', deviceId: 'c_pc', name: 'Home PC', trackId: 's1', title: 'Nightcall', positionMs: 61000 };
  const seen = stripHarness({ kind: 'none' });
  seen.ui.remoteChanged({ lost: true, name: 'Home PC', change });
  assert.equal(seen.lost.length, 1);
  assert.deepEqual(seen.toasts, []);
  await seen.ui.moveHere();
  assert.equal(seen.timeouts.some(t => t.ms === 700), false);

  const hidden = stripHarness({ kind: 'none' }, null, { stripVisible: () => false });
  hidden.ui.remoteChanged({ lost: true, name: 'Home PC', change });
  assert.equal(hidden.lost.length, 1);
  assert.deepEqual(hidden.toasts[0], ['Home PC went offline. Controls are back on this browser.', 'info']);
  await hidden.ui.moveHere();
  const slow = hidden.timeouts.find(t => t.ms === 700);
  assert.ok(slow, 'the slow-move toast is set while the strip is hidden');
  slow.fn();
  assert.equal(hidden.toasts.at(-1)[0], 'Moving playback to this browser…');
  assert.match(appSrc, /stripVisible: \(\) => !isOverlayActive\(\$\('immersive-view'\)\),/);
});

test('an autoplay-blocked local start shows the autoplay banner with Play', () => {
  assert.match(appSrc, /startLocal: async action => \{\s*const result = await connectBridge\.startLocal\(action\);\s*if \(result\?\.errorCode === 'autoplay_blocked'\) connectUi\?\.playBlocked\(action\.fromDeviceName \|\| 'another device'\);/);
  assert.match(indexHtml, /<div class="connect-strip is-ask glaze frosted" id="connect-autoplay" role="alert" hidden>[\s\S]*?id="connect-autoplay-play"/);
  const h = stripHarness({ kind: 'none' });
  h.ui.playBlocked('Home PC');
  assert.equal(h.els.get('connect-autoplay').hidden, false);
  assert.equal(h.els.get('connect-autoplay-label').textContent, 'Music from Home PC is ready here.');
  assert.equal(h.els.get('connect-autoplay-pause').hidden, true);
  assert.equal(h.props['--strip-h'], '44px');
  const offers = U.createOffers({ connect: { getView: () => ({}), cancelSelfMoves() {} }, timers: { setTimeout: () => 0, clearTimeout() {} } });
  offers.startProblem('autoplay_blocked');
  assert.equal(offers.notice(), null, 'the strip adds no second message under the banner');
});

test('a strip tap that re-renders the actions keeps focus on the strip, not the page', () => {
  const h = stripHarness({ kind: 'last_played', place, ageMs: 60000 });
  h.ui.sync();
  const resume = h.els.get('connect-offer-actions').querySelector('[data-offer-act]');
  h.doc.activeElement = resume;
  h.setOffer({ kind: 'moving', name: 'Kitchen' });
  h.ui.sync();
  assert.equal(h.doc.activeElement, h.els.get('connect-offer'), 'with no actions left the strip itself holds focus');
  assert.match(indexHtml, /<div class="connect-offer" id="connect-offer" tabindex="-1" hidden>/);

  h.setOffer({ kind: 'last_played', place, ageMs: 60000 });
  h.ui.sync();
  h.doc.activeElement = h.els.get('connect-offer-actions').querySelector('[data-offer-act]');
  h.setOffer({ kind: 'playing', place: { ...place, live: true, playing: true } });
  h.ui.sync();
  const first = h.els.get('connect-offer-actions').querySelector('[data-offer-act]');
  assert.equal(h.doc.activeElement, first);
  assert.equal(first.dataset.offerAct, 'take');
});
