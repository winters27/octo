// The strip's offer in the web player (connect-ui.js): the shared derive cases the apps pin by
// the same sha256, the words table against the apps' English, the per-account cache and
// dismissals, and the tap that takes the music here:
//   node --test wwwroot/player/tests/connect-offers.test.mjs

import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const read = rel => readFileSync(new URL(rel, import.meta.url));
const sandbox = { window: {} };
vm.createContext(sandbox);
vm.runInContext(read('../connect-ui.js').toString('utf8'), sandbox);
const U = sandbox.window.OctoConnectUi;

const OFFERS_SHA256 = 'a5491b47c41fd6b622efa8c0868fdb333007e7968e1545c130357234a1db1870';
const plain = value => JSON.parse(JSON.stringify(value));

function memoryStore(entries = []) {
  const map = new Map(entries);
  return {
    map,
    getItem: k => (map.has(k) ? map.get(k) : null),
    setItem: (k, v) => map.set(k, String(v)),
    removeItem: k => map.delete(k),
  };
}

function fakeClock(start = 1800000000000) {
  let now = start;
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
  };
}

async function flush() {
  for (let i = 0; i < 10; i += 1) await new Promise(resolve => setImmediate(resolve));
}

test('the shared cases are the apps\' file byte for byte, and every case derives the offer it names', () => {
  const bytes = read('./fixtures/connect-offers.json');
  assert.equal(createHash('sha256').update(bytes).digest('hex'), OFFERS_SHA256);
  assert.equal(bytes.includes(13), false, 'the copy keeps LF line endings');
  const file = JSON.parse(bytes.toString('utf8'));
  assert.ok(file.cases.length >= 40);
  for (const { name, input, expect } of file.cases) {
    const got = plain(U.deriveOffer(input));
    assert.equal(got.kind, expect.kind, name);
    if ('name' in expect) assert.equal(got.name, expect.name, name);
    if ('base' in expect) assert.equal(got.kind === 'lost' ? got.lost.base : got.place.baseDeviceId, expect.base, name);
    if ('playHere' in expect) assert.equal(got.playHere, expect.playHere, name);
    if ('session' in expect) assert.equal(got.place.session, expect.session, name);
    if ('ageMs' in expect) assert.equal(got.ageMs, expect.ageMs, name);
    if ('changedMs' in expect) assert.equal(got.saved.changedMs, expect.changedMs, name);
  }
});

test('every word the strip shows is the apps\' English for the same key', () => {
  const english = JSON.parse(read('./fixtures/connect-words.en.json').toString('utf8'));
  for (const [key, value] of Object.entries(U.WORDS)) assert.equal(value, english[key], key);
  assert.equal(U.words('connect.song_at', { song: 'Nightcall', place: U.placeText(134000) }), 'Nightcall · 2:14 in');
  assert.equal(U.placeText(3723000), '1:02:03');
  assert.equal(U.ageText(30000), 'Just now');
  assert.equal(U.ageText(5 * 60000), '5 min ago');
  assert.equal(U.ageText(2 * 3600000), '2 hr ago');
  assert.equal(U.ageText(30 * 3600000), 'Yesterday');
  assert.equal(U.ageText(3 * 86400000), '3 days ago');
  assert.equal(U.offerNoticeKey('target_slow'), 'connect.err_target_slow_here');
  assert.equal(U.offerNoticeKey('unreachable'), 'connect.cant_reach');
  assert.equal(U.offerNoticeKey('no_place'), 'connect.err_no_place');
  assert.equal(U.words('connect.starting_here'), 'Still starting here...');
  assert.equal(U.words('connect.starting_on', { device: 'Kitchen' }), 'Still starting on Kitchen...');
  assert.equal(U.words('action.cancel'), 'Cancel');
});

test('an account\'s files are named by the FNV-1a hash of its server and user name', () => {
  assert.equal(U.fnv1a(''), '811c9dc5');
  assert.equal(U.fnv1a('a'), 'e40c292c');
  assert.equal(U.fnv1a('foobar'), 'bf9cf968');
  const local = memoryStore();
  const mine = U.createOfferStore(local, 'https://music.example', 'sam');
  const theirs = U.createOfferStore(local, 'https://music.example', 'alex');
  assert.notEqual(mine.cacheKey, theirs.cacheKey);
  assert.equal(mine.cacheKey, `connect-places-${U.fnv1a('https://music.example|sam')}`);
  local.setItem(mine.cacheKey, '{not json');
  assert.equal(mine.readCache(), null, 'an unreadable cache is missing');
  local.setItem(mine.cacheKey, JSON.stringify({ serverNowMs: 1, deviceWallMs: 1, selfBase: 'x', places: [] }));
  assert.equal(mine.readCache(), null, 'an empty cache is missing');
});

const pc = (extra = {}) => ({
  baseDeviceId: 'x_pc',
  deviceId: 'c_pc',
  name: 'Home PC',
  platform: 'windows',
  live: true,
  playing: true,
  session: 1799990000000,
  playedAtServerMs: 1799999999000,
  positionMs: 134000,
  positionAtServerMs: 1799999999000,
  current: { trackId: 's1', title: 'Nightcall', artist: 'Kavinsky' },
  queueCount: 52,
  ...extra,
});

function rig({ local = memoryStore(), hasPlaces = true, replies = [], boot = false } = {}) {
  const clock = fakeClock();
  let status = 'connecting';
  let stopReason = '';
  let drops = 0;
  let view = { selfDeviceId: 'c_me', selfBaseDeviceId: 'x_me', serverNowMs: clock.now(), devices: [], places: null };
  const takes = [];
  const waits = [];
  const local_ = [];
  let abandoned = 0;
  let reconnects = 0;
  let onReconnect = null;
  const connect = {
    getStatus: () => status,
    getStopReason: () => stopReason,
    getView: () => view,
    drops: () => drops,
    reconnect: () => {
      reconnects += 1;
      onReconnect?.();
    },
    waitOnline: (ms, before) => new Promise(resolve => {
      if (status === 'online') return resolve(true);
      if (drops > before) return resolve(false);
      waits.push(resolve);
      clock.setTimeout(() => resolve(false), ms);
      return null;
    }),
    takeHere: (base, trackId) => new Promise(resolve => takes.push({ base, trackId, resolve })),
    transfer: async () => ({ ok: true }),
    cancelSelfMoves: () => {},
  };
  const offers = U.createOffers({
    connect,
    now: clock.now,
    timers: clock,
    capabilities: () => ({ canReceivePlayback: true }),
    startLocal: async action => {
      local_.push(action);
      return { ok: true };
    },
    abandonStart: () => { abandoned += 1; },
  });
  const store = U.createOfferStore(local, 'https://music.example', 'sam');
  if (boot) {
    offers.setAccount(store);
    offers.setConnect(true, Boolean(store.readCache()));
  } else {
    offers.setConnect(true, hasPlaces);
    offers.setAccount(store);
  }
  for (const reply of replies) takes.push(reply);
  return {
    clock,
    offers,
    store,
    local,
    takes,
    localStarts: local_,
    abandoned: () => abandoned,
    reconnects: () => reconnects,
    onReconnect: fn => { onReconnect = fn; },
    online(places, extra = {}) {
      status = 'online';
      view = { ...view, serverNowMs: clock.now(), places, ...extra };
      offers.viewed(view);
      for (const resolve of waits.splice(0)) resolve(true);
    },
    drop() {
      status = 'offline';
      drops += 1;
      offers.statusChanged('offline');
      for (const resolve of waits.splice(0)) resolve(false);
    },
    setStatus(next) {
      status = next;
      offers.statusChanged(next);
    },
    revoke() {
      status = 'stopped';
      stopReason = 'revoked';
      offers.statusChanged('stopped');
    },
  };
}

test('the status the strip reads: online, connecting, and every other state as not online', () => {
  const r = rig();
  r.setStatus('connecting');
  assert.equal(r.offers.input().status, 'connecting');
  r.setStatus('stopped');
  assert.equal(r.offers.input().status, 'offline');
  r.setStatus('off');
  assert.equal(r.offers.input().status, 'offline');
  r.online([]);
  assert.equal(r.offers.input().status, 'online');
  r.offers.setConnect(false, true);
  assert.equal(r.offers.input().connect, 'off');
});

test('cached rows show before Connect is online, as not live, and the cache is per account and deleted with it', async () => {
  const local = memoryStore();
  const first = rig({ local });
  first.online([pc()]);
  assert.equal(first.offers.offer().kind, 'playing');
  const cache = JSON.parse(local.getItem(first.store.cacheKey));
  assert.equal(cache.selfBase, 'x_me');
  assert.equal(cache.places[0].baseDeviceId, 'x_pc');

  const again = rig({ local });
  assert.equal(again.offers.offer().kind, 'playing', 'a cache heard moments ago shows at once, still live inside the blip');
  await again.clock.advance(60000);
  const later = again.offers.offer();
  assert.equal(later.kind, 'last_played');
  assert.equal(later.place.baseDeviceId, 'x_pc');

  const other = U.createOfferStore(local, 'https://music.example', 'alex');
  again.offers.setAccount(other);
  assert.equal(again.offers.offer().kind, 'none');
  again.offers.forget(other);
  again.offers.setAccount(again.store);
  assert.equal(again.offers.offer().kind, 'last_played');
  again.offers.forget(again.store);
  assert.equal(local.getItem(again.store.cacheKey), null);
  assert.equal(local.getItem(again.store.dismissedKey), null);
  assert.equal(again.offers.offer().kind, 'none');
});

test('at boot the cache shows before the server lists what it offers, as last played, and a tap offline says the server can\'t be reached', async () => {
  const appSrc = read('../app.js').toString('utf8');
  const boot = appSrc.slice(appSrc.indexOf('async function bootSession()'), appSrc.indexOf('await client.ping();'));
  assert.match(boot, /const placesStore = connectStore\(\);\s*if \(placesStore\) \{\s*connectOffers\.setAccount\(placesStore\);\s*connectOffers\.setConnect\(connectSettings\.enabled, Boolean\(placesStore\.readCache\(\)\)\);\s*\}/);

  const local = memoryStore();
  rig({ local }).online([pc()]);
  const r = rig({ local, boot: true });
  r.setStatus('off');
  await r.clock.advance(60000);
  const shown = r.offers.offer();
  assert.equal(shown.kind, 'last_played');
  assert.equal(U.words('connect.last_played_on', { device: shown.place.name }), 'Last played on Home PC');
  const tapped = r.offers.tap();
  await r.clock.advance(U.OFFER_RULES.TAP_WAIT_MS);
  assert.equal(await tapped, false);
  assert.equal(r.offers.notice().code, 'cant_reach');
  assert.equal(r.takes.length, 0);
});

test('a revoked device stops offering the music it last saw', () => {
  const r = rig();
  r.online([pc()]);
  assert.equal(r.offers.offer().kind, 'playing');
  r.revoke();
  assert.equal(r.offers.input().connect, 'off');
  assert.equal(r.offers.input().held, null);
  assert.equal(r.offers.offer().kind, 'none');
  assert.equal(r.offers.earlier().length, 0);
});

test('a server without places deletes the cache; places unavailable keeps it', () => {
  const local = memoryStore();
  const r = rig({ local });
  r.online([pc()]);
  assert.ok(local.getItem(r.store.cacheKey));
  r.online(null, { placesUnavailable: true });
  assert.ok(local.getItem(r.store.cacheKey), 'one event without places never deletes the cache');
  assert.equal(r.offers.offer().kind, 'playing');
  r.offers.setConnect(true, false);
  assert.equal(local.getItem(r.store.cacheKey), null);
});

test('the cache is not written again when only a live row\'s position moved', () => {
  const local = memoryStore();
  const r = rig({ local });
  let writes = 0;
  const setItem = local.setItem;
  local.setItem = (k, v) => {
    if (k === r.store.cacheKey) writes += 1;
    setItem(k, v);
  };
  r.online([pc()]);
  r.online([pc({ positionMs: 150000, positionAtServerMs: 1800000001000, playedAtServerMs: 1800000001000 })]);
  assert.equal(writes, 1);
  r.online([pc({ current: { trackId: 's2', title: 'Odd Look' } })]);
  assert.equal(writes, 2);
});

test('Not now hides the listening session through song changes, kept for the account, and a new session shows again', () => {
  const local = memoryStore();
  const r = rig({ local });
  r.online([pc()]);
  r.offers.notNow();
  assert.equal(r.offers.offer().kind, 'none');
  r.online([pc({ current: { trackId: 's2', title: 'Odd Look' } })]);
  assert.equal(r.offers.offer().kind, 'none');
  assert.deepEqual(JSON.parse(local.getItem(r.store.dismissedKey)), ['x_pc|1799990000000']);
  const reopened = rig({ local });
  reopened.online([pc()]);
  assert.equal(reopened.offers.offer().kind, 'none');
  reopened.online([pc({ session: 1799999000000 })]);
  assert.equal(reopened.offers.offer().kind, 'playing');
});

test('a tap while online takes the shown song here, and a move answered ends the strip', async () => {
  const r = rig();
  r.online([pc()]);
  const tapped = r.offers.tap();
  await flush();
  assert.equal(r.offers.offer().kind, 'moving');
  assert.equal(r.takes[0].base, 'x_pc');
  assert.equal(r.takes[0].trackId, 's1');
  r.takes[0].resolve({ ok: true, mode: 'moved' });
  assert.equal(await tapped, true);
  r.online([pc({ live: true, playing: false }), { ...pc(), baseDeviceId: 'x_me' }]);
  assert.equal(r.offers.offer().kind, 'paused');
});

test('a stored place answered as a plan starts here; a changed song plays nothing; a refusal says why', async () => {
  const r = rig();
  r.online([pc({ live: false, playing: false, deviceId: null })]);
  let tapped = r.offers.tap();
  await flush();
  r.takes[0].resolve({ ok: true, mode: 'local', action: { type: 'loadTransfer', queueTrackIds: ['s1'] } });
  assert.equal(await tapped, true);
  assert.equal(r.localStarts.length, 1);

  tapped = r.offers.tap();
  await flush();
  r.takes[1].resolve({ ok: false, errorCode: 'changed' });
  assert.equal(await tapped, false);
  assert.equal(r.offers.notice(), null);

  tapped = r.offers.tap();
  await flush();
  r.takes[2].resolve({ ok: false, errorCode: 'no_place' });
  assert.equal(await tapped, false);
  assert.equal(r.offers.notice().code, 'no_place');
  assert.equal(r.offers.notice().device, 'Home PC');
});

test('a tap while connecting waits for online and takes the same listening session at its fresh song', async () => {
  const r = rig();
  r.online([pc()]);
  r.drop();
  const tapped = r.offers.tap();
  await flush();
  assert.equal(r.reconnects(), 1);
  assert.equal(r.offers.offer().kind, 'moving');
  r.online([pc({ current: { trackId: 's2', title: 'Odd Look' } })]);
  await flush();
  assert.equal(r.takes.length, 1);
  assert.equal(r.takes[0].trackId, 's2');
  r.takes[0].resolve({ ok: true, mode: 'moved' });
  assert.equal(await tapped, true);
});

test('a tap while connecting plays nothing when the device started a new session or another device leads', async () => {
  const r = rig();
  r.online([pc()]);
  r.drop();
  let tapped = r.offers.tap();
  await flush();
  r.online([pc({ session: 1799999000000 })]);
  assert.equal(await tapped, false);
  assert.equal(r.takes.length, 0);
  assert.equal(r.offers.offer().kind, 'playing', 'the new strip shows');

  r.drop();
  tapped = r.offers.tap();
  await flush();
  r.online([{ ...pc(), baseDeviceId: 'x_tab', name: 'Tablet' }]);
  assert.equal(await tapped, false);
  assert.equal(r.takes.length, 0);
});

test('a tap while not online says the server can\'t be reached at once when the reconnect fails, or after five seconds, and never plays later', async () => {
  const r = rig();
  r.online([pc()]);
  r.drop();
  r.onReconnect(() => r.drop());
  let tapped = r.offers.tap();
  assert.equal(await tapped, false);
  assert.equal(r.offers.notice().code, 'cant_reach');

  r.onReconnect(null);
  tapped = r.offers.tap();
  await flush();
  assert.equal(r.offers.notice(), null);
  await r.clock.advance(U.OFFER_RULES.TAP_WAIT_MS);
  assert.equal(await tapped, false);
  assert.equal(r.offers.notice().code, 'cant_reach');
  r.online([pc()]);
  await r.clock.advance(1000);
  assert.equal(r.takes.length, 0, 'nothing plays later by itself');
});

test('a notice stays through a song change in the same session and clears when the offer changes or Connect comes online', async () => {
  const r = rig();
  const stored = pc({ live: false, playing: false, deviceId: null });
  r.online([stored]);
  const tapped = r.offers.tap();
  await flush();
  r.takes[0].resolve({ ok: false, errorCode: 'no_place' });
  assert.equal(await tapped, false);
  assert.equal(r.offers.notice().code, 'no_place');
  r.online([{ ...stored, current: { trackId: 's2', title: 'Odd Look' } }]);
  assert.equal(r.offers.notice().code, 'no_place', 'a new song in the same session keeps it');
  r.online([{ ...pc(), baseDeviceId: 'x_tv', name: 'TV', session: 5 }, stored]);
  assert.equal(r.offers.offer().kind, 'playing');
  assert.equal(r.offers.notice(), null, 'another device\'s music clears it');

  const offline = rig();
  offline.online([stored]);
  offline.drop();
  offline.onReconnect(() => offline.drop());
  assert.equal(await offline.offers.tap(), false);
  assert.equal(offline.offers.notice().code, 'cant_reach');
  offline.onReconnect(null);
  offline.online([stored]);
  assert.equal(offline.offers.offer().kind, 'last_played');
  assert.equal(offline.offers.notice(), null, 'Connect online again clears it');
});

test('a play here drops a take-here in flight and its late reply', async () => {
  const r = rig();
  r.online([pc({ live: false, playing: false, deviceId: null })]);
  const tapped = r.offers.tap();
  await flush();
  r.offers.personPlayed();
  r.takes[0].resolve({ ok: true, mode: 'local', action: { type: 'loadTransfer' } });
  assert.equal(await tapped, false);
  assert.equal(r.localStarts.length, 0);
  assert.equal(r.offers.offer().kind, 'last_played');
});

test('nothingStartedIn8sSaysCantReach: a take-here nothing answered in eight seconds says the server can\'t be reached and stops nothing', async () => {
  const r = rig();
  r.online([pc()]);
  r.offers.tap();
  await flush();
  await r.clock.advance(U.OFFER_RULES.MOVING_GIVE_UP_MS - 1);
  assert.equal(r.offers.offer().kind, 'moving');
  await r.clock.advance(1);
  assert.equal(r.abandoned(), 0, 'nothing had started here to stop');
  assert.equal(r.offers.notice().code, 'cant_reach');
  assert.equal(U.words(U.offerNoticeKey(r.offers.notice().code)), "Can't reach your server. Try again in a moment.");
  assert.notEqual(r.offers.offer().kind, 'moving');
});

test('a lost device offers Play here from its place, and clears when it is live again, after ten minutes, or on an account switch', async () => {
  const r = rig();
  r.online([pc({ live: false, playing: false })]);
  r.offers.lost({ base: 'x_pc', deviceId: 'c_pc', name: 'Home PC', trackId: 's1', title: 'Nightcall', positionMs: 61000 });
  assert.equal(r.offers.offer().kind, 'lost');
  assert.equal(r.offers.offer().playHere, true);
  r.online([pc()]);
  assert.equal(r.offers.offer().kind, 'playing', 'the base live again clears it');

  r.offers.lost({ base: 'x_pc', deviceId: 'c_pc', name: 'Home PC', trackId: null, title: null, positionMs: null });
  assert.equal(r.offers.offer().playHere, false);
  await r.clock.advance(U.OFFER_RULES.LOST_CLEAR_MS);
  assert.notEqual(r.offers.offer().kind, 'lost');

  r.offers.lost({ base: 'x_tv', deviceId: 'c_tv', name: 'TV', trackId: 's3', title: 'Genesis', positionMs: 1000 });
  r.offers.setAccount(U.createOfferStore(r.local, 'https://music.example', 'alex'));
  assert.notEqual(r.offers.offer().kind, 'lost');
});

test('Earlier lists every other install that is not live, newest first, and taking one sends its base', async () => {
  const r = rig();
  const tab = { ...pc(), baseDeviceId: 'x_tab', name: 'Tablet', live: false, playing: false, playedAtServerMs: 1799990000000 };
  const old = { ...tab, baseDeviceId: 'x_old', playedAtServerMs: 1700000000000 };
  r.online([pc(), tab, { ...tab, baseDeviceId: 'x_me' }, old]);
  assert.deepEqual(r.offers.earlier().map(p => p.baseDeviceId), ['x_tab']);
  r.offers.notNow();
  assert.deepEqual(r.offers.earlier().map(p => p.baseDeviceId), ['x_tab'], 'Not now never hides Earlier');
  r.offers.takeEarlier(tab);
  await flush();
  assert.equal(r.takes[0].base, 'x_tab');
});
