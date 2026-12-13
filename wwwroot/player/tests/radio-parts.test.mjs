// Octo's two-part radio in the web player: the adapter in subsonic.js and the engine's start.
//   node --test octo/wwwroot/player/tests/radio-parts.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const read = rel => readFileSync(new URL(rel, import.meta.url), 'utf8');

const sandbox = {
  window: {},
  TextEncoder,
  URLSearchParams,
  AbortController,
  Float32Array,
  setTimeout,
  clearTimeout,
  setInterval,
  clearInterval,
};
vm.createContext(sandbox);
for (const file of ['../prefs.js', '../dsp.js', '../subsonic.js', '../radio_mix.js', '../engine.js']) {
  vm.runInContext(read(file), sandbox);
}
const Prefs = sandbox.window.OctoPlayerPrefs;
const Sub = sandbox.window.OctoSubsonic;
const RadioMix = sandbox.window.OctoRadioMix;
const Eng = sandbox.window.OctoPlayerEngine;

function deferred() {
  let resolve;
  const promise = new Promise(r => { resolve = r; });
  return { promise, resolve };
}

async function until(what, done) {
  for (let turn = 0; turn < 5000; turn += 1) {
    if (done()) return;
    await new Promise(r => setImmediate(r));
  }
  assert.fail(`never happened: ${what}`);
}

function okResponse(payload = {}) {
  return { ok: true, status: 200, json: async () => ({ 'subsonic-response': { status: 'ok', version: '1.16.1', ...payload } }) };
}

function failedResponse(code) {
  return { ok: true, status: 200, json: async () => ({ 'subsonic-response': { status: 'failed', version: '1.16.1', error: { code, message: 'No such radio' } } }) };
}

function signedClient(fetchImpl, timers = null) {
  const store = new Map([
    ['octo.webplayer.session.v1', JSON.stringify({ mode: 'token', username: 'sam', token: 'tok', salt: 'salt' })],
  ]);
  const storage = {
    getItem: k => (store.has(k) ? store.get(k) : null),
    setItem: (k, v) => store.set(k, v),
    removeItem: k => store.delete(k),
  };
  return Sub.createClient({ fetchImpl, storage, baseOrigin: '', codecCaps: {}, timers });
}

const song = (id, extra = {}) => ({ id, title: id, artist: `A-${id}`, duration: 200, isExternal: false, ...extra });

function kindOf(url) {
  const u = new URL(String(url), 'http://octo.test');
  if (u.searchParams.get('octoFollowUp')) return 'followUp';
  if (u.searchParams.get('octoProgressive') === 'true') return 'start';
  return 'whole';
}

function radioServer({ start, followUp, whole, other = () => okResponse({}) }) {
  const seen = [];
  const fetchImpl = (url, init) => {
    const u = new URL(String(url), 'http://octo.test');
    if (!u.pathname.endsWith('/getSimilarSongs2')) return Promise.resolve(other(u, init));
    const kind = kindOf(url);
    seen.push({ kind, url: u, init });
    if (kind === 'followUp') return Promise.resolve(followUp(u, init));
    if (kind === 'start') return Promise.resolve(start(u, init));
    return Promise.resolve(whole(u, init));
  };
  return { seen, fetchImpl };
}

test('a radio start asks for two parts, hands over the first while the follow-up is on its way, and the rest never repeats it', { timeout: 10000 }, async () => {
  const answer = deferred();
  const asked = deferred();
  const { seen, fetchImpl } = radioServer({
    start: () => okResponse({ similarSongs2: { octoFollowUp: 'tok-1', song: [song('h1', { title: 'Halo', artist: 'Beyonce' })] } }),
    followUp: () => {
      asked.resolve();
      return answer.promise;
    },
    whole: () => okResponse({ similarSongs2: { song: [] } }),
  });
  const client = signedClient(fetchImpl);
  let heldWhenHanded = false;
  const rest = await client.radioInParts('seed', 100, {
    discoveryPercent: 50,
    progressive: true,
    first: async (songs, partial) => {
      assert.deepEqual(songs.map(s => s.id), ['h1']);
      assert.equal(partial, true);
      await asked.promise;
      heldWhenHanded = true;
      answer.resolve(okResponse({ similarSongs2: { song: [song('seed'), song('h1-copy', { title: ' halo ', artist: 'BEYONCE' }), song('r1'), song('r1')] } }));
    },
  });
  assert.equal(heldWhenHanded, true);
  assert.deepEqual(rest.map(s => s.id), ['r1']);
  assert.deepEqual(seen.map(s => s.kind), ['start', 'followUp']);
  assert.equal(seen[0].url.searchParams.get('octoMix'), 'client');
  assert.equal(seen[0].url.searchParams.get('id'), 'seed');
  assert.equal(seen[1].url.searchParams.get('octoFollowUp'), 'tok-1');
  assert.equal(seen[1].url.searchParams.get('id'), null);
});

test('an expired or empty follow-up falls back to one list without the first part', async () => {
  for (const followUp of [() => failedResponse(70), () => okResponse({ similarSongs2: { song: [] } })]) {
    const { seen, fetchImpl } = radioServer({
      start: () => okResponse({ similarSongs2: { octoFollowUp: 'tok-1', song: [song('h1')] } }),
      followUp,
      whole: () => okResponse({ similarSongs2: { song: [song('h1'), song('r1')] } }),
    });
    const rest = await signedClient(fetchImpl).radioInParts('seed', 100, { discoveryPercent: 50, progressive: true });
    assert.deepEqual(rest.map(s => s.id), ['r1']);
    assert.deepEqual(seen.map(s => s.kind), ['start', 'followUp', 'whole']);
    assert.equal(seen[2].url.searchParams.get('id'), 'seed');
    assert.equal(seen[2].url.searchParams.get('octoDiscovery'), '50');
  }
});

test('a dropped follow-up is claimed again with the same token', async () => {
  let claims = 0;
  const { seen, fetchImpl } = radioServer({
    start: () => okResponse({ similarSongs2: { octoFollowUp: 'tok-1', song: [song('h1')] } }),
    followUp: () => {
      claims += 1;
      if (claims === 1) throw new TypeError('network changed');
      return okResponse({ similarSongs2: { song: [song('r1')] } });
    },
    whole: () => okResponse({ similarSongs2: { song: [] } }),
  });
  const rest = await signedClient(fetchImpl).radioInParts('seed', 100, { progressive: true });
  assert.deepEqual(rest.map(s => s.id), ['r1']);
  assert.deepEqual(seen.map(s => s.kind), ['start', 'followUp', 'followUp']);
  assert.deepEqual(seen.slice(1).map(s => s.url.searchParams.get('octoFollowUp')), ['tok-1', 'tok-1']);
});

test('a follow-up that times out is not claimed again, it falls back to one list', async () => {
  const waits = [];
  const timers = {
    setTimeout: (fn, ms) => {
      waits.push(ms);
      return setImmediate(fn);
    },
    clearTimeout: id => clearImmediate(id),
  };
  let claims = 0;
  const server = radioServer({
    start: () => okResponse({ similarSongs2: { octoFollowUp: 'tok-1', song: [song('h1')] } }),
    followUp: (_u, init) => {
      claims += 1;
      return new Promise((_resolve, reject) => {
        init.signal.addEventListener('abort', () => reject(Object.assign(new Error('aborted'), { name: 'AbortError' })), { once: true });
      });
    },
    whole: () => okResponse({ similarSongs2: { song: [song('r1')] } }),
  });
  const rest = await signedClient(server.fetchImpl, timers).radioInParts('seed', 100, { progressive: true });
  assert.deepEqual([...rest.map(s => s.id)], ['r1']);
  assert.equal(claims, 1);
  assert.deepEqual(waits, [Sub.RADIO_FOLLOW_UP_TIMEOUT_MS]);
  assert.deepEqual(server.seen.map(s => s.kind), ['start', 'followUp', 'whole']);
});

test('an old server, or a radio started without the extension, is one list and never followed up', async () => {
  const { seen, fetchImpl } = radioServer({
    start: () => okResponse({ similarSongs2: { song: [song('w1')] } }),
    followUp: () => assert.fail('no follow-up'),
    whole: () => okResponse({ similarSongs2: { octoFollowUp: 'ignored', song: [song('w1'), song('w2')] } }),
  });
  const client = signedClient(fetchImpl);
  let handed = null;
  assert.deepEqual([...await client.radioInParts('seed', 50, { progressive: true, first: (songs, partial) => { handed = { songs, partial }; } })], []);
  assert.deepEqual(handed.songs.map(s => s.id), ['w1']);
  assert.equal(handed.partial, false);
  assert.deepEqual([...await client.radioInParts('seed', 50, { progressive: false, first: (songs, partial) => { handed = { songs, partial }; } })], []);
  assert.deepEqual(handed.songs.map(s => s.id), ['w1', 'w2']);
  assert.deepEqual(seen.map(s => s.kind), ['start', 'whole']);
  assert.ok(Sub.RADIO_FOLLOW_UP_TIMEOUT_MS >= 30000);
});

function makeAudio() {
  const map = new Map();
  return {
    src: '', paused: true, volume: 1, muted: false, currentTime: 0, duration: 200, playbackRate: 1,
    addEventListener(type, fn) { if (!map.has(type)) map.set(type, []); map.get(type).push(fn); },
    removeEventListener() {},
    removeAttribute(a) { if (a === 'src') this.src = ''; },
    emit(type) { for (const fn of [...(map.get(type) || [])]) fn(); },
    load() {},
    play() { this.paused = false; this.emit('play'); return Promise.resolve(); },
    pause() { this.paused = true; this.emit('pause'); },
  };
}

function engineWith(client) {
  return Eng.createEngine({ audio: makeAudio(), audioB: makeAudio(), client, prefs: Prefs.createPrefsStore() });
}

const lib = n => Array.from({ length: n }, (_, i) => song(`lib${i}`));
const out = n => Array.from({ length: n }, (_, i) => song(`out${i}`, { isExternal: true }));

test('the engine queues the first part at once, appends the rest after it in order, and keeps the discovery share across both', { timeout: 10000 }, async () => {
  const library = lib(50);
  const outside = out(50);
  const suggested = library.flatMap((owned, i) => [outside[i], owned]);
  const answer = deferred();
  const asked = deferred();
  const { fetchImpl } = radioServer({
    start: () => okResponse({ similarSongs2: { octoFollowUp: 'tok-1', song: suggested.slice(0, 10) } }),
    followUp: () => {
      asked.resolve();
      return answer.promise;
    },
    whole: () => okResponse({ similarSongs2: { song: [] } }),
  });
  const eng = engineWith(signedClient(fetchImpl));
  const started = eng.startSongRadio({ seed: song('seed'), overridePercent: 50, progressive: true });
  await asked.promise;
  await until('the first part is queued', () => eng.getSnapshot().queue.length === 11);
  const firstPart = eng.getSnapshot().queue.map(t => t.id);
  assert.equal(firstPart[0], 'seed');
  answer.resolve(okResponse({ similarSongs2: { song: suggested.slice(10) } }));
  const result = await started;
  const after = eng.getSnapshot().queue.map(t => t.id);
  assert.deepEqual(after.slice(0, 11), firstPart);
  assert.equal(after.length, 31);
  assert.equal(new Set(after).size, 31);
  const share = after.slice(1).filter(id => id.startsWith('out')).length / 30;
  assert.ok(share >= 0.4 && share <= 0.6, `share ${share}`);
  assert.equal(result.pickedCount, 30);
});

test('a first part longer than ten songs joins Up next as at most ten picks, then the rest follows without repeats', { timeout: 10000 }, async () => {
  const library = lib(60);
  const answer = deferred();
  const asked = deferred();
  const { fetchImpl } = radioServer({
    start: () => okResponse({ similarSongs2: { octoFollowUp: 'tok-1', song: library.slice(0, 16) } }),
    followUp: () => {
      asked.resolve();
      return answer.promise;
    },
    whole: () => okResponse({ similarSongs2: { song: [] } }),
  });
  const eng = engineWith(signedClient(fetchImpl));
  const started = eng.startSongRadio({ seed: song('seed'), overridePercent: 0, progressive: true, count: 50 });
  await asked.promise;
  await until('the first picks are queued', () => eng.getSnapshot().queue.length > 1);
  const firstPart = eng.getSnapshot().queue.map(t => t.id);
  assert.ok(firstPart.length - 1 <= 10, `first picks ${firstPart.length - 1}`);
  answer.resolve(okResponse({ similarSongs2: { song: library.slice(16) } }));
  const result = await started;
  const after = eng.getSnapshot().queue.map(t => t.id);
  assert.deepEqual([...after.slice(0, firstPart.length)], [...firstPart]);
  assert.equal(after.length, 51);
  assert.equal(new Set(after).size, 51);
  assert.equal(result.pickedCount, 50);
});

test('a new radio aborts the first radio\'s follow-up and nothing of it joins the queue', { timeout: 10000 }, async () => {
  const asked = deferred();
  const answer = deferred();
  let followUpInit = null;
  const { fetchImpl } = radioServer({
    start: u => (u.searchParams.get('id') === 'seed-2'
      ? okResponse({ similarSongs2: { song: [song('t1')] } })
      : okResponse({ similarSongs2: { octoFollowUp: 'tok-1', song: [song('h1'), song('h2')] } })),
    followUp: (_u, init) => {
      followUpInit = init;
      asked.resolve();
      return new Promise((resolve, reject) => {
        answer.promise.then(resolve);
        init.signal?.addEventListener('abort', () => reject(Object.assign(new Error('aborted'), { name: 'AbortError' })), { once: true });
      });
    },
    whole: u => (u.searchParams.get('id') === 'seed-2'
      ? okResponse({ similarSongs2: { song: [song('t1')] } })
      : okResponse({ similarSongs2: { song: [song('r1')] } })),
  });
  const eng = engineWith(signedClient(fetchImpl));
  const first = eng.startSongRadio({ seed: song('seed'), overridePercent: 0, progressive: true });
  await asked.promise;
  const second = eng.startSongRadio({ seed: song('seed-2'), overridePercent: 0, progressive: true });
  assert.equal(followUpInit.signal.aborted, true);
  answer.resolve(okResponse({ similarSongs2: { song: [song('r1')] } }));
  assert.equal(await first, null);
  await second;
  assert.deepEqual([...eng.getSnapshot().queue.map(t => t.id)], ['seed-2', 't1']);
});

test('a server without radio discovery is never asked for a discovery share and never shows the fewer-matches notice', { timeout: 10000 }, async () => {
  const { seen, fetchImpl } = radioServer({
    start: () => assert.fail('one list only'),
    followUp: () => assert.fail('no follow-up'),
    whole: () => okResponse({ similarSongs2: { song: lib(5) } }),
  });
  const eng = Eng.createEngine({
    audio: makeAudio(),
    audioB: makeAudio(),
    client: signedClient(fetchImpl),
    prefs: Prefs.createPrefsStore(),
    radioDiscoveryAvailable: () => false,
  });
  const result = await eng.startSongRadio({ seed: song('seed') });
  assert.equal(result.effectivePercent, 0);
  assert.equal(result.notice, null);
  assert.equal(seen.length, 1);
  assert.equal(seen[0].url.searchParams.get('octoDiscovery'), null);
  assert.equal(seen[0].url.searchParams.get('octoOutsideOnly'), null);
});

function retuneRig(startSongs, engineOpts = {}) {
  const state = { failing: false, songs: startSongs };
  const { fetchImpl } = radioServer({
    start: () => assert.fail('one list only'),
    followUp: () => assert.fail('no follow-up'),
    whole: () => {
      if (state.failing) throw new TypeError('network changed');
      return okResponse({ similarSongs2: { song: state.songs } });
    },
  });
  const prefs = Prefs.createPrefsStore();
  const eng = Eng.createEngine({
    ...engineOpts,
    audio: makeAudio(),
    audioB: makeAudio(),
    client: signedClient(fetchImpl),
    prefs,
  });
  const queueIds = () => [...eng.getSnapshot().queue.map(t => t.id)];
  return { state, prefs, eng, queueIds, shown: () => eng.getSnapshot().radioSession };
}

const stays50 = "Couldn't update this radio, so it stays at 50%";
const stays20 = "Couldn't update this radio, so it stays at 20%";
const stays0 = "Couldn't update this radio, so it stays at 0%";

test('a retune the server cannot answer keeps Up next, puts the share back and says so with the real share', { timeout: 10000 }, async () => {
  const rig = retuneRig(lib(40));
  await rig.eng.startSongRadio({ seed: song('seed') });
  const before = rig.queueIds();
  assert.ok(before.length > 10);
  rig.state.failing = true;
  const result = await rig.eng.retuneRadioSession(100);
  assert.deepEqual(rig.queueIds(), before);
  assert.equal(result.notice, stays50);
  assert.equal(rig.shown().overridePercent, null);
  assert.equal(rig.shown().effectivePercent, 50);
  assert.equal(rig.shown().notice, stays50);
  assert.equal(rig.eng.getSnapshot().radioRetuning, false);
});

test('a failed change goes back to the real share when the saved default changed meanwhile', { timeout: 10000 }, async () => {
  const rig = retuneRig(lib(40));
  rig.prefs.setUser({ radioDiscoveryPercent: 20 });
  await rig.eng.startSongRadio({ seed: song('seed') });
  rig.state.failing = true;
  rig.prefs.setUser({ radioDiscoveryPercent: 100 });
  await until('the failed change is said', () => rig.shown().notice === stays20);
  assert.equal(rig.shown().overridePercent, 20);
  assert.equal(rig.shown().effectivePercent, 20);
});

test('several quick moves where the last fails go back to the share the queue was picked with', { timeout: 10000 }, async () => {
  const rig = retuneRig(lib(40));
  await rig.eng.startSongRadio({ seed: song('seed'), overridePercent: 0 });
  const before = rig.queueIds();
  rig.state.failing = true;
  const first = rig.eng.retuneRadioSession(100);
  const last = rig.eng.retuneRadioSession(75);
  assert.equal(await first, null);
  await last;
  assert.deepEqual(rig.queueIds(), before);
  assert.equal(rig.shown().effectivePercent, 0);
  assert.equal(rig.shown().notice, stays0);
});

test('going to library songs only takes effect even when the server cannot answer', { timeout: 10000 }, async () => {
  const rig = retuneRig([...out(40), ...lib(5)].filter(s => s.isExternal));
  await rig.eng.startSongRadio({ seed: song('seed'), overridePercent: 100 });
  rig.state.failing = true;
  const result = await rig.eng.retuneRadioSession(0);
  assert.equal(rig.shown().effectivePercent, 0);
  assert.equal(rig.shown().overridePercent, 0);
  assert.doesNotMatch(String(result.notice), /Couldn't update/);
  assert.doesNotMatch(String(rig.shown().notice), /Couldn't update/);
});

test('a change without its outside songs keeps the queue even with library picks, and one without its library suggestions only when nothing was picked', { timeout: 10000 }, async () => {
  const outsideRig = retuneRig(lib(40));
  await outsideRig.eng.startSongRadio({ seed: song('seed'), overridePercent: 0 });
  const before = outsideRig.queueIds();
  outsideRig.state.failing = true;
  await outsideRig.eng.retuneRadioSession(75);
  assert.deepEqual(outsideRig.queueIds(), before);
  assert.equal(outsideRig.shown().notice, stays0);

  const libraryRig = retuneRig([...out(40), ...lib(5)]);
  await libraryRig.eng.startSongRadio({ seed: song('seed'), overridePercent: 100 });
  libraryRig.state.failing = true;
  const partial = await libraryRig.eng.retuneRadioSession(25);
  assert.ok(partial.pickedCount > 0);
  assert.equal(libraryRig.shown().effectivePercent, 25);
  assert.equal(libraryRig.shown().notice === "Couldn't update this radio, so it stays at 100%", false);
});

test('library songs a failed request did not bring are asked for again on the next move', { timeout: 10000 }, async () => {
  const rig = retuneRig(out(40));
  await rig.eng.startSongRadio({ seed: song('seed'), overridePercent: 100 });
  assert.ok(rig.queueIds().length > 10);
  rig.state.failing = true;
  await rig.eng.retuneRadioSession(0);
  rig.state.failing = false;
  rig.state.songs = lib(40);
  const result = await rig.eng.retuneRadioSession(0);
  assert.ok(result.pickedCount > 10, `picked ${result.pickedCount}`);
  assert.ok(rig.eng.getSnapshot().queue.slice(1).every(t => !t.isExternal));
});

test('a radio whose first request failed asks again on the next move', { timeout: 10000 }, async () => {
  for (const percent of [0, 50]) {
    const rig = retuneRig([...lib(40), ...out(40)]);
    rig.state.failing = true;
    await rig.eng.startSongRadio({ seed: song('seed') });
    assert.equal(rig.queueIds().length, 1);
    rig.state.failing = false;
    const result = await rig.eng.retuneRadioSession(percent);
    assert.ok(result.pickedCount > 10, `${percent}%: picked ${result.pickedCount}`);
  }
});

test('the shown share is the one the radio uses: 0 while the server offers no outside songs', { timeout: 10000 }, async () => {
  let offered = false;
  const rig = retuneRig(lib(40), { radioDiscoveryAvailable: () => offered });
  await rig.eng.startSongRadio({ seed: song('seed') });
  assert.equal(rig.shown().effectivePercent, 0);
  await rig.eng.retuneRadioSession(75);
  assert.equal(rig.shown().effectivePercent, 0);
  offered = true;
  assert.equal(rig.shown().effectivePercent, 75, 'the choice is kept for when it is offered again');
});
