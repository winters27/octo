// Octo Connect in the web player (connect.js), and the device headers subsonic.js sends:
//   node --test octo/wwwroot/player/tests/connect.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const read = rel => readFileSync(new URL(rel, import.meta.url), 'utf8');

function load(files) {
  const sandbox = {
    window: {},
    TextEncoder,
    TextDecoder,
    URLSearchParams,
    AbortController,
    setTimeout,
    clearTimeout,
    setInterval,
    clearInterval,
    Promise,
  };
  vm.createContext(sandbox);
  for (const file of files) vm.runInContext(read(file), sandbox);
  return sandbox.window;
}

const { OctoConnect: C, OctoSubsonic: Sub } = load(['../subsonic.js', '../connect.js']);

function memoryStore(entries = []) {
  const map = new Map(entries);
  return {
    map,
    getItem: k => (map.has(k) ? map.get(k) : null),
    setItem: (k, v) => map.set(k, String(v)),
    removeItem: k => map.delete(k),
  };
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
        now = due[1].at;
        due[1].fn();
        await flush();
      }
      now = end;
      await flush();
    },
    pending: () => jobs.size,
  };
}

async function flush() {
  for (let i = 0; i < 10; i += 1) await new Promise(resolve => setImmediate(resolve));
}

function eventStream() {
  const waiting = [];
  const queued = [];
  let ended = false;
  const encoder = new TextEncoder();
  const reader = {
    read() {
      if (queued.length) return Promise.resolve(queued.shift());
      if (ended) return Promise.resolve({ done: true });
      return new Promise((resolve, reject) => waiting.push({ resolve, reject }));
    },
    cancel() {
      ended = true;
      return Promise.resolve();
    },
  };
  const deliver = item => {
    const next = waiting.shift();
    if (next) next.resolve(item);
    else queued.push(item);
  };
  return {
    response: {
      ok: true,
      status: 200,
      headers: { get: k => (k.toLowerCase() === 'content-type' ? 'text/event-stream' : null) },
      body: { getReader: () => reader },
    },
    send(name, data) {
      deliver({ done: false, value: encoder.encode(`event: ${name}\ndata: ${JSON.stringify(data)}\n\n`) });
    },
    end() {
      ended = true;
      const next = waiting.shift();
      if (next) next.resolve({ done: true });
    },
    fail(signal) {
      signal?.addEventListener?.('abort', () => {
        const next = waiting.shift();
        if (next) next.reject(Object.assign(new Error('aborted'), { name: 'AbortError' }));
      });
    },
  };
}

function okEnvelope(octoConnect = {}) {
  return {
    ok: true,
    status: 200,
    headers: { get: () => 'application/json' },
    json: async () => ({ 'subsonic-response': { status: 'ok', version: '1.16.1', octoConnect } }),
  };
}

function failedEnvelope(code) {
  return {
    ok: true,
    status: 200,
    headers: { get: () => 'application/json' },
    json: async () => ({ 'subsonic-response': { status: 'failed', error: { code, message: 'no' } } }),
  };
}

const identity = C.loadIdentity({
  local: memoryStore([[C.INSTALL_KEY, 'web-installid1'], [C.NAME_KEY, "Sam's laptop"]]),
  session: memoryStore([[C.TAB_KEY, 'tab1']]),
  userAgent: '',
});

const client = { restUrl: endpoint => `/rest/${endpoint}?u=sam&t=x&s=y&f=json` };

function harness({ onCommand = async () => ({ ok: true }), onView = () => {}, onStatus = () => {}, onUnknownTransfer = null, answers = {} } = {}) {
  const clock = fakeClock();
  const streams = [];
  const posts = [];
  const fetchImpl = async (url, init = {}) => {
    const endpoint = url.split('?')[0].split('/').pop();
    if (endpoint === 'octoConnectEvents') {
      const answer = answers.events?.shift?.();
      if (answer) return answer;
      const stream = eventStream();
      stream.fail(init.signal);
      stream.init = init;
      streams.push(stream);
      return stream.response;
    }
    posts.push({ endpoint, body: JSON.parse(init.body || '{}'), init });
    const answer = answers[endpoint];
    return typeof answer === 'function' ? answer(JSON.parse(init.body || '{}')) : okEnvelope(answer || { ok: true });
  };
  const connect = C.createConnect({
    client,
    identity,
    fetchImpl,
    timers: clock,
    monoNow: clock.now,
    random: () => 0.5,
    onView,
    onCommand,
    onStatus,
    onUnknownTransfer,
  });
  return { clock, streams, posts, connect };
}

const plain = value => JSON.parse(JSON.stringify(value));

test('the install id stays, the tab id is per tab, and the name falls back to the browser', () => {
  const local = memoryStore();
  const first = C.loadIdentity({ local, session: memoryStore(), userAgent: 'Mozilla/5.0 (Windows NT 10.0) AppleWebKit Chrome/131.0 Safari/537.36' });
  const again = C.loadIdentity({ local, session: memoryStore(), userAgent: '' });
  assert.match(first.installId, /^web-[0-9a-f]{24}$/);
  assert.equal(again.installId, first.installId);
  assert.notEqual(again.tabId, first.tabId);
  assert.equal(first.name, 'Chrome on Windows');
  assert.equal(first.setName('  Kitchen\u0007 speaker  '), 'Kitchen speaker');
  assert.equal(first.name, 'Kitchen speaker');
  assert.equal(first.setName(''), 'Chrome on Windows');
  assert.equal(first.name, 'Chrome on Windows');
  assert.equal(C.browserName('Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit Version/18.0 Mobile Safari/604.1'), 'Safari on iPhone');
  assert.equal(C.browserName('Mozilla/5.0 (Windows NT 10.0) Chrome/131.0 Safari/537.36 Edg/131.0'), 'Edge on Windows');
});

test('device headers carry the install, the tab and the name percent-encoded', () => {
  assert.deepEqual({ ...C.deviceHeaders(identity) }, {
    'X-Octo-Device-Id': 'web-installid1',
    'X-Octo-Connect-Session': 'tab1',
    'X-Octo-Device-Name': 'Sam\'s%20laptop',
  });
});

test('every library request carries the device headers, beside its own content type', async () => {
  const seen = [];
  const store = memoryStore([['octo.webplayer.session.v1', JSON.stringify({ mode: 'token', username: 'sam', token: 't', salt: 's' })]]);
  const library = Sub.createClient({
    storage: store,
    codecCaps: {},
    deviceHeaders: () => C.deviceHeaders(identity),
    fetchImpl: async (url, init) => {
      seen.push(init);
      return { ok: true, status: 200, json: async () => ({ 'subsonic-response': { status: 'ok' } }) };
    },
  });
  await library.call('ping');
  await library.post('savePlayQueue', { id: ['a'] });
  assert.equal(seen[0].headers['X-Octo-Device-Id'], 'web-installid1');
  assert.equal(seen[1].headers['X-Octo-Device-Id'], 'web-installid1');
  assert.match(seen[1].headers['Content-Type'], /x-www-form-urlencoded/);
});

test('the event parser joins split chunks, CRLF lines and data lines, and skips keepalives', () => {
  const got = [];
  const parser = C.createSseParser((name, data) => got.push([name, data]));
  parser.push(': keepalive\n\nevent: devi');
  parser.push('ces\r\ndata: {"a":1}\r');
  parser.push('\n\r\nevent: command\ndata: line one\ndata: line two\n\n');
  assert.deepEqual(got, [['devices', '{"a":1}'], ['command', 'line one\nline two']]);
});

test('progress moves on the local clock from where the device was, and stops at the end', () => {
  const device = { playing: true, buffering: false, positionMs: 60000, updatedAtServerMs: 1000, playbackRate: 1, current: { kind: 'library', durationMs: 61000 } };
  const anchor = C.anchorFor(device, 1500, 10);
  assert.equal(anchor.positionMs, 60500);
  assert.equal(C.positionAt(device, anchor, 210), 60700);
  assert.equal(C.positionAt(device, anchor, 99999), 61000);
  const radio = { ...device, current: { kind: 'radio', durationMs: 0 } };
  assert.equal(C.positionAt(radio, C.anchorFor(radio, 1500, 10), 5000), 60000);
});

test('a devices update without a queue keeps the queue it had', () => {
  const before = [{ deviceId: 'a', queueRevision: 2, queueTrackIds: ['x'], queueTracks: [{ index: 0 }] }];
  const merged = C.mergeDevices(before, [{ deviceId: 'a', queueRevision: 2, positionMs: 5 }]);
  assert.deepEqual(Array.from(merged[0].queueTrackIds), ['x']);
  const changed = C.mergeDevices(before, [{ deviceId: 'a', queueRevision: 3 }]);
  assert.equal(changed[0].queueTrackIds, undefined);
});

test('new rows under the same queue revision replace the old rows', () => {
  const before = [{ deviceId: 'a', queueRevision: 2, queueTrackIds: ['x', 'y', 'z'], queueTracks: [{ index: 0, trackId: 'x' }] }];
  const moved = C.mergeDevices(before, [{ deviceId: 'a', queueRevision: 2, queueTrackIds: ['x', 'y', 'z'], queueTracks: [{ index: 1, trackId: 'y' }] }]);
  assert.equal(moved[0].queueTracks[0].index, 1);
  assert.equal(moved[0].queueTracks[0].trackId, 'y');
});

test('a long queue goes out as a window around the song playing', () => {
  const queue = Array.from({ length: 600 }, (_, i) => ({ id: `t${i}`, title: `Song ${i}`, duration: 200 }));
  const slice = C.queueWindow(queue, 350);
  assert.equal(slice.queueCount, 600);
  assert.equal(slice.queueWindowOffset, 200);
  assert.equal(slice.queueTrackIds.length, C.QUEUE_IDS_MAX);
  assert.equal(slice.queueTrackIds[150], 't350');
  assert.equal(slice.queueTrackIds.at(-1), 't599');
  const middle = C.queueWindow(queue.concat(queue), 350);
  assert.equal(middle.queueWindowOffset, 300);
  assert.equal(middle.queueTrackIds[50], 't350');
  assert.equal(slice.queueTracks[0].index, 345);
  assert.equal(slice.queueTracks.length, 40);
  assert.equal(slice.queueTracks[5].durationMs, 200000);
});

test('the stream opens with the device headers, comes online on its snapshot and lists devices', async () => {
  const views = [];
  const statuses = [];
  const h = harness({ onView: v => views.push(v), onStatus: s => statuses.push(s) });
  h.connect.start();
  await flush();
  assert.equal(h.streams.length, 1);
  assert.equal(h.streams[0].init.headers['X-Octo-Device-Id'], 'web-installid1');
  h.streams[0].send('snapshot', { serverNowMs: 10, selfDeviceId: 'me', activeDeviceId: 'pc', activeRevision: 3, devices: [{ deviceId: 'me' }, { deviceId: 'pc', playing: true }] });
  await flush();
  assert.equal(h.connect.getStatus(), 'online');
  assert.equal(views.at(-1).selfDeviceId, 'me');
  assert.equal(views.at(-1).devices.length, 2);
  assert.deepEqual(statuses.slice(0, 2), ['connecting', 'online']);
});

test('a command is carried out once and answered to its sender; a system pause is not answered', async () => {
  const done = [];
  const h = harness({ onCommand: async cmd => { done.push(cmd.action.type); return { ok: true }; } });
  h.connect.start();
  await flush();
  const s = h.streams[0];
  s.send('snapshot', { serverNowMs: 1, selfDeviceId: 'me', devices: [] });
  s.send('command', { commandId: 'c1', fromDeviceId: 'phone', action: { type: 'pause' } });
  s.send('command', { commandId: 'c1', fromDeviceId: 'phone', action: { type: 'pause' } });
  s.send('command', { commandId: 's1', fromDeviceId: 'pc', action: { type: 'pauseSystem', reason: 'transferred' } });
  await flush();
  assert.deepEqual(done, ['pause', 'pauseSystem']);
  const acks = h.posts.filter(p => p.endpoint === 'octoConnectAck');
  assert.equal(acks.length, 1);
  assert.deepEqual({ ...acks[0].body }, { commandId: 'c1', fromDeviceId: 'phone', ok: true });
});

test('a command waits for its answer, and gives up after four seconds', async () => {
  const h = harness({ answers: { octoConnectCommand: { accepted: true } } });
  h.connect.start();
  await flush();
  h.streams[0].send('snapshot', { serverNowMs: 1, selfDeviceId: 'me', devices: [] });
  await flush();
  const answered = h.connect.command('pc', { type: 'next' });
  await flush();
  const sent = h.posts.find(p => p.endpoint === 'octoConnectCommand');
  h.streams[0].send('commandAck', { commandId: sent.body.commandId, ok: true });
  const answer = await answered;
  assert.deepEqual({ ...answer, commandId: undefined }, { ok: true, errorCode: '', message: '', commandId: undefined });
  assert.equal(answer.commandId, sent.body.commandId);
  const silent = h.connect.command('pc', { type: 'next' });
  await h.clock.advance(C.ACK_TIMEOUT_MS + 1);
  assert.equal((await silent).errorCode, 'timeout');
  const refused = harness({ answers: { octoConnectCommand: { accepted: false, errorCode: 'target_offline' } } });
  refused.connect.start();
  await flush();
  assert.equal((await refused.connect.command('pc', { type: 'next' })).errorCode, 'target_offline');
});

test('a quiet stream is dropped after 45 seconds and opened again with backoff', async () => {
  const h = harness();
  h.connect.start();
  await flush();
  h.streams[0].send('snapshot', { serverNowMs: 1, selfDeviceId: 'me', devices: [] });
  await flush();
  await h.clock.advance(C.IDLE_MS - 1);
  assert.equal(h.streams.length, 1);
  await h.clock.advance(2);
  assert.equal(h.connect.getStatus(), 'offline');
  await h.clock.advance(C.BACKOFF_MS[0] - 10);
  assert.equal(h.streams.length, 1);
  await h.clock.advance(20);
  assert.equal(h.streams.length, 2);
});

test('a refused sign-in or a revoked stream stops for good; pageshow does not reopen it', async () => {
  const refused = harness({ answers: { events: [failedEnvelope(40)] } });
  refused.connect.start();
  await flush();
  assert.equal(refused.connect.getStatus(), 'stopped');
  assert.equal(refused.connect.getStopReason(), 'signed_out');
  await refused.clock.advance(60000);
  refused.connect.resume();
  await flush();
  assert.equal(refused.streams.length, 0);

  const revoked = harness();
  revoked.connect.start();
  await flush();
  revoked.streams[0].send('snapshot', { serverNowMs: 1, selfDeviceId: 'me', devices: [] });
  revoked.streams[0].send('revoked', { reason: 'session_revoked' });
  await flush();
  assert.equal(revoked.connect.getStatus(), 'stopped');
  await revoked.clock.advance(60000);
  assert.equal(revoked.streams.length, 1);
});

test('leaving signs off with keepalive, and coming back from the back cache reopens', async () => {
  const h = harness();
  h.connect.start();
  await flush();
  h.streams[0].send('snapshot', { serverNowMs: 1, selfDeviceId: 'me', devices: [] });
  await flush();
  h.connect.leave();
  await flush();
  const leave = h.posts.find(p => p.endpoint === 'octoConnectLeave');
  assert.equal(leave.init.keepalive, true);
  assert.equal(h.connect.getStatus(), 'off');
  h.connect.resume();
  await flush();
  assert.equal(h.streams.length, 2);
});

function fakeEngine(initial = {}) {
  let snap = {
    queue: [],
    index: -1,
    track: null,
    activeRadio: null,
    playing: false,
    loading: false,
    shuffle: false,
    repeat: 'off',
    volume: 0.5,
    muted: false,
    currentTime: 0,
    playbackRate: 1,
    sleepMode: 'off',
    ...initial,
  };
  const calls = [];
  const engine = {
    calls,
    getSnapshot: () => snap,
    set(next) { snap = { ...snap, ...next }; },
    play() { calls.push(['play']); },
    pause() { calls.push(['pause']); snap = { ...snap, playing: false }; },
    togglePlay() { calls.push(['togglePlay']); },
    next() { calls.push(['next']); },
    prev() { calls.push(['prev']); },
    seek(s) { calls.push(['seek', s]); },
    setVolume(v) { calls.push(['setVolume', v]); snap = { ...snap, volume: v, muted: v === 0 }; },
    toggleMute() { calls.push(['toggleMute']); snap = { ...snap, muted: !snap.muted }; },
    setShuffle(v) { calls.push(['setShuffle', v]); },
    setRepeat(v) { calls.push(['setRepeat', v]); },
    jumpTo(i) { calls.push(['jumpTo', i]); },
    playTracks(t, i) { calls.push(['playTracks', t.length, i]); },
    adoptQueue(t, i, o) { calls.push(['adoptQueue', t.map(x => x.id), i, { ...o }]); },
    playNext(t) { calls.push(['playNext', t.id]); },
    enqueue(t) { calls.push(['enqueue', t.length]); },
    moveTrack(a, b) { calls.push(['moveTrack', a, b]); },
    removeAt(i) { calls.push(['removeAt', i]); },
    playRadio(s) { calls.push(['playRadio', s.name]); },
    setSleepTimer(m) { calls.push(['setSleepTimer', m]); },
    setSleepTimerUntil(ms) { calls.push(['setSleepTimerUntil', ms]); },
    updateTrackMetadata(id, patch) { calls.push(['updateTrackMetadata', id, patch.title]); },
    dropQueue() { calls.push(['dropQueue']); snap = { ...snap, playing: false, loading: false, queue: [], index: -1, track: null }; },
    saveQueueNow() { calls.push(['saveQueueNow']); return Promise.resolve(true); },
  };
  return engine;
}

function bridgeHarness({ engine = fakeEngine(), pauseWhenElsewhere = true, online = true, stations = null, accepted = true, enabled = true, getSong = null, progress = null } = {}) {
  const clock = fakeClock();
  const published = [];
  const notices = [];
  const infos = [];
  const sounds = [];
  const pings = [];
  const began = [];
  const ended = [];
  let blockedShown = 0;
  let isOnline = online;
  const connect = {
    isOnline: () => isOnline,
    publish: report => { published.push(report); return Promise.resolve(accepted ? { ok: true } : null); },
    progress: (commandId, fromDeviceId) => {
      pings.push({ at: clock.now(), commandId, fromDeviceId });
      return progress ? progress(commandId, fromDeviceId) : Promise.resolve({ ok: true });
    },
  };
  const bridge = C.createBridge({
    connect,
    engine,
    client: { getSong: getSong || (async id => ({ id, title: `Song ${id}`, duration: 100 })) },
    identity,
    settings: { enabled: () => enabled, pauseWhenElsewhere: () => pauseWhenElsewhere },
    resolveStation: stations || (async ({ stationId }) => (stationId === 'st1' ? { id: 'st1', name: 'Jazz', streamUrl: 'http://x' } : null)),
    onNotice: (text, info) => { notices.push([text, info.kind]); infos.push(info); },
    onBlocked: () => { blockedShown += 1; },
    onSound: snap => sounds.push(snap),
    onStartBegan: (commandId, fromDeviceId) => began.push([commandId, fromDeviceId]),
    onStartEnded: result => ended.push(result.ok ? 'ok' : result.errorCode),
    saveQueue: () => engine.saveQueueNow(),
    timers: clock,
    now: clock.now,
  });
  return {
    clock,
    engine,
    bridge,
    published,
    notices,
    infos,
    sounds,
    pings,
    began,
    ended,
    blocked: () => blockedShown,
    setOnline(next) { isOnline = next; },
  };
}

async function playFor(h, ms, { from = h.engine.getSnapshot().currentTime, step = 50 } = {}) {
  let at = from;
  for (let t = 0; t < ms; t += step) {
    at += step / 1000;
    h.engine.set({ playing: true, loading: false, currentTime: at });
    await h.clock.advance(step);
  }
}

const move = (extra = {}) => ({
  commandId: 'm1',
  fromDeviceId: 'pc',
  serverNowMs: 1000,
  action: {
    type: 'loadTransfer',
    expiresAtServerMs: 9500,
    queueTrackIds: ['x', 'y'],
    queueTracks: [{ index: 0, trackId: 'x', title: 'X' }],
    startIndex: 0,
    positionMs: 30000,
    play: true,
    ...extra,
  },
});

const songs = ids => ids.map(id => ({ id, title: `Song ${id}`, artist: 'A', album: 'B', duration: 180, coverArt: `al-${id}` }));

test('reports carry the queue only when it changed, and pressing play here says so', async () => {
  const h = bridgeHarness({ engine: fakeEngine({ queue: songs(['a', 'b']), index: 0, track: songs(['a'])[0] }) });
  h.bridge.connected();
  assert.deepEqual(Array.from(h.published[0].queueTrackIds), ['a', 'b']);
  assert.equal(h.published[0].current.durationMs, 180000);
  assert.equal(h.published[0].platform, 'web');
  assert.equal(h.published[0].name, "Sam's laptop");
  h.engine.set({ playing: true });
  h.bridge.changed(h.engine.getSnapshot());
  assert.equal(h.published[1].explicitPlay, true);
  assert.equal(h.published[1].queueTrackIds, undefined);
  h.engine.set({ queue: songs(['a', 'b', 'c']) });
  h.bridge.changed(h.engine.getSnapshot());
  await h.clock.advance(300);
  assert.deepEqual(Array.from(h.published[2].queueTrackIds), ['a', 'b', 'c']);
  assert.ok(h.published[2].queueRevision > h.published[0].queueRevision);
});

test('a song with no listed length reports the length heard, once the audio knows it', async () => {
  const outside = { id: 'o1', title: 'New Slang', artist: 'The Shins', album: 'New Slang', duration: 0, coverArt: 'o1' };
  const h = bridgeHarness({ engine: fakeEngine({ queue: [outside], index: 0, track: outside, playing: true, duration: 0 }) });
  h.bridge.connected();
  assert.equal(h.published[0].current.durationMs, 0);
  h.engine.set({ duration: 231.17 });
  h.bridge.changed(h.engine.getSnapshot());
  await h.clock.advance(300);
  assert.equal(h.published.at(-1).current.durationMs, 231170);
});

test('a listed length wins over the length heard', () => {
  const listed = songs(['a'])[0];
  const h = bridgeHarness({ engine: fakeEngine({ queue: [listed], index: 0, track: listed, duration: 179.6 }) });
  h.bridge.connected();
  assert.equal(h.published[0].current.durationMs, 180000);
});

test('playing on through a long queue sends the moved rows under the same revision', async () => {
  const queue = songs(Array.from({ length: 100 }, (_, i) => `t${i}`));
  const h = bridgeHarness({ engine: fakeEngine({ queue, index: 20, track: queue[20] }) });
  h.bridge.connected();
  assert.equal(h.published[0].queueTracks[0].index, 15);
  h.engine.set({ index: 21, track: queue[21] });
  h.bridge.changed(h.engine.getSnapshot());
  await h.clock.advance(300);
  const next = h.published.at(-1);
  assert.equal(next.queueTracks[0].index, 16);
  assert.equal(next.queueRevision, h.published[0].queueRevision);
});

test('playback a remote command started is never reported as pressing play here', async () => {
  const h = bridgeHarness({ engine: fakeEngine({ queue: songs(['a']), index: 0, track: songs(['a'])[0] }) });
  h.bridge.connected();
  const answer = h.bridge.apply({ commandId: 'c1', action: { type: 'play' } });
  h.engine.set({ playing: true });
  h.bridge.changed(h.engine.getSnapshot());
  assert.deepEqual({ ...(await answer) }, { ok: true });
  assert.equal(h.published.at(-1).explicitPlay, false);
});

test('a jump in position goes out at once, ordinary ticks do not', () => {
  const h = bridgeHarness({ engine: fakeEngine({ queue: songs(['a']), index: 0, track: songs(['a'])[0] }) });
  h.bridge.connected();
  const count = h.published.length;
  h.bridge.ticked({ ...h.engine.getSnapshot(), currentTime: 1 });
  assert.equal(h.published.length, count);
  h.bridge.ticked({ ...h.engine.getSnapshot(), currentTime: 90 });
  assert.equal(h.published.length, count + 1);
  assert.equal(h.published.at(-1).positionMs, 90000);
});

test('taking over keeps the order, place and position, and fills in songs it was only given ids for', async () => {
  const h = bridgeHarness();
  const answer = h.bridge.apply({
    commandId: 't1',
    serverNowMs: 1000,
    fromDeviceName: 'PC',
    action: {
      type: 'loadTransfer',
      expiresAtServerMs: 3500,
      queueTrackIds: ['x', 'y', 'z'],
      queueTracks: [{ index: 1, trackId: 'y', title: 'Why', durationMs: 120000 }],
      current: { trackId: 'y', title: 'Why', durationMs: 120000 },
      startIndex: 1,
      positionMs: 42000,
      play: false,
      shuffle: true,
      repeat: 'all',
      skippedLocalCount: 2,
      fromDeviceName: 'PC',
    },
  });
  assert.deepEqual({ ...(await answer) }, { ok: true });
  const adopt = h.engine.calls.find(c => c[0] === 'adoptQueue');
  assert.deepEqual(Array.from(adopt[1]), ['x', 'y', 'z']);
  assert.equal(adopt[2], 1);
  assert.deepEqual({ ...adopt[3] }, { startAt: 42, play: false, shuffle: true, repeat: 'all' });
  await flush();
  const filled = h.engine.calls.filter(c => c[0] === 'updateTrackMetadata').map(c => c[1]).sort();
  assert.deepEqual(filled, ['x', 'z']);
  assert.match(h.notices[0][0], /2 songs stayed on PC/);
});

test('a person\'s play during the fill still fills in every song the move left as an id', async () => {
  const gates = [];
  const h = bridgeHarness({
    getSong: id => new Promise(resolve => gates.push(() => resolve({ id, title: `Song ${id}`, duration: 100 }))),
  });
  h.bridge.apply({
    commandId: 't1',
    serverNowMs: 1000,
    fromDeviceName: 'PC',
    action: {
      type: 'loadTransfer',
      expiresAtServerMs: 3500,
      queueTrackIds: ['x', 'y', 'z'],
      queueTracks: [{ index: 1, trackId: 'y', title: 'Why', durationMs: 120000 }],
      startIndex: 1,
      positionMs: 0,
      play: false,
    },
  });
  await flush();
  assert.equal(gates.length, 2);
  h.bridge.personPlayed({ newList: false });
  for (const open of gates.splice(0)) open();
  await flush();
  const filled = h.engine.calls.filter(c => c[0] === 'updateTrackMetadata').map(c => c[1]).sort();
  assert.deepEqual(filled, ['x', 'z']);
});

test('a play here starts no report timer while Connect is off or not connected', async () => {
  const off = bridgeHarness({ enabled: false, engine: fakeEngine({ queue: songs(['a']), index: 0, track: songs(['a'])[0] }) });
  off.engine.set({ playing: true });
  off.bridge.changed(off.engine.getSnapshot());
  assert.equal(off.clock.pending(), 0);

  const away = bridgeHarness({ online: false, engine: fakeEngine({ queue: songs(['a']), index: 0, track: songs(['a'])[0] }) });
  away.engine.set({ playing: true });
  away.bridge.changed(away.engine.getSnapshot());
  assert.equal(away.clock.pending(), 1, 'only the offline queue save floor runs');
  away.setOnline(true);
  away.bridge.connected();
  await away.clock.advance(C.HEARTBEAT_MS);
  assert.ok(away.published.length >= 2, 'once connected the heartbeat reports');
});

test('a move that arrives after its time is refused and nothing starts', async () => {
  const h = bridgeHarness();
  const answer = await h.bridge.apply({
    commandId: 't1',
    serverNowMs: 5000,
    action: { type: 'loadTransfer', expiresAtServerMs: 3500, queueTrackIds: ['x'], startIndex: 0, play: true },
  });
  assert.equal(answer.errorCode, 'transfer_expired');
  assert.equal(h.engine.calls.length, 0);
});

test('a browser that blocks sound answers autoplay_blocked and shows the unlock banner', async () => {
  const h = bridgeHarness();
  const answer = h.bridge.apply({
    commandId: 't1',
    serverNowMs: 1000,
    action: { type: 'loadTransfer', expiresAtServerMs: 3500, queueTrackIds: ['x'], queueTracks: [{ index: 0, trackId: 'x', title: 'X' }], startIndex: 0, play: true },
  });
  await flush();
  assert.equal(h.bridge.playBlocked(), true);
  assert.equal((await answer).errorCode, 'autoplay_blocked');
  assert.equal(h.blocked(), 1);
  assert.equal(h.bridge.playBlocked(), false, 'a later refusal it did not start is left to the player');
});

test('a pause from elsewhere follows the setting; an expired move stops quietly', async () => {
  const on = bridgeHarness({ engine: fakeEngine({ playing: true }) });
  await on.bridge.apply({ commandId: 's1', action: { type: 'pauseSystem', reason: 'playing_elsewhere', byDeviceName: 'Phone' } });
  assert.deepEqual(on.engine.calls, [['pause']]);
  assert.deepEqual(on.notices, [['Paused here. Phone started playing', 'elsewhere']]);

  const off = bridgeHarness({ engine: fakeEngine({ playing: true }), pauseWhenElsewhere: false });
  await off.bridge.apply({ commandId: 's2', action: { type: 'pauseSystem', reason: 'playing_elsewhere', byDeviceName: 'Phone' } });
  assert.equal(off.engine.calls.length, 0);
  await off.bridge.apply({ commandId: 's3', action: { type: 'pauseSystem', reason: 'transferred', byDeviceName: 'Phone' } });
  assert.deepEqual(off.engine.calls, [['pause']]);

  const late = bridgeHarness({ engine: fakeEngine({ playing: true }) });
  await late.bridge.apply({ commandId: 's4', action: { type: 'pauseSystem', reason: 'transfer_expired', byDeviceName: 'PC' } });
  assert.deepEqual(late.engine.calls, [['pause']]);
  assert.equal(late.notices.length, 0);
});

test('music moved away says where it went and names that device, even when it was paused here', async () => {
  const h = bridgeHarness({ engine: fakeEngine({ playing: false }) });
  await h.bridge.apply({ commandId: 's9', fromDeviceId: 'pc', action: { type: 'pauseSystem', reason: 'transferred', byDeviceName: 'PC' } });
  assert.deepEqual(h.notices, [['Playback moved to PC', 'moved']]);
  assert.equal(h.infos[0].byDeviceId, 'pc');
});

test('volume steps never unmute downward, and a step up unmutes quietly', async () => {
  const h = bridgeHarness({ engine: fakeEngine({ muted: true, volume: 0.8 }) });
  await h.bridge.apply({ commandId: 'v1', action: { type: 'stepVolume', delta: -0.05 } });
  assert.equal(h.engine.calls.length, 0);
  await h.bridge.apply({ commandId: 'v2', action: { type: 'stepVolume', delta: 0.05 } });
  assert.deepEqual(h.engine.calls, [['setVolume', 0.15]]);
});

test('queue edits check the queue they were made on', async () => {
  const h = bridgeHarness({ engine: fakeEngine({ queue: songs(['a', 'b', 'c']), index: 0 }) });
  h.bridge.connected();
  const revision = h.bridge.queueRevision();
  const stale = await h.bridge.apply({ commandId: 'q1', action: { type: 'moveQueueItem', fromIndex: 2, toIndex: 1, expectedQueueRevision: revision - 1 } });
  assert.equal(stale.errorCode, 'stale_revision');
  const fine = await h.bridge.apply({ commandId: 'q2', action: { type: 'moveQueueItem', fromIndex: 2, toIndex: 1, expectedQueueRevision: revision } });
  assert.equal(fine.ok, true);
  const wrongSong = await h.bridge.apply({ commandId: 'q3', action: { type: 'removeQueueItem', index: 1, trackId: 'zz', expectedQueueRevision: revision } });
  assert.equal(wrongSong.errorCode, 'stale_revision');
  const unknown = await h.bridge.apply({ commandId: 'q4', action: { type: 'playRadio', stationId: 'nope' } });
  assert.equal(unknown.errorCode, 'station_not_found');
});

test('the remote shows the other device, holds a seek until it lands, and sends by global index', async () => {
  const clock = fakeClock();
  const commands = [];
  const view = {
    selfDeviceId: 'me',
    devices: [{
      deviceId: 'pc',
      name: 'PC',
      revision: 5,
      playing: true,
      positionMs: 10000,
      updatedAtServerMs: 0,
      playbackRate: 1,
      queueIndex: 350,
      queueCount: 600,
      queueRevision: 9,
      current: { trackId: 't350', title: 'Now', durationMs: 200000, kind: 'library' },
      queueTracks: [{ index: 349, trackId: 't349', title: 'Before' }, { index: 350, trackId: 't350', title: 'Now' }, { index: 351, trackId: 't351', title: 'Next' }],
    }],
    anchors: new Map([['pc', { positionMs: 10000, monoMs: 0 }]]),
  };
  const connect = {
    getView: () => view,
    monoNow: clock.now,
    command: async (target, action) => { commands.push([target, action]); return { ok: true }; },
  };
  const remote = C.createRemote({ connect, timers: clock });
  remote.control('pc');
  await clock.advance(1000);
  const snap = remote.snapshot();
  assert.equal(snap.track.title, 'Now');
  assert.equal(snap.index, 1);
  assert.equal(snap.queueTotal, 600);
  assert.equal(Math.round(snap.currentTime), 11);
  remote.actions.seek(120);
  await clock.advance(500);
  assert.equal(remote.snapshot().currentTime, 120.5);
  remote.actions.jumpTo(2);
  remote.actions.removeAt(0);
  await flush();
  assert.deepEqual(JSON.parse(JSON.stringify(commands.map(c => c[1]))), [
    { type: 'seek', positionMs: 120000 },
    { type: 'jumpTo', index: 351, trackId: 't351' },
    { type: 'removeQueueItem', index: 349, trackId: 't349', expectedQueueRevision: 9 },
  ]);
});

test('controlling another device sends the player controls there; letting go plays here again', async () => {
  const local = fakeEngine({ queue: songs(['a']) });
  const sent = [];
  const remote = {
    target: null,
    targetId() { return this.target; },
    snapshot: () => ({ remote: true, queue: [] }),
    actions: { togglePlay: () => sent.push('togglePlay'), next: () => sent.push('next') },
  };
  const routed = C.routeEngine(local, remote);
  routed.togglePlay();
  remote.target = 'pc';
  routed.togglePlay();
  routed.next();
  assert.equal(routed.getSnapshot().remote, true);
  remote.target = null;
  routed.next();
  assert.deepEqual(sent, ['togglePlay', 'next']);
  assert.deepEqual(local.calls.map(c => c[0]), ['togglePlay', 'next']);
});

test('a long list played on another device starts on the song that was tapped', async () => {
  const commands = [];
  const connect = {
    getView: () => ({ selfDeviceId: 'me', devices: [{ deviceId: 'pc', name: 'PC', current: null }], anchors: new Map() }),
    monoNow: () => 0,
    command: async (target, action) => { commands.push(action); return { ok: true }; },
  };
  const remote = C.createRemote({ connect, timers: fakeClock() });
  remote.control('pc');
  const list = Array.from({ length: 1000 }, (_, i) => ({ id: `s${i}` }));
  await remote.actions.playTracks(list, 450);
  const sent = commands.at(-1);
  assert.equal(sent.trackIds.length, 400);
  assert.equal(sent.trackIds[sent.startIndex], 's450');
});

test('clearing Up Next while controlling never restores or plays the queue here, and Undo adds the songs back there', async () => {
  const local = fakeEngine({ queue: songs(['a', 'b']) });
  const sent = [];
  const remote = {
    target: 'pc',
    targetId() { return this.target; },
    device: () => ({ queueTrackIds: ['x', 'y', 'z'], queueWindowOffset: 0, queueIndex: 0 }),
    snapshot: () => ({ remote: true, queue: [] }),
    actions: {
      clearQueue: () => sent.push(['clearUpcoming']),
      enqueue: tracks => sent.push(['addToQueue', tracks.map(t => t.id)]),
    },
  };
  const routed = C.routeEngine(local, remote);
  const saved = routed.captureQueueState();
  routed.clearQueue();
  routed.restoreQueueState(saved);
  routed.restoreQueueState({ queue: songs(['a']) });
  assert.deepEqual(sent, [['clearUpcoming'], ['addToQueue', ['y', 'z']]]);
  assert.equal(local.calls.some(c => c[0] === 'restoreQueueState' || c[0] === 'clearQueue'), false);
});

test('commands run one after another, so a slow one is never overtaken', async () => {
  const done = [];
  let release;
  const gate = new Promise(r => { release = r; });
  const h = harness({
    onCommand: async cmd => {
      if (cmd.action.type === 'playNext') await gate;
      done.push(cmd.action.type);
      return { ok: true };
    },
  });
  h.connect.start();
  await flush();
  const s = h.streams[0];
  s.send('snapshot', { serverNowMs: 1, selfDeviceId: 'me', devices: [] });
  s.send('command', { commandId: 'a', fromDeviceId: 'phone', action: { type: 'playNext', trackIds: ['z'] } });
  s.send('command', { commandId: 'b', fromDeviceId: 'phone', action: { type: 'next' } });
  await flush();
  assert.deepEqual(done, []);
  release();
  await flush();
  await flush();
  assert.deepEqual(done, ['playNext', 'next']);
});

test('a blip on this browser keeps control; the device missing five seconds after reconnecting hands control back', async () => {
  let status = 'online';
  let view = {
    selfDeviceId: 'me',
    devices: [{ deviceId: 'pc', name: 'PC', playing: true, positionMs: 5000, current: { trackId: 't', durationMs: 200000 } }],
    anchors: new Map([['pc', { positionMs: 5000, monoMs: 0 }]]),
  };
  const changes = [];
  const clock = fakeClock();
  const remote = C.createRemote({
    connect: { getView: () => view, getStatus: () => status, getStopReason: () => '', monoNow: () => 1000, command: async () => ({ ok: true }) },
    timers: clock,
    onChange: info => changes.push(info || {}),
  });
  remote.control('pc');
  remote.snapshot();
  status = 'offline';
  view = { selfDeviceId: '', devices: [], anchors: new Map() };
  remote.viewChanged();
  assert.equal(remote.targetId(), 'pc');
  assert.equal(remote.snapshot().track.id, 't');
  assert.equal(changes.at(-1).reconnecting, true);
  status = 'online';
  view = { selfDeviceId: 'me', devices: [{ deviceId: 'me' }], anchors: new Map() };
  remote.viewChanged();
  await clock.advance(C.LOST_AFTER_MS - 10);
  assert.equal(remote.targetId(), 'pc');
  await clock.advance(20);
  assert.equal(remote.targetId(), null);
  assert.equal(changes.at(-1).lost, true);
  assert.equal(changes.at(-1).name, 'PC');
  assert.equal(changes.at(-1).change.trackId, null);
});

test('after a drop, a device that took over while this one kept playing pauses it here; a play pressed offline wins instead', async () => {
  const took = { full: true, selfDeviceId: 'me', activeDeviceId: 'pc', activeRevision: 6, devices: [{ deviceId: 'pc', name: 'PC' }] };
  const a = bridgeHarness({ engine: fakeEngine({ playing: true }) });
  a.bridge.viewed({ full: true, selfDeviceId: 'me', activeDeviceId: 'me', activeRevision: 4, devices: [] });
  a.bridge.viewed({ ...took, full: false, activeRevision: 5 });
  assert.equal(a.engine.getSnapshot().playing, true, 'an ordinary update leaves it to the server pause');
  a.bridge.viewed(took);
  assert.equal(a.engine.getSnapshot().playing, false);
  assert.deepEqual(a.notices.at(-1), ['Paused here. PC started playing', 'elsewhere']);

  const b = bridgeHarness({ engine: fakeEngine({ playing: false }), online: false });
  b.bridge.viewed({ full: true, selfDeviceId: 'me', activeDeviceId: 'me', activeRevision: 4, devices: [] });
  b.engine.set({ playing: true });
  b.bridge.changed(b.engine.getSnapshot());
  b.bridge.viewed(took);
  assert.equal(b.engine.getSnapshot().playing, true, 'a play pressed offline is not undone');

  const c = bridgeHarness({ engine: fakeEngine({ playing: true }) });
  c.bridge.viewed(took);
  assert.equal(c.engine.getSnapshot().playing, true, 'a tab never active this session is left alone');
});

test('a late command is retried under the same id, a late toggle as the play or pause meant, and held seeks go out together', async () => {
  const clock = fakeClock();
  const sent = [];
  let answer = { ok: false, errorCode: 'timeout' };
  const view = {
    selfDeviceId: 'me',
    devices: [{ deviceId: 'pc', name: 'PC', playing: false, revision: 1, current: { trackId: 't', durationMs: 300000 } }],
    anchors: new Map([['pc', { positionMs: 0, monoMs: 0 }]]),
  };
  const failed = [];
  const remote = C.createRemote({
    connect: {
      getView: () => view,
      monoNow: clock.now,
      command: async (target, action, opts = {}) => {
        const commandId = opts.commandId || `id${sent.length}`;
        sent.push([action.type, commandId]);
        return { ...answer, commandId };
      },
    },
    timers: clock,
    onFailed: (d, action, result) => failed.push(result),
  });
  remote.control('pc');
  await remote.actions.next();
  await failed.at(-1).retry();
  await remote.actions.togglePlay();
  answer = { ok: true };
  await failed.at(-1).retry();
  assert.deepEqual(sent, [['next', 'id0'], ['next', 'id0'], ['togglePlay', 'id2'], ['play', 'id3']]);

  sent.length = 0;
  for (let s = 1; s <= 10; s += 1) remote.actions.seek(s * 5);
  await clock.advance(200);
  await flush();
  assert.deepEqual(sent.map(x => x[0]), ['seek', 'seek']);
});

test('places absent stay null, an empty list stays empty, a row without its install is skipped, and an event without places keeps them', async () => {
  const views = [];
  const h = harness({ onView: v => views.push(v) });
  h.connect.start();
  await flush();
  const s = h.streams[0];
  s.send('snapshot', { serverNowMs: 1, selfDeviceId: 'me', selfBaseDeviceId: 'x_me', devices: [] });
  await flush();
  assert.equal(views.at(-1).places, null);
  assert.equal(views.at(-1).selfBaseDeviceId, 'x_me');
  s.send('devices', { serverNowMs: 2, devices: [], places: [] });
  await flush();
  assert.deepEqual(plain(views.at(-1).places), []);
  s.send('devices', { serverNowMs: 3, devices: [], places: [{ name: 'bad' }, { baseDeviceId: 'x_pc', name: 'PC' }] });
  await flush();
  assert.deepEqual(plain(views.at(-1).places.map(p => p.baseDeviceId)), ['x_pc']);
  s.send('devices', { serverNowMs: 4, devices: [], placesUnavailable: true });
  await flush();
  assert.equal(views.at(-1).places.length, 1);
  assert.equal(views.at(-1).placesUnavailable, true);
  assert.equal(views.at(-1).selfBaseDeviceId, 'x_me');
});

test('a stale frame reconnects at once, with no backoff', async () => {
  const h = harness();
  h.connect.start();
  await flush();
  h.streams[0].send('snapshot', { serverNowMs: 1, selfDeviceId: 'me', devices: [] });
  await flush();
  const before = h.connect.drops();
  h.streams[0].send('stale', { reason: 'stale' });
  await flush();
  assert.equal(h.streams.length, 2);
  assert.equal(h.clock.now(), 0, 'no time passed before the new stream opened');
  assert.equal(h.connect.drops(), before + 1);
  h.streams[1].send('snapshot', { serverNowMs: 2, selfDeviceId: 'me', devices: [] });
  await flush();
  assert.equal(h.connect.getStatus(), 'online');
});

test('waiting for online gives up at once when the reconnect fails at once', async () => {
  const refused = () => ({ ok: false, status: 503 });
  const h = harness({ answers: { events: [refused(), refused()] } });
  h.connect.start();
  await flush();
  assert.equal(h.connect.getStatus(), 'offline');
  const before = h.connect.drops();
  h.connect.reconnect();
  assert.equal(await h.connect.waitOnline(5000, before), false);
  assert.equal(h.clock.now(), 0);
});

test('take-here sends the install and the shown song; a move to this browser it asked for plays, and one after it was let go is refused', async () => {
  let release;
  const gate = new Promise(resolve => { release = resolve; });
  const ran = [];
  const h = harness({
    onCommand: async cmd => { ran.push(cmd.commandId); return { ok: true }; },
    answers: { octoConnectResume: () => gate.then(() => okEnvelope({ ok: true, mode: 'moved' })) },
  });
  h.connect.start();
  await flush();
  const s = h.streams[0];
  s.send('snapshot', { serverNowMs: 1, selfDeviceId: 'me', devices: [] });
  await flush();
  const reply = h.connect.takeHere('x_pc', 's1', { canReceivePlayback: true });
  await flush();
  assert.equal(h.connect.selfMoveInFlight(), true);
  const sent = h.posts.find(p => p.endpoint === 'octoConnectResume');
  assert.deepEqual(plain(sent.body), { fromBaseDeviceId: 'x_pc', expectTrackId: 's1', capabilities: { canReceivePlayback: true } });
  s.send('command', { commandId: 'mine', fromDeviceId: 'me', action: { type: 'loadTransfer', queueTrackIds: ['s1'] } });
  await flush();
  release();
  assert.equal((await reply).mode, 'moved');
  assert.equal(h.connect.selfMoveInFlight(), false);
  s.send('command', { commandId: 'late', fromDeviceId: 'me', action: { type: 'loadTransfer', queueTrackIds: ['s1'] } });
  await flush();
  assert.deepEqual(ran, ['mine']);
  const late = h.posts.find(p => p.endpoint === 'octoConnectAck' && p.body.commandId === 'late');
  assert.equal(late.body.errorCode, 'superseded');
});

test('Move here from the controlling strip still plays here, and a cancelled one is refused', async () => {
  let release;
  const gate = new Promise(resolve => { release = resolve; });
  const ran = [];
  const h = harness({
    onCommand: async cmd => { ran.push(cmd.commandId); return { ok: true }; },
    answers: { octoConnectTransfer: () => gate.then(() => okEnvelope({ ok: true })) },
  });
  h.connect.start();
  await flush();
  const s = h.streams[0];
  s.send('snapshot', { serverNowMs: 1, selfDeviceId: 'me', devices: [] });
  await flush();
  const moved = h.connect.transfer('me', { fromDeviceId: 'pc' });
  await flush();
  s.send('command', { commandId: 'here', fromDeviceId: 'me', action: { type: 'loadTransfer', queueTrackIds: ['s1'] } });
  await flush();
  assert.deepEqual(ran, ['here']);
  const second = h.connect.transfer('me', { fromDeviceId: 'pc' });
  await flush();
  h.connect.cancelSelfMoves();
  s.send('command', { commandId: 'cancelled', fromDeviceId: 'me', action: { type: 'loadTransfer', queueTrackIds: ['s1'] } });
  await flush();
  assert.deepEqual(ran, ['here']);
  release();
  await moved;
  await second;
});

test('a move this browser sounded for that the server no longer knew claims the music here', async () => {
  let claims = 0;
  const h = harness({
    onUnknownTransfer: () => { claims += 1; },
    answers: { octoConnectAck: { ok: false, errorCode: 'unknown_command' } },
  });
  h.connect.start();
  await flush();
  const s = h.streams[0];
  s.send('snapshot', { serverNowMs: 1, selfDeviceId: 'me', devices: [] });
  s.send('command', { commandId: 'n1', fromDeviceId: 'pc', action: { type: 'next' } });
  s.send('command', { commandId: 't1', fromDeviceId: 'pc', action: { type: 'loadTransfer', queueTrackIds: ['s1'] } });
  await flush();
  assert.equal(claims, 1);
});

test('a playing browser reports every ten seconds and a paused one every minute, and says which', async () => {
  const h = bridgeHarness({ engine: fakeEngine({ queue: songs(['a']), index: 0, track: songs(['a'])[0] }) });
  h.bridge.connected();
  assert.equal(h.published[0].heartbeatMs, C.PAUSED_HEARTBEAT_MS);
  let count = h.published.length;
  await h.clock.advance(C.PAUSED_HEARTBEAT_MS - 1);
  assert.equal(h.published.length, count);
  await h.clock.advance(1);
  assert.equal(h.published.length, count + 1);
  h.engine.set({ playing: true });
  h.bridge.changed(h.engine.getSnapshot());
  assert.equal(h.published.at(-1).heartbeatMs, C.HEARTBEAT_MS);
  count = h.published.length;
  await h.clock.advance(C.HEARTBEAT_MS * 3);
  assert.equal(h.published.length, count + 3);
});

test('a new list started here stamps reports with when it began; other plays keep it', async () => {
  const h = bridgeHarness({ engine: fakeEngine({ queue: songs(['a']), index: 0, track: songs(['a'])[0] }) });
  h.bridge.connected();
  assert.equal(h.published[0].listSerial, undefined);
  const before = Date.now();
  h.bridge.personPlayed({ newList: true });
  h.engine.set({ playing: true });
  h.bridge.changed(h.engine.getSnapshot());
  const serial = h.published.at(-1).listSerial;
  assert.ok(serial >= before);
  h.bridge.personPlayed({ newList: false });
  h.engine.set({ playing: false });
  h.bridge.changed(h.engine.getSnapshot());
  assert.equal(h.published.at(-1).listSerial, serial);
  h.bridge.personPlayed({ newList: true });
  h.engine.set({ playing: true });
  h.bridge.changed(h.engine.getSnapshot());
  assert.ok(h.published.at(-1).listSerial > serial);
});

test('a play the person starts here runs the hook from the real player controls, and only a new list says so', () => {
  const local = fakeEngine({ queue: songs(['a']), index: 0, track: songs(['a'])[0] });
  const hooks = [];
  const remote = { targetId: () => null, actions: {} };
  const routed = C.routeEngine(local, remote, { onPersonPlay: info => hooks.push(info.newList) });
  routed.playTracks(songs(['b', 'c']), 0);
  routed.togglePlay();
  routed.jumpTo(0);
  local.set({ playing: true });
  routed.togglePlay();
  routed.next();
  assert.deepEqual(hooks, [true, false, false]);
});

test('a start planned here claims the music until a report saying playing is accepted', async () => {
  const h = bridgeHarness();
  h.bridge.connected();
  const started = h.bridge.startLocal({ type: 'loadTransfer', queueTrackIds: ['x'], queueTracks: [{ index: 0, trackId: 'x', title: 'X' }], startIndex: 0, positionMs: 0, play: true, positionAtServerMs: null });
  await flush();
  h.engine.set({ queue: songs(['x']), index: 0, track: songs(['x'])[0] });
  h.bridge.changed(h.engine.getSnapshot());
  await h.clock.advance(300);
  assert.equal(h.published.at(-1).explicitPlay, true, 'a paused report while the claim stands says so');
  h.engine.set({ playing: true, currentTime: 0 });
  h.bridge.changed(h.engine.getSnapshot());
  await playFor(h, 200, { from: 0 });
  assert.equal((await started).ok, true);
  assert.equal(h.sounds.length, 1);
  await h.clock.advance(C.HEARTBEAT_MS);
  assert.equal(h.published.at(-1).explicitPlay, false);
  assert.equal(h.engine.calls.some(c => c[0] === 'setSleepTimer'), false);
});

test('music played while not connected is reported with when it last played, once', async () => {
  const h = bridgeHarness({ online: false, engine: fakeEngine({ queue: songs(['a']), index: 0, track: songs(['a'])[0] }) });
  h.bridge.viewed({ serverNowMs: Date.now() + 5000 });
  h.engine.set({ playing: true });
  h.bridge.changed(h.engine.getSnapshot());
  assert.equal(h.published.length, 0);
  h.setOnline(true);
  h.bridge.connected();
  const first = h.published[0];
  assert.equal(first.playedOffline, true);
  assert.ok(Math.abs(first.playedOfflineAtServerMs - (Date.now() + 5000)) < 2000);
  await flush();
  h.engine.set({ playing: false });
  h.bridge.changed(h.engine.getSnapshot());
  assert.equal(h.published.at(-1).playedOffline, undefined);
});

test('the queue is saved every 15 seconds while this browser plays and Connect is not online, and only then', async () => {
  const h = bridgeHarness({ online: false, engine: fakeEngine({ queue: songs(['a']), index: 0, track: songs(['a'])[0] }) });
  const saves = () => h.engine.calls.filter(c => c[0] === 'saveQueueNow').length;
  await h.clock.advance(C.FLOOR_SAVE_MS * 2);
  assert.equal(saves(), 0, 'nothing while paused');
  h.engine.set({ playing: true });
  h.bridge.changed(h.engine.getSnapshot());
  await h.clock.advance(C.FLOOR_SAVE_MS * 2);
  assert.equal(saves(), 2);
  h.setOnline(true);
  h.bridge.connected();
  await h.clock.advance(C.FLOOR_SAVE_MS * 2);
  assert.equal(saves(), 2);
});

test('only a move waits for sound; other starts keep their short answer', async () => {
  const h = bridgeHarness({ engine: fakeEngine({ queue: songs(['a']), index: 0, track: songs(['a'])[0] }) });
  let played = null;
  h.bridge.apply({ commandId: 'p1', action: { type: 'play' } }).then(a => { played = a; });
  await h.clock.advance(C.COMMAND_WAIT_MS + 1);
  assert.equal(played?.ok, true);
  let moved = null;
  h.bridge.apply(move()).then(a => { moved = a; });
  await h.clock.advance(C.COMMAND_WAIT_MS + 1);
  assert.equal(moved, null, 'a move is not answered before it sounds');
});

test('a move that never sounds goes quiet and answers target_slow; one that sounds answers ok', async () => {
  const slow = bridgeHarness();
  let answer = null;
  slow.bridge.apply(move()).then(a => { answer = a; });
  await flush();
  slow.engine.set({ loading: true });
  await slow.clock.advance(C.START_WAIT_MS - 10);
  assert.equal(answer, null);
  await slow.clock.advance(20);
  assert.equal(answer.errorCode, 'target_slow');
  assert.deepEqual(slow.engine.calls.map(c => c[0]).filter(c => c !== 'updateTrackMetadata'), ['adoptQueue', 'dropQueue']);

  const quick = bridgeHarness();
  const ok = quick.bridge.apply(move());
  await flush();
  quick.engine.set({ playing: true, loading: true, currentTime: 30 });
  await quick.clock.advance(200);
  quick.engine.set({ currentTime: 35 });
  await quick.clock.advance(100);
  assert.equal(quick.sounds.length, 0, 'a seek landing is not sound');
  await playFor(quick, 200, { from: 35 });
  assert.equal((await ok).ok, true);
  assert.equal(quick.engine.calls.some(c => c[0] === 'dropQueue'), false);
});

test('a person\'s play during the wait answers superseded and stops nothing; a second move supersedes the first', async () => {
  const h = bridgeHarness();
  const first = h.bridge.apply(move());
  await flush();
  h.bridge.personPlayed({ newList: true });
  assert.equal((await first).errorCode, 'superseded');
  assert.equal(h.engine.calls.some(c => c[0] === 'dropQueue'), false);

  const a = h.bridge.apply(move({ positionMs: 1000 }));
  await flush();
  const b = h.bridge.apply({ ...move(), commandId: 'm2' });
  assert.equal((await a).errorCode, 'superseded');
  await playFor(h, 300, { from: 30 });
  assert.equal((await b).ok, true);
});

test('a lookup held past the deadline answers target_slow, and when it lands nothing starts', async () => {
  let release;
  const gate = new Promise(resolve => { release = resolve; });
  const h = bridgeHarness({ stations: () => gate });
  let answer = null;
  h.bridge.apply(move({ radioStationId: 'st1', queueTrackIds: [] })).then(a => { answer = a; });
  await h.clock.advance(C.START_WAIT_MS + 10);
  assert.equal(answer.errorCode, 'target_slow');
  release({ id: 'st1', name: 'Jazz', streamUrl: 'http://x' });
  await flush();
  assert.deepEqual(h.engine.calls, []);
});

test('a backstop pause for another move stops nothing; one for this move stops it', async () => {
  const h = bridgeHarness();
  const answer = h.bridge.apply(move());
  await flush();
  await h.bridge.apply({ commandId: 'b1', action: { type: 'pauseSystem', reason: 'transfer_expired', commandId: 'other' } });
  assert.equal(h.engine.calls.some(c => c[0] === 'dropQueue' || c[0] === 'pause'), false);
  await h.bridge.apply({ commandId: 'b2', action: { type: 'pauseSystem', reason: 'transfer_expired', commandId: 'm1' } });
  assert.equal(h.engine.calls.some(c => c[0] === 'dropQueue'), true);
  assert.equal((await answer).ok, false);
});

test('a backstop pause, with or without a move id, never touches a start planned here', async () => {
  const h = bridgeHarness();
  const started = h.bridge.startLocal({ type: 'loadTransfer', queueTrackIds: ['x'], queueTracks: [{ index: 0, trackId: 'x', title: 'X' }], startIndex: 0, positionMs: 0, play: true, positionAtServerMs: null });
  await flush();
  h.engine.set({ queue: songs(['x']), index: 0, track: songs(['x'])[0], playing: true, currentTime: 0 });
  await h.bridge.apply({ commandId: 'b1', action: { type: 'pauseSystem', reason: 'transfer_expired', byDeviceName: 'PC' } });
  await h.bridge.apply({ commandId: 'b2', action: { type: 'pauseSystem', reason: 'transfer_expired', commandId: '' } });
  await h.bridge.apply({ commandId: 'b3', action: { type: 'pauseSystem', reason: 'transfer_expired', commandId: 'm1' } });
  assert.equal(h.engine.calls.some(c => c[0] === 'dropQueue' || c[0] === 'pause'), false);
  assert.equal(h.bridge.starting(), true);
  await playFor(h, 200, { from: 0 });
  assert.equal((await started).ok, true);
});

test('a move starts where the source is now, and a leftover over 0.75 s is seeked once after sound', async () => {
  const h = bridgeHarness();
  const answer = h.bridge.apply(move({ positionMs: 30000, positionAtServerMs: 900 }));
  await flush();
  const adopt = h.engine.calls.find(c => c[0] === 'adoptQueue');
  assert.equal(adopt[3].startAt, 30.1);
  await playFor(h, 200, { from: 10 });
  assert.equal((await answer).ok, true);
  const seeks = h.engine.calls.filter(c => c[0] === 'seek');
  assert.equal(seeks.length, 1);
  assert.ok(Math.abs(seeks[0][1] - 30.35) < 0.2);

  const near = bridgeHarness();
  const fine = near.bridge.apply(move({ positionMs: 30000, positionAtServerMs: 1000 }));
  await flush();
  await playFor(near, 200, { from: 30 });
  assert.equal((await fine).ok, true);
  assert.equal(near.engine.calls.some(c => c[0] === 'seek'), false);
});

test('a radio move answers once the station has played steadily for 300 ms, though radio never ticks', async () => {
  const h = bridgeHarness();
  let answer = null;
  h.bridge.apply(move({ radioStationId: 'st1', queueTrackIds: [] })).then(a => { answer = a; });
  await flush();
  assert.deepEqual(h.engine.calls.map(c => c[0]), ['playRadio']);
  h.engine.set({ activeRadio: { name: 'Jazz' }, playing: true, loading: true, currentTime: 0 });
  await h.clock.advance(400);
  assert.equal(answer, null);
  h.engine.set({ loading: false });
  await h.clock.advance(250);
  assert.equal(answer, null);
  await h.clock.advance(100);
  assert.equal(answer?.ok, true);
});

const slowMove = (extra = {}) => move({ giveUpAtServerMs: 31300, ...extra });

test('aSlowButProgressingStartIsNotGivenUp: twelve seconds of loading, then sound, answers ok with nothing stopped', async () => {
  const h = bridgeHarness();
  let answer = null;
  h.bridge.apply(slowMove()).then(a => { answer = a; });
  await flush();
  h.engine.set({ loading: true });
  await h.clock.advance(12000);
  assert.equal(answer, null, 'a start still loading is waited on');
  await playFor(h, 300, { from: 30 });
  assert.equal(answer?.ok, true);
  assert.equal(h.engine.calls.some(c => c[0] === 'dropQueue'), false);
  assert.deepEqual(h.ended, ['ok']);
});

test('anIdlePlayerFailsIn2s: a player given the song that neither loads nor plays fails in two seconds, and a deck error fails at once', async () => {
  const h = bridgeHarness();
  let answer = null;
  h.bridge.apply(slowMove()).then(a => { answer = a; });
  await h.clock.advance(1950);
  assert.equal(answer, null);
  await h.clock.advance(100);
  assert.equal(answer?.errorCode, 'not_playable');

  const engine = fakeEngine();
  engine.soundProbe = () => ({ playing: false, loading: false, radio: false, positionMs: 0, durationMs: 0, failed: true });
  const broken = bridgeHarness({ engine });
  let failed = null;
  broken.bridge.apply(slowMove()).then(a => { failed = a; });
  await flush();
  assert.equal(failed?.errorCode, 'not_playable', 'a player error ends the start without waiting');
});

test('aStartStillLoadingIsNotGivenUpAt29_9sAndIsAt30s: a move gives up 300 ms before the hub does, a plan started here 30 s after it began', async () => {
  const h = bridgeHarness();
  let answer = null;
  h.bridge.apply(slowMove()).then(a => { answer = a; });
  await flush();
  h.engine.set({ loading: true });
  await h.clock.advance(29900);
  assert.equal(answer, null);
  await h.clock.advance(100);
  assert.equal(answer?.errorCode, 'target_slow');
  assert.equal(h.engine.calls.some(c => c[0] === 'dropQueue'), true);

  const here = bridgeHarness();
  let local = null;
  here.bridge.startLocal({ type: 'loadTransfer', queueTrackIds: ['x'], queueTracks: [{ index: 0, trackId: 'x', title: 'X' }], startIndex: 0, positionMs: 0, play: true, positionAtServerMs: null }).then(a => { local = a; });
  await flush();
  here.engine.set({ loading: true });
  await here.clock.advance(29900);
  assert.equal(local, null);
  await here.clock.advance(100);
  assert.equal(local?.errorCode, 'target_slow');
  assert.equal(here.pings.length, 0, 'a plan started here sends no progress');
});

test('progressAcksEvery2sWhileWaiting: a move with a give-up time says it is still starting at once and every two seconds until it sounds', async () => {
  const h = bridgeHarness();
  const answer = h.bridge.apply(slowMove());
  await flush();
  h.engine.set({ loading: true });
  assert.deepEqual(h.pings.map(p => p.at), [0]);
  assert.deepEqual([h.pings[0].commandId, h.pings[0].fromDeviceId], ['m1', 'pc']);
  await h.clock.advance(6000);
  assert.deepEqual(h.pings.map(p => p.at), [0, 2000, 4000, 6000]);
  await playFor(h, 300, { from: 30 });
  assert.equal((await answer).ok, true);
  const sent = h.pings.length;
  await h.clock.advance(10000);
  assert.equal(h.pings.length, sent, 'no progress after sound');
});

test('aMoveWithoutGiveUpAtKeepsTheOldBound: a move from an older server gives up at its six-second bound and sends no progress', async () => {
  const h = bridgeHarness();
  let answer = null;
  h.bridge.apply(move()).then(a => { answer = a; });
  await flush();
  h.engine.set({ loading: true });
  await h.clock.advance(5990);
  assert.equal(answer, null);
  await h.clock.advance(20);
  assert.equal(answer?.errorCode, 'target_slow');
  assert.equal(h.pings.length, 0);
});

test('aStartFirstPlayingAfter8sIsNotAnExplicitPlay: a move that first plays after eight seconds is never reported as pressing play here; other remote starts keep eight', async () => {
  const h = bridgeHarness();
  h.bridge.connected();
  h.bridge.apply(slowMove());
  await flush();
  h.engine.set({ loading: true });
  await h.clock.advance(9000);
  h.engine.set({ playing: true, loading: false, currentTime: 30 });
  h.bridge.changed(h.engine.getSnapshot());
  assert.equal(h.published.at(-1).playing, true);
  assert.equal(h.published.at(-1).explicitPlay, false);

  const other = bridgeHarness({ engine: fakeEngine({ queue: songs(['a']), index: 0, track: songs(['a'])[0] }) });
  other.bridge.connected();
  other.bridge.apply({ commandId: 'p1', action: { type: 'play' } });
  await other.clock.advance(9000);
  other.engine.set({ playing: true });
  other.bridge.changed(other.engine.getSnapshot());
  assert.equal(other.published.at(-1).explicitPlay, true);
});

test('aPersonsPlayDuringASlowLookupIsReportedExplicit: a person\'s play while a move looks up its station is pressing play here', async () => {
  let release;
  const gate = new Promise(resolve => { release = resolve; });
  const h = bridgeHarness({ stations: () => gate, engine: fakeEngine({ queue: songs(['a']), index: 0, track: songs(['a'])[0] }) });
  h.bridge.connected();
  const answer = h.bridge.apply(slowMove({ radioStationId: 'st1', queueTrackIds: [] }));
  await h.clock.advance(3000);
  h.bridge.personPlayed({ newList: false });
  h.engine.set({ playing: true });
  h.bridge.changed(h.engine.getSnapshot());
  assert.equal(h.published.at(-1).explicitPlay, true);
  assert.equal((await answer).errorCode, 'superseded');
  release({ id: 'st1', name: 'Jazz', streamUrl: 'http://x' });
  await flush();
  assert.equal(h.engine.calls.some(c => c[0] === 'playRadio'), false);
});

test('aProgressReplyAfterSoundStopsNothing: transfer_expired stops a start still loading, never one that sounded; unknown_command is ignored', async () => {
  let release;
  const gate = new Promise(resolve => { release = resolve; });
  let first = true;
  const sounded = bridgeHarness({ progress: () => {
    if (!first) return Promise.resolve({ ok: true });
    first = false;
    return gate;
  } });
  const answer = sounded.bridge.apply(slowMove());
  await flush();
  await playFor(sounded, 300, { from: 30 });
  assert.equal((await answer).ok, true);
  release({ ok: false, errorCode: 'transfer_expired' });
  await flush();
  assert.equal(sounded.engine.calls.some(c => c[0] === 'dropQueue' || c[0] === 'pause'), false);

  const loading = bridgeHarness({ progress: () => Promise.resolve({ ok: false, errorCode: 'transfer_expired' }) });
  let stopped = null;
  loading.bridge.apply(slowMove()).then(a => { stopped = a; });
  await flush();
  assert.equal(loading.engine.calls.some(c => c[0] === 'dropQueue'), true);
  assert.equal(stopped?.ok, false);

  const unknown = bridgeHarness({ progress: () => Promise.resolve({ ok: false, errorCode: 'unknown_command' }) });
  const kept = unknown.bridge.apply(slowMove());
  await flush();
  unknown.engine.set({ loading: true });
  await unknown.clock.advance(4000);
  assert.equal(unknown.engine.calls.some(c => c[0] === 'dropQueue'), false);
  await playFor(unknown, 300, { from: 30 });
  assert.equal((await kept).ok, true);
});

test('Cancel stops a start in flight here, answers superseded and clears the remote-start mark at once', async () => {
  const h = bridgeHarness();
  h.bridge.connected();
  const answer = h.bridge.apply(slowMove());
  await flush();
  h.engine.set({ loading: true });
  assert.deepEqual(h.began, [['m1', 'pc']]);
  h.bridge.cancelStart();
  assert.equal((await answer).errorCode, 'superseded');
  assert.equal(h.engine.calls.some(c => c[0] === 'dropQueue'), true);
  assert.deepEqual(h.ended, ['superseded']);
  h.engine.set({ queue: songs(['x']), index: 0, track: songs(['x'])[0], playing: true });
  h.bridge.changed(h.engine.getSnapshot());
  assert.equal(h.published.at(-1).explicitPlay, true);
});

test('a progress ack goes out as an ack with progress, and its unknown_command answer never claims the music', async () => {
  let claims = 0;
  const h = harness({ onUnknownTransfer: () => { claims += 1; }, answers: { octoConnectAck: { ok: false, errorCode: 'unknown_command' } } });
  assert.equal(typeof h.connect.progress, 'function');
  const reply = await h.connect.progress('m1', 'pc');
  const sent = h.posts.find(p => p.endpoint === 'octoConnectAck');
  assert.deepEqual(plain(sent.body), { commandId: 'm1', fromDeviceId: 'pc', progress: true });
  assert.equal(reply.errorCode, 'unknown_command');
  assert.equal(claims, 0);
});

function lostRig({ status = 'online', stopReason = '' } = {}) {
  const clock = fakeClock();
  const state = { status, stopReason };
  let view = {
    selfDeviceId: 'me',
    selfBaseDeviceId: 'x_me',
    devices: [{ deviceId: 'pc', baseDeviceId: 'x_pc', name: 'PC', playing: true, current: { trackId: 's1', durationMs: 200000 } }],
    places: [{ baseDeviceId: 'x_pc', deviceId: 'pc', name: 'PC', live: true, playing: true, positionMs: 50000, current: { trackId: 's1', title: 'Nightcall' } }],
    anchors: new Map(),
  };
  const changes = [];
  const remote = C.createRemote({
    connect: { getView: () => view, getStatus: () => state.status, getStopReason: () => state.stopReason, monoNow: clock.now, command: async () => ({ ok: true }) },
    timers: clock,
    onChange: info => changes.push(info || {}),
  });
  remote.control('pc');
  remote.snapshot();
  return { clock, state, remote, changes, setView(next) { view = { ...view, ...next }; remote.viewChanged(); } };
}

test('losing the controlled device offers Play here at the place the server kept for it', () => {
  const r = lostRig();
  r.setView({ devices: [], places: [{ baseDeviceId: 'x_pc', deviceId: null, name: 'PC', live: false, playing: false, positionMs: 61000, current: { trackId: 's1', title: 'Nightcall' } }] });
  assert.equal(r.remote.targetId(), null);
  const lost = r.changes.at(-1);
  assert.equal(lost.lost, true);
  assert.deepEqual(plain(lost.change), { base: 'x_pc', deviceId: 'pc', name: 'PC', trackId: 's1', title: 'Nightcall', positionMs: 61000 });
});

test('this browser\'s own drop or sign-out never says the controlled device was lost', async () => {
  const drop = lostRig();
  drop.state.status = 'offline';
  drop.setView({ devices: [], places: null });
  await drop.clock.advance(C.LOST_AFTER_MS * 2);
  assert.equal(drop.remote.targetId(), 'pc');
  assert.equal(drop.changes.some(c => c.lost), false);

  const revoked = lostRig();
  revoked.state.status = 'stopped';
  revoked.state.stopReason = 'revoked';
  revoked.setView({ devices: [], places: null });
  await revoked.clock.advance(C.LOST_AFTER_MS * 2);
  assert.equal(revoked.remote.targetId(), null);
  assert.equal(revoked.changes.some(c => c.lost), false);
});

test('Play separately sends explicitPlay false on play, reconnect, and claimPlayback, and avoids stale catch-up pause', async () => {
  let pauseElsewhere = false;
  const engine = fakeEngine({ queue: songs(['a']), index: 0, track: songs(['a'])[0], playing: false });
  const published = [];
  const notices = [];
  let online = true;
  const connect = {
    isOnline: () => online,
    publish: async body => { published.push(body); return { ok: true }; },
  };
  const bridge = C.createBridge({
    connect,
    engine,
    client: {},
    identity: { name: 'Browser' },
    settings: { enabled: () => true, pauseWhenElsewhere: () => pauseElsewhere },
    onNotice: (msg, info) => notices.push({ msg, info }),
    timers: fakeClock(),
  });

  // Normal local play while Play separately is ON sends explicitPlay: false.
  engine.set({ playing: true });
  bridge.changed(engine.getSnapshot());
  assert.equal(published.at(-1).explicitPlay, false);

  // Offline play start followed by reconnect while Play separately is ON sends explicitPlay: false.
  online = false;
  engine.set({ playing: false });
  bridge.changed(engine.getSnapshot());
  engine.set({ playing: true });
  bridge.changed(engine.getSnapshot());
  online = true;
  bridge.connected();
  assert.equal(published.at(-1).explicitPlay, false);

  // claimPlayback (taking an offline Earlier place) skips explicitPlay and leaves claim unset while Play separately is ON.
  const countBeforeClaim = published.length;
  bridge.claimPlayback();
  assert.equal(published.length, countBeforeClaim, 'claimPlayback does not publish while Play separately is ON');
  engine.set({ playing: false });
  bridge.changed(engine.getSnapshot());
  bridge.claimPlayback();
  pauseElsewhere = true;
  bridge.connected();
  assert.equal(published.at(-1).explicitPlay, false, 'no stale claim leaks after turning Play separately OFF');
  pauseElsewhere = false;
  engine.set({ playing: true });
  bridge.changed(engine.getSnapshot());
  assert.equal(published.at(-1).explicitPlay, false);

  // Incoming playing_elsewhere is ignored, while explicit transfer still pauses.
  await bridge.apply({ commandId: 's1', action: { type: 'pauseSystem', reason: 'playing_elsewhere', byDeviceName: 'PC' } });
  assert.equal(engine.getSnapshot().playing, true);
  assert.equal(notices.length, 0);

  // Observing another device become active while Play separately is ON advances selfActiveRevision,
  // so turning Play separately OFF later does not retroactively pause on that same revision.
  bridge.viewed({ full: true, selfDeviceId: 'me', activeDeviceId: 'me', activeRevision: 5, devices: [] });
  bridge.viewed({ full: false, selfDeviceId: 'me', activeDeviceId: 'pc', activeRevision: 6, devices: [{ deviceId: 'pc', name: 'PC' }] });
  pauseElsewhere = true;
  bridge.viewed({ full: true, selfDeviceId: 'me', activeDeviceId: 'pc', activeRevision: 6, devices: [{ deviceId: 'pc', name: 'PC' }] });
  assert.equal(engine.getSnapshot().playing, true, 'already-seen revision does not retroactively pause');

  // A new play elsewhere (higher revision) now pauses once Play separately is OFF.
  bridge.viewed({ full: true, selfDeviceId: 'me', activeDeviceId: 'pc', activeRevision: 7, devices: [{ deviceId: 'pc', name: 'PC' }] });
  assert.equal(engine.getSnapshot().playing, false);
  assert.equal(notices.at(-1).info.kind, 'elsewhere');

  // Explicit transfer still pauses even when Play separately is ON.
  pauseElsewhere = false;
  engine.set({ playing: true });
  await bridge.apply({ commandId: 's2', fromDeviceId: 'pc', action: { type: 'pauseSystem', reason: 'transferred', byDeviceName: 'PC' } });
  assert.equal(engine.getSnapshot().playing, false);
});
