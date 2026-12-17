// A slow first play in the web player, with the bridge (connect.js) and the strip (connect-ui.js)
// wired as app.js wires them: a start making progress is waited on, the strip shows it as moving
// here with Cancel and its starting words, its own 8 s give-up covers only a take-here nothing
// answered, and a start's result reaches the strip:
//   node --test wwwroot/player/tests/connect-slow-start.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const read = rel => readFileSync(new URL(rel, import.meta.url), 'utf8');
const sandbox = { window: {}, TextEncoder, TextDecoder, URLSearchParams, setTimeout, clearTimeout, setInterval, clearInterval, Promise };
vm.createContext(sandbox);
for (const file of ['../connect.js', '../connect-ui.js']) vm.runInContext(read(file), sandbox);
const C = sandbox.window.OctoConnect;
const U = sandbox.window.OctoConnectUi;

async function flush() {
  for (let i = 0; i < 10; i += 1) await new Promise(resolve => setImmediate(resolve));
}

function fakeClock() {
  let now = 0;
  let seq = 0;
  const jobs = new Map();
  return {
    now: () => now,
    setTimeout(fn, ms) {
      seq += 1;
      jobs.set(seq, { at: now + ms, fn });
      return seq;
    },
    clearTimeout(id) {
      jobs.delete(id);
    },
    setInterval(fn, ms) {
      seq += 1;
      const id = seq;
      const run = () => {
        jobs.set(id, { at: now + ms, fn: () => { fn(); run(); } });
      };
      run();
      return id;
    },
    clearInterval(id) {
      jobs.delete(id);
    },
    async advance(ms) {
      const end = now + ms;
      for (;;) {
        const due = [...jobs.entries()].filter(([, j]) => j.at <= end).sort((a, b) => a[1].at - b[1].at)[0];
        if (!due) break;
        jobs.delete(due[0]);
        now = Math.max(now, due[1].at);
        due[1].fn();
        await flush();
      }
      now = Math.max(now, end);
      await flush();
    },
    jump(ms) {
      now += ms;
    },
  };
}

function fakeEngine() {
  let snap = { queue: [], index: -1, track: null, activeRadio: null, playing: false, loading: false, shuffle: false, repeat: 'off', volume: 0.5, muted: false, currentTime: 0, playbackRate: 1, sleepMode: 'off' };
  const calls = [];
  return {
    calls,
    getSnapshot: () => snap,
    set(next) { snap = { ...snap, ...next }; },
    pause() { calls.push('pause'); snap = { ...snap, playing: false }; },
    togglePlay() { calls.push('togglePlay'); snap = { ...snap, playing: !snap.playing }; },
    playRadio() { calls.push('playRadio'); },
    seek() { calls.push('seek'); },
    adoptQueue(tracks) { calls.push('adoptQueue'); snap = { ...snap, queue: tracks, index: 0, track: tracks[0] }; },
    updateTrackMetadata() {},
    setSleepTimer() {},
    setSleepTimerUntil() {},
    dropQueue() { calls.push('dropQueue'); snap = { ...snap, playing: false, loading: false, queue: [], index: -1, track: null }; },
  };
}

function fakeElement(id) {
  const listeners = {};
  let html = '';
  return {
    id,
    hidden: true,
    textContent: '',
    dataset: {},
    attrs: {},
    listeners,
    classList: { toggle() {} },
    getBoundingClientRect: () => ({ height: 0 }),
    setAttribute(name, value) { this.attrs[name] = value; },
    addEventListener(type, fn) { listeners[type] = fn; },
    get innerHTML() { return html; },
    set innerHTML(value) { html = String(value); },
    querySelector: () => null,
    contains: () => false,
    focus() {},
  };
}

const pc = (extra = {}) => ({
  baseDeviceId: 'x_pc',
  deviceId: 'c_pc',
  name: 'Home PC',
  platform: 'windows',
  live: true,
  playing: true,
  session: 1,
  playedAtServerMs: 0,
  positionMs: 134000,
  positionAtServerMs: 0,
  current: { trackId: 's1', title: 'Nightcall', artist: 'Kavinsky' },
  queueCount: 3,
  ...extra,
});

const plan = (extra = {}) => ({
  type: 'loadTransfer',
  queueTrackIds: ['s1', 's2'],
  queueTracks: [{ index: 0, trackId: 's1', title: 'Nightcall' }],
  startIndex: 0,
  positionMs: 0,
  positionAtServerMs: null,
  play: true,
  ...extra,
});

const arriving = (fromDeviceId, extra = {}) => ({
  commandId: 'm1',
  fromDeviceId,
  serverNowMs: 1000,
  action: plan({ expiresAtServerMs: 9500, giveUpAtServerMs: 31300, ...extra }),
});

function rig({ resolveStation = null } = {}) {
  const clock = fakeClock();
  const engine = fakeEngine();
  const takes = [];
  const transfers = [];
  const toasts = [];
  const pings = [];
  let cancels = 0;
  let view = {
    selfDeviceId: 'c_me',
    selfBaseDeviceId: 'x_me',
    serverNowMs: 0,
    activeDeviceId: 'c_pc',
    devices: [{ deviceId: 'c_me', name: 'Me' }, { deviceId: 'c_pc', name: 'Home PC', playing: true, online: true }, { deviceId: 'c_tv', name: 'Kitchen', online: true }],
    places: null,
  };
  const connect = {
    isOnline: () => true,
    publish: () => Promise.resolve({ ok: true }),
    progress: commandId => {
      pings.push({ at: clock.now(), commandId });
      return Promise.resolve({ ok: true });
    },
    serverNow: () => null,
    getStatus: () => 'online',
    getStopReason: () => '',
    getView: () => view,
    drops: () => 0,
    reconnect() {},
    waitOnline: async () => true,
    takeHere: (base, trackId) => new Promise(resolve => takes.push({ base, trackId, resolve })),
    transfer: (toId, opts) => new Promise(resolve => transfers.push({ toId, opts, resolve })),
    cancelSelfMoves: () => { cancels += 1; },
  };
  let offers = null;
  let ui = null;
  const bridge = C.createBridge({
    connect,
    engine,
    client: { getSong: async id => ({ id, title: `Song ${id}`, duration: 100 }) },
    identity: { name: 'Me' },
    settings: { enabled: () => true, pauseWhenElsewhere: () => true },
    resolveStation,
    timers: clock,
    now: clock.now,
    onSound: () => offers.soundStarted(),
    onStartBegan: (commandId, fromDeviceId) => offers.startBegan(commandId, fromDeviceId),
    onStartEnded: result => offers.startEnded(result),
  });
  offers = U.createOffers({
    connect,
    now: clock.now,
    timers: clock,
    capabilities: () => bridge.capabilities(),
    startLocal: action => bridge.startLocal(action),
    abandonStart: () => bridge.abandonStart(),
    cancelStart: () => bridge.cancelStart(),
    onChange: () => ui?.sync(),
  });
  const els = new Map();
  for (const id of ['connect-banner', 'connect-banner-control', 'connect-offer', 'connect-offer-words', 'connect-offer-age', 'connect-offer-sub',
    'connect-offer-notice', 'connect-offer-lead', 'connect-offer-actions', 'connect-offer-close', 'dock-devices-btn']) {
    els.set(id, fakeElement(id));
  }
  const doc = {
    hidden: false,
    activeElement: null,
    body: { style: { setProperty() {} }, classList: { toggle() {} } },
    getElementById: id => els.get(id) || null,
    addEventListener() {},
  };
  ui = U.createConnectUi({
    doc,
    connect,
    remote: { targetId: () => null, device: () => null, release() {}, control() {}, snapshot: () => null },
    identity: { name: 'Me' },
    getSettings: () => ({ enabled: true }),
    localSnapshot: () => engine.getSnapshot(),
    supported: () => true,
    signedIn: () => true,
    renderChrome() {},
    toast: (text, kind) => toasts.push([text, kind]),
    esc: s => String(s),
    offers,
    timers: clock,
    now: clock.now,
  });
  ui.bind();
  offers.setConnect(true, true);
  return {
    clock,
    engine,
    bridge,
    offers,
    ui,
    takes,
    transfers,
    toasts,
    pings,
    doc,
    el: id => els.get(id),
    cancels: () => cancels,
    words: () => els.get('connect-offer-words').textContent,
    notice: () => els.get('connect-offer-notice').textContent,
    actions: () => els.get('connect-offer-actions').innerHTML,
    pill: () => els.get('dock-devices-btn').attrs.title,
    click(act) {
      els.get('connect-offer').listeners.click({ target: { closest: () => ({ dataset: { offerAct: act } }) }, preventDefault() {} });
    },
    online(places) {
      view = { ...view, serverNowMs: clock.now(), places };
      offers.viewed(view);
    },
    async sound() {
      let at = 0;
      for (let t = 0; t < 300; t += 50) {
        at += 0.05;
        engine.set({ playing: true, loading: false, currentTime: at });
        await clock.advance(50);
      }
    },
  };
}

test('aMoveArrivingHereShowsStartingAndOffersNoMoveHere: a start sent here by another device shows as moving here, counts as playing here, and offers no Move here', async () => {
  const r = rig();
  r.online([pc()]);
  assert.match(r.actions(), /Move playback here/);
  const answer = r.bridge.apply(arriving('c_pc'));
  await flush();
  r.engine.set({ loading: true });
  await r.clock.advance(1000);
  assert.equal(r.offers.offer().kind, 'moving');
  assert.equal(r.offers.offer().name, null);
  assert.equal(r.offers.input().selfPlaying, true);
  assert.equal(r.words(), 'Moving playback here...');
  assert.doesNotMatch(r.actions(), /Move playback here|data-offer-act="take"/);
  assert.match(r.actions(), /data-offer-act="cancel"[^>]*>Cancel</);
  const self = U.rowChoice({ deviceId: 'c_me' }, { selfId: 'c_me', activeId: 'c_pc', selfPlaying: false, targetId: null, startingHere: r.offers.startingHere() });
  assert.equal(self.primary, 'none', 'the Devices list offers no Move here while a start is in flight here');
  await r.sound();
  assert.equal((await answer).ok, true);
  assert.notEqual(r.offers.offer().kind, 'moving');
  assert.equal(r.offers.startingHere(), false);
});

test('startingWordsShowAfter3s: moving here and moving to another device say they are still starting from three seconds', async () => {
  const r = rig();
  r.online([pc()]);
  r.bridge.apply(arriving('c_pc'));
  await flush();
  r.engine.set({ loading: true });
  await r.clock.advance(2999);
  assert.equal(r.words(), 'Moving playback here...');
  await r.clock.advance(1);
  assert.equal(r.words(), 'Still starting here...');

  const away = rig();
  away.online([pc({ playing: false })]);
  const moved = away.ui.move('c_tv', 'c_me');
  await flush();
  assert.equal(away.words(), 'Moving playback to Kitchen...');
  assert.equal(away.pill(), 'Moving playback to Kitchen...');
  await away.clock.advance(3000);
  assert.equal(away.words(), 'Still starting on Kitchen...');
  assert.equal(away.pill(), 'Still starting on Kitchen...');
  away.transfers[0].resolve({ ok: true });
  await moved;
});

test('a controller shows no failure words when its move was superseded or the music changed, and still explains other failures', async () => {
  const r = rig();
  r.online([pc({ playing: false })]);
  for (const errorCode of ['superseded', 'changed']) {
    const moved = r.ui.move('c_tv', 'c_me');
    await flush();
    r.transfers.at(-1).resolve({ ok: false, errorCode });
    await moved;
  }
  assert.deepEqual(r.toasts, []);
  const moved = r.ui.move('c_tv', 'c_me');
  await flush();
  r.transfers.at(-1).resolve({ ok: false, errorCode: 'target_unresponsive' });
  await moved;
  assert.deepEqual(r.toasts.map(t => t[0]), ["Kitchen didn't respond. It may be asleep or offline."]);
});

test('stripGiveUpCancelledOnceALocalStartBegins: a take-here answered as a plan keeps waiting past eight seconds while it loads, then plays', async () => {
  const r = rig();
  r.online([pc({ live: false, playing: false, deviceId: null })]);
  const tapped = r.offers.tap();
  await flush();
  r.takes[0].resolve({ ok: true, mode: 'local', action: plan() });
  await flush();
  r.engine.set({ loading: true });
  await r.clock.advance(9000);
  assert.equal(r.offers.offer().kind, 'moving');
  assert.equal(r.offers.notice(), null);
  assert.equal(r.engine.calls.includes('dropQueue'), false);
  await r.sound();
  assert.equal(await tapped, true);
  assert.notEqual(r.offers.offer().kind, 'moving');
  assert.equal(r.offers.notice(), null);
});

test('aCappedMoveHereSaysThisDeviceTookTooLong: a plan started here gives up at thirty seconds and says this device took too long', async () => {
  const r = rig();
  r.online([pc({ live: false, playing: false, deviceId: null })]);
  const tapped = r.offers.tap();
  await flush();
  r.takes[0].resolve({ ok: true, mode: 'local', action: plan() });
  await flush();
  r.engine.set({ loading: true });
  await r.clock.advance(9000);
  assert.equal(r.offers.offer().kind, 'moving', 'eight seconds is not the end of a start that has begun');
  await r.clock.advance(21000);
  assert.equal(await tapped, false);
  assert.equal(r.engine.calls.includes('dropQueue'), true);
  assert.equal(r.offers.notice().code, 'target_slow');
  assert.equal(r.notice(), 'This device took too long to start, so the music stayed where it was.');
});

test('aCappedMoveHereSaysThisDeviceTookTooLong: a move here answered target_slow stops this device\'s start and says this device took too long', async () => {
  const r = rig();
  r.online([pc()]);
  const tapped = r.offers.tap();
  await flush();
  const answer = r.bridge.apply(arriving('c_me'));
  await flush();
  r.engine.set({ loading: true });
  await r.clock.advance(9000);
  assert.equal(r.offers.offer().kind, 'moving', 'eight seconds is not the end of a start that has begun');
  assert.equal(r.engine.calls.includes('dropQueue'), false);
  r.takes[0].resolve({ ok: false, errorCode: 'target_slow' });
  assert.equal(await tapped, false);
  assert.equal(r.engine.calls.includes('dropQueue'), true, 'a take-here failure reply stops the start it began');
  assert.equal((await answer).ok, false);
  assert.equal(r.notice(), 'This device took too long to start, so the music stayed where it was.');
  assert.doesNotMatch(r.notice(), /Home PC/);
});

test('a take-here answered superseded says nothing', async () => {
  const r = rig();
  r.online([pc()]);
  const tapped = r.offers.tap();
  await flush();
  r.takes[0].resolve({ ok: false, errorCode: 'superseded' });
  assert.equal(await tapped, false);
  assert.equal(r.offers.notice(), null);
  assert.equal(r.notice(), '');
});

test('cancelStopsTheStartQuietly: Cancel on a take-here that is loading stops it, says nothing and leaves the music where it was', async () => {
  const r = rig();
  r.online([pc({ live: false, playing: false, deviceId: null })]);
  const tapped = r.offers.tap();
  await flush();
  r.takes[0].resolve({ ok: true, mode: 'local', action: plan() });
  await flush();
  r.engine.set({ loading: true });
  await r.clock.advance(5000);
  assert.match(r.actions(), /data-offer-act="cancel"[^>]*>Cancel</);
  const before = r.cancels();
  r.click('cancel');
  await flush();
  assert.equal(await tapped, false);
  assert.equal(r.engine.calls.includes('dropQueue'), true);
  assert.equal(r.bridge.starting(), false);
  assert.ok(r.cancels() > before, 'a late move this strip asked for is refused');
  assert.equal(r.offers.notice(), null);
  assert.equal(r.notice(), '');
  assert.equal(r.offers.offer().kind, 'last_played');
});

test('cancelOnAControllerDrivenMoveStopsItQuietly: Cancel on a start another device sent here stops it and answers superseded', async () => {
  const r = rig();
  r.online([pc()]);
  const answer = r.bridge.apply(arriving('c_pc'));
  await flush();
  r.engine.set({ loading: true });
  await r.clock.advance(4000);
  assert.match(r.actions(), /data-offer-act="cancel"/);
  r.click('cancel');
  await flush();
  assert.equal((await answer).errorCode, 'superseded');
  assert.equal(r.engine.calls.includes('dropQueue'), true);
  assert.equal(r.offers.notice(), null);
  assert.equal(r.offers.offer().kind, 'playing');
});

test('aControllersMoveThatGivesUpSaysTheTargetTookTooLong: a move to another device answered target_slow names that device', async () => {
  const r = rig();
  r.online([pc({ playing: false })]);
  const moved = r.ui.move('c_tv', 'c_me');
  await flush();
  r.transfers.at(-1).resolve({ ok: false, errorCode: 'target_slow' });
  await moved;
  assert.deepEqual(r.toasts.map(t => t[0]), ['Kitchen took too long to start, so the music stayed where it was.']);
});

test('aDevicesMoveHereThatGivesUpSaysThisDeviceTookTooLong: a move to this browser answered target_slow says this device took too long', async () => {
  const r = rig();
  r.online([pc()]);
  const moved = r.ui.move('c_me', 'c_pc');
  await flush();
  r.transfers.at(-1).resolve({ ok: false, errorCode: 'target_slow' });
  await moved;
  assert.deepEqual(r.toasts.map(t => t[0]), ['This device took too long to start, so the music stayed where it was.']);
});

test('notPlayableShowsThePlayersMessage: a start the player could not play shows the player\'s own words, and generic words when it has none', async () => {
  const local = rig();
  local.online([pc({ live: false, playing: false, deviceId: null })]);
  const tapped = local.offers.tap();
  await flush();
  local.takes[0].resolve({ ok: true, mode: 'local', action: plan() });
  await flush();
  await local.clock.advance(2500);
  assert.equal(await tapped, false);
  assert.equal(local.offers.notice().code, 'not_playable');
  assert.equal(local.notice(), "This browser couldn't play that.");

  const told = rig();
  told.online([pc()]);
  const asked = told.offers.tap();
  await flush();
  told.takes[0].resolve({ ok: false, errorCode: 'not_playable', message: 'That song is not available right now.' });
  assert.equal(await asked, false);
  assert.equal(told.notice(), 'That song is not available right now.');

  const bare = rig();
  bare.online([pc()]);
  const plain = bare.offers.tap();
  await flush();
  bare.takes[0].resolve({ ok: false, errorCode: 'not_playable' });
  assert.equal(await plain, false);
  assert.match(bare.notice(), /^Playback couldn't move to this /);
});

test('aPersonsPauseDuringASlowStartCancelsQuietly: pausing while a start is still loading here stops it as superseded with no words', async () => {
  for (const press of ['pause', 'togglePlay']) {
    const r = rig();
    r.online([pc()]);
    const routed = C.routeEngine(r.engine, { targetId: () => null, actions: {} }, {
      onPersonPlay: opts => r.bridge.personPlayed(opts),
      onPersonPause: () => r.bridge.personPaused?.(),
    });
    let answer = null;
    r.bridge.apply(arriving('c_pc')).then(a => { answer = a; });
    await flush();
    r.engine.set({ playing: true, loading: true });
    await r.clock.advance(4000);
    routed[press]();
    r.engine.set({ playing: false, loading: false });
    await r.clock.advance(3000);
    assert.equal(answer?.errorCode, 'superseded', `${press} during a slow start is a Cancel`);
    assert.equal(r.bridge.starting(), false);
    assert.equal(r.offers.notice(), null);
    assert.equal(r.notice(), '');
  }

  const idle = rig();
  const routed = C.routeEngine(idle.engine, { targetId: () => null, actions: {} }, { onPersonPause: () => idle.bridge.personPaused?.() });
  idle.engine.set({ playing: true });
  routed.pause();
  assert.equal(idle.engine.calls.includes('dropQueue'), false, 'a pause with no start in flight only pauses');
});

test('aLateSoundAfterExpiryIsPausedByTheBackstop: the hub expiring a move that already sounded here pauses it; another command id pauses nothing', async () => {
  const r = rig();
  r.online([pc()]);
  const answer = r.bridge.apply(arriving('c_pc'));
  await flush();
  await r.sound();
  assert.equal((await answer).ok, true);
  const expired = (commandId, moveId) => r.bridge.apply({ commandId, action: { type: 'pauseSystem', reason: 'transfer_expired', commandId: moveId } });
  await expired('h1', 'm9');
  assert.equal(r.engine.getSnapshot().playing, true, 'an expiry for another move pauses nothing');
  assert.equal(r.engine.calls.includes('pause'), false);
  await expired('h2', 'm1');
  assert.equal(r.engine.getSnapshot().playing, false);
  assert.equal(r.engine.calls.includes('pause'), true);

  const kept = rig();
  kept.online([pc()]);
  const again = kept.bridge.apply(arriving('c_pc'));
  await flush();
  await kept.sound();
  assert.equal((await again).ok, true);
  kept.bridge.personPlayed({ newList: false });
  await kept.bridge.apply({ commandId: 'h3', action: { type: 'pauseSystem', reason: 'transfer_expired', commandId: 'm1' } });
  assert.equal(kept.engine.calls.includes('pause'), false, 'after a person plays, the old move\'s expiry pauses nothing');
});

test('mediaEventsPingWhenTimersAreThrottled: the deck\'s progress and waiting events say still starting when timers are held back, never more than once in two seconds', async () => {
  const r = rig();
  r.online([pc()]);
  const answer = r.bridge.apply(arriving('c_pc'));
  await flush();
  r.engine.set({ loading: true });
  assert.deepEqual(r.pings.map(p => p.at), [0]);
  r.clock.jump(3000);
  r.bridge.mediaProgress?.();
  r.bridge.mediaProgress?.();
  await flush();
  assert.deepEqual(r.pings.map(p => p.at), [0, 3000]);
  r.clock.jump(500);
  r.bridge.mediaProgress?.();
  await r.clock.advance(0);
  assert.deepEqual(r.pings.map(p => p.at), [0, 3000], 'the late timer and the event share the two-second limit');
  await r.clock.advance(2000);
  assert.deepEqual(r.pings.map(p => p.at), [0, 3000, 5500]);
  for (let i = 1; i < r.pings.length; i += 1) assert.ok(r.pings[i].at - r.pings[i - 1].at >= 2000);
  assert.ok(r.pings.every(p => p.commandId === 'm1'));
  await r.sound();
  assert.equal((await answer).ok, true);
  const sent = r.pings.length;
  r.clock.jump(5000);
  r.bridge.mediaProgress?.();
  assert.equal(r.pings.length, sent, 'no progress after sound');
});

test('cancelWhileTheStationLookupIsOutPlaysNothing: Cancel while a moved station is still being looked up answers superseded and never plays it', async () => {
  let release;
  const gate = new Promise(resolve => { release = resolve; });
  const r = rig({ resolveStation: () => gate });
  r.online([pc()]);
  const answer = r.bridge.apply(arriving('c_pc', { radioStationId: 'st1', queueTrackIds: [], queueTracks: [] }));
  await flush();
  await r.clock.advance(1000);
  assert.match(r.actions(), /data-offer-act="cancel"/);
  r.click('cancel');
  await flush();
  assert.equal((await answer).errorCode, 'superseded');
  release({ id: 'st1', name: 'Jazz', streamUrl: 'http://x' });
  await flush();
  await r.clock.advance(5000);
  assert.equal(r.engine.calls.includes('playRadio'), false);
  assert.equal(r.offers.notice(), null);
  assert.equal(r.bridge.starting(), false);
});

test('movingHereStripFocusesALabelledCancel: the moving-here strip moves keyboard focus to a labelled Cancel, the only control it shows, and back to Resume after Cancel', async () => {
  const r = rig();
  r.online([pc({ live: false, playing: false, deviceId: null })]);
  const actions = r.el('connect-offer-actions');
  actions.querySelector = selector => {
    if (selector !== '[data-offer-act]') return null;
    const found = actions.innerHTML.match(/<button type="button"[^>]*data-offer-act="(\w+)"[^>]*>([^<]*)</);
    return found ? { act: found[1], label: found[2], focus() { r.doc.activeElement = this; } } : null;
  };
  actions.contains = el => Boolean(el?.act);
  r.ui.sync();
  actions.querySelector('[data-offer-act]').focus();
  assert.equal(r.doc.activeElement.act, 'take');
  const tapped = r.offers.tap();
  await flush();
  r.takes[0].resolve({ ok: true, mode: 'local', action: plan() });
  await flush();
  r.engine.set({ loading: true });
  await r.clock.advance(1000);
  assert.equal(r.offers.offer().kind, 'moving');
  assert.equal(r.doc.activeElement.act, 'cancel', 'focus follows to Cancel');
  assert.equal(r.doc.activeElement.label, 'Cancel');
  assert.equal((actions.innerHTML.match(/data-offer-act=/g) || []).length, 1, 'Cancel is the only action in the strip');
  assert.equal(actions.hidden, false);
  assert.equal(r.el('connect-offer-close').hidden, true, 'Not now is hidden, so Cancel is the strip\'s only stop');
  r.click('cancel');
  await flush();
  assert.equal(await tapped, false);
  assert.equal(r.doc.activeElement.act, 'take', 'focus returns to Resume');
  assert.equal(r.doc.activeElement.label, 'Resume');
});
