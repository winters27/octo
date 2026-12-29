// Web player client tests for library requests (subsonic.js):
//   node --test octo/wwwroot/player/tests/client.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const read = rel => readFileSync(new URL(rel, import.meta.url), 'utf8');

function loadSubsonic() {
  const sandbox = {
    window: {},
    TextEncoder,
    URLSearchParams,
    AbortController,
    setTimeout,
    clearTimeout,
  };
  vm.createContext(sandbox);
  vm.runInContext(read('../subsonic.js'), sandbox);
  return sandbox.window.OctoSubsonic;
}

const Sub = loadSubsonic();

function okResponse(payload = {}) {
  return {
    ok: true,
    status: 200,
    json: async () => ({ 'subsonic-response': { status: 'ok', version: '1.16.1', ...payload } }),
  };
}

function signedClient(fetchImpl, extra = {}) {
  const store = new Map([
    ['octo.webplayer.session.v1', JSON.stringify({ mode: 'token', username: 'sam', token: 'tok', salt: 'salt' })],
  ]);
  const storage = {
    getItem: k => (store.has(k) ? store.get(k) : null),
    setItem: (k, v) => store.set(k, v),
    removeItem: k => store.delete(k),
  };
  return Sub.createClient({ fetchImpl, storage, baseOrigin: '', codecCaps: {}, ...extra });
}

test('post() sends a form body that keeps "" and JSON fields, with sign-in only in the query', async () => {
  const seen = [];
  const client = signedClient(async (url, init) => {
    seen.push({ url, init });
    return okResponse({ manageRun: { runId: 'w1' } });
  });
  await client.post('manageEdit', {
    kind: 'song',
    ids: ['s1', 's2'],
    set: { genre: '', title: 'Halo' },
    stamps: { s1: 'a', s2: 'b' },
    u: 'mallory',
    p: 'secret',
  });
  assert.equal(seen.length, 1);
  const { url, init } = seen[0];
  assert.equal(init.method, 'POST');
  assert.equal(init.headers['Content-Type'], 'application/x-www-form-urlencoded;charset=UTF-8');
  const query = new URL(url, 'http://x').searchParams;
  assert.equal(query.get('u'), 'sam');
  assert.equal(query.get('t'), 'tok');
  const body = new URLSearchParams(init.body);
  assert.deepEqual(body.getAll('ids'), ['s1', 's2']);
  assert.deepEqual(JSON.parse(body.get('set')), { genre: '', title: 'Halo' });
  assert.deepEqual(JSON.parse(body.get('stamps')), { s1: 'a', s2: 'b' });
  assert.equal(body.get('kind'), 'song');
  assert.equal(body.has('u'), false, 'sign-in never rides in the body');
  assert.equal(body.has('p'), false);
});

test('encodeFormBody keeps an empty string value', () => {
  const body = new URLSearchParams(Sub.encodeFormBody({ comment: '', year: 2001, set: { genre: '' } }));
  assert.equal(body.get('comment'), '');
  assert.equal(body.get('year'), '2001');
  assert.equal(body.get('set'), '{"genre":""}');
});

test('callRules uses GET for short rules and POST once the encoded rules pass 2 KB', async () => {
  const seen = [];
  const client = signedClient(async (url, init) => {
    seen.push({ url, init });
    return okResponse({ libraryList: { total: 0, items: [], next: null } });
  });
  const short = { matchMode: 'all', rules: [{ field: 'genre', op: 'is', value: 'Jazz' }] };
  await client.callRules('getLibraryList', { kind: 'song', rules: short, size: 500 });
  assert.equal(seen[0].init.method, undefined, 'short rules stay a GET');
  assert.deepEqual(JSON.parse(new URL(seen[0].url, 'http://x').searchParams.get('rules')), short);

  const long = { matchMode: 'any', rules: [] };
  for (let i = 0; i < 60; i += 1) long.rules.push({ field: 'title', op: 'contains', value: `a long title fragment ${i}` });
  assert.ok(encodeURIComponent(JSON.stringify(long)).length > Sub.RULES_GET_LIMIT);
  await client.callRules('getLibraryList', { kind: 'song', rules: long, size: 500 });
  assert.equal(seen[1].init.method, 'POST');
  assert.equal(new URL(seen[1].url, 'http://x').searchParams.has('rules'), false);
  assert.deepEqual(JSON.parse(new URLSearchParams(seen[1].init.body).get('rules')), long);
});

test('upload() posts the blob with its own image type and the signature in the query', async () => {
  const seen = [];
  const client = signedClient(async (url, init) => {
    seen.push({ url, init });
    return okResponse({ manageRun: { runId: 'w2' } });
  });
  const blob = { type: 'image/png', size: 10 };
  await client.upload('setCover', { id: 'al-1' }, blob);
  const { url, init } = seen[0];
  assert.equal(init.method, 'POST');
  assert.equal(init.body, blob);
  assert.equal(init.headers['Content-Type'], 'image/png');
  const query = new URL(url, 'http://x').searchParams;
  assert.equal(query.get('id'), 'al-1');
  assert.equal(query.get('u'), 'sam');
  assert.equal(query.get('t'), 'tok');
  assert.doesNotMatch(init.headers['Content-Type'], /form/);
});

test('upload() refuses a picture type the server cannot read, before sending', async () => {
  let calls = 0;
  const client = signedClient(async () => { calls += 1; return okResponse(); });
  await assert.rejects(
    client.upload('setCover', { id: 'al-1' }, { type: 'image/heic', size: 10 }),
    err => err.code === 10 && err.message === "Octo can't read HEIC pictures. Choose a JPEG, PNG or WebP.",
  );
  assert.equal(calls, 0);
});

test('choosing a suggested cover posts candidate=<token> with an empty body and no type', async () => {
  const seen = [];
  const client = signedClient(async (url, init) => {
    seen.push({ url, init });
    return okResponse({ manageRun: { runId: 'w3' } });
  });
  await client.upload('setCover', { id: 'al-1', candidate: '0123456789abcdef0123456789abcdef' }, null);
  const { url, init } = seen[0];
  assert.equal(init.method, 'POST');
  assert.equal('body' in init, false);
  assert.equal(init.headers, undefined);
  assert.equal(new URL(url, 'http://x').searchParams.get('candidate'), '0123456789abcdef0123456789abcdef');
});

test('a timeout aborts the fetch and throws timedOut; a caller abort throws aborted', async () => {
  const pending = [];
  const timers = {
    setTimeout: (fn, ms) => { pending.push({ fn, ms }); return pending.length; },
    clearTimeout: id => { if (pending[id - 1]) pending[id - 1].fn = null; },
  };
  const hang = (url, init) => new Promise((resolve, reject) => {
    init.signal.addEventListener('abort', () => reject(new Error('aborted by signal')));
  });
  const client = signedClient(hang, { timers });
  const slow = client.getOpenSubsonicExtensions({ timeoutMs: 10000 });
  assert.equal(pending.length, 1);
  assert.equal(pending[0].ms, 10000);
  pending[0].fn();
  await assert.rejects(slow, err => err.timedOut === true && err.code === 0);

  const ctl = new AbortController();
  const cancelled = client.call('getLibraryList', { kind: 'song' }, null, { signal: ctl.signal });
  ctl.abort();
  await assert.rejects(cancelled, err => err.aborted === true);
});

test('ping gives up when the server never answers, so the boot check can end', async () => {
  const pending = [];
  const timers = {
    setTimeout: (fn, ms) => { pending.push({ fn, ms }); return pending.length; },
    clearTimeout: id => { if (pending[id - 1]) pending[id - 1].fn = null; },
  };
  const hang = (url, init) => new Promise((resolve, reject) => {
    init.signal?.addEventListener('abort', () => reject(new Error('aborted by signal')));
  });
  const client = signedClient(hang, { timers });
  const check = client.ping();
  assert.equal(pending.length, 1, 'ping starts a timer');
  assert.equal(pending[0].ms, 10000);
  pending[0].fn();
  await assert.rejects(check, err => err.timedOut === true && err.code === 0);
  assert.equal(client.isSignedIn(), true, 'a slow server does not sign the listener out');
});

test('an error carries the server octoCode and octoPart next to its words', async () => {
  const client = signedClient(async () => ({
    ok: true,
    status: 200,
    json: async () => ({
      'subsonic-response': {
        status: 'failed',
        version: '1.16.1',
        error: { code: 10, message: 'Some words the player never reads.', octoCode: 'stage_part_missing', octoPart: 2 },
      },
    }),
  }));
  await assert.rejects(client.post('manageEdit', { runId: 'w1' }), err => (
    err.code === 10 && err.octoCode === 'stage_part_missing' && err.octoPart === 2
  ));
  const plainClient = signedClient(async () => ({
    ok: true,
    status: 200,
    json: async () => ({ 'subsonic-response': { status: 'failed', version: '1.16.1', error: { code: 70, message: 'Not found.' } } }),
  }));
  await assert.rejects(plainClient.call('getSong', { id: 'x' }), err => err.code === 70 && err.octoCode === '' && err.octoPart === 0);
});

test('search3 forwards empty query as "" and includes songOffset only when greater than zero', async () => {
  const seen = [];
  const client = signedClient(async url => {
    seen.push(url);
    return okResponse({ searchResult3: { song: [{ id: 's1', title: 'One' }] } });
  });

  const first = await client.search3('', { artistCount: 0, albumCount: 0, songCount: 200, songOffset: 0 });
  assert.equal(first.songs.length, 1);
  const q1 = new URL(seen[0], 'http://x').searchParams;
  assert.equal(q1.get('query'), '""');
  assert.equal(q1.get('artistCount'), '0');
  assert.equal(q1.get('albumCount'), '0');
  assert.equal(q1.get('songCount'), '200');
  assert.equal(q1.has('songOffset'), false);

  await client.search3('', { artistCount: 0, albumCount: 0, songCount: 200, songOffset: 200 });
  const q2 = new URL(seen[1], 'http://x').searchParams;
  assert.equal(q2.get('query'), '""');
  assert.equal(q2.get('songOffset'), '200');

  await client.search3('beatles');
  const q3 = new URL(seen[2], 'http://x').searchParams;
  assert.equal(q3.get('query'), 'beatles');
});

test('read helpers forward AbortSignal to fetch and reject with aborted when cancelled', async () => {
  const seenSignals = [];
  const hang = (url, init) => new Promise((resolve, reject) => {
    seenSignals.push({ url, signal: init.signal });
    init.signal.addEventListener('abort', () => reject(new Error('aborted')));
  });
  const client = signedClient(hang);

  const cases = [
    ctl => client.getAlbumList2('newest', 12, 0, { signal: ctl.signal }),
    ctl => client.getArtists({ signal: ctl.signal }),
    ctl => client.search3('', { artistCount: 0, albumCount: 0, songCount: 500, songOffset: 0, signal: ctl.signal }),
    ctl => client.getArtist('ar-1', { signal: ctl.signal }),
    ctl => client.getAlbum('al-1', { signal: ctl.signal }),
    ctl => client.getPlaylists({ signal: ctl.signal }),
    ctl => client.getPlaylist('pl-1', { signal: ctl.signal }),
    ctl => client.getStarred2({ signal: ctl.signal }),
    ctl => client.getRandomSongs(50, { signal: ctl.signal }),
  ];

  for (const run of cases) {
    const ctl = new AbortController();
    const pending = run(ctl);
    ctl.abort();
    await assert.rejects(pending, err => err.aborted === true);
  }
  assert.equal(seenSignals.length, cases.length);
  assert.ok(seenSignals.every(s => s.signal && s.signal.aborted === true));
});

test('getScanStatus() parses OpenSubsonic scanStatus and forwards AbortSignal', async () => {
  const seen = [];
  const client = signedClient(async (url, init) => {
    seen.push({ url, init });
    if (seen.length === 1) {
      return okResponse({ scanStatus: { scanning: true, count: 142, folderCount: 9, lastScan: '2026-12-10T18:00:00Z' } });
    }
    if (seen.length === 2) {
      return okResponse({ scanStatus: { scanning: false } });
    }
    return okResponse({});
  });

  const active = await client.getScanStatus();
  assert.match(seen[0].url, /\/rest\/getScanStatus\?/);
  assert.deepEqual({ ...active }, {
    scanning: true,
    count: 142,
    folderCount: 9,
    lastScan: '2026-12-10T18:00:00Z',
  });

  const idle = await client.getScanStatus();
  assert.deepEqual({ ...idle }, {
    scanning: false,
    count: 0,
    folderCount: 0,
    lastScan: null,
  });

  const missing = await client.getScanStatus();
  assert.equal(missing, null);

  const ctl = new AbortController();
  const abortClient = signedClient((_url, init) => new Promise((_resolve, reject) => {
    init.signal.addEventListener('abort', () => reject(new Error('aborted')));
  }));
  const pending = abortClient.getScanStatus({ signal: ctl.signal });
  ctl.abort();
  await assert.rejects(pending, err => err.aborted === true);
});
