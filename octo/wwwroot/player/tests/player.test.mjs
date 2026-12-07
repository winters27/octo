// Octo Web Player unit tests (subsonic.js, engine.js, app.js, index.html, player.css):
//   node --test octo/wwwroot/player/tests/player.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const here = rel => new URL(rel, import.meta.url);
const read = rel => readFileSync(here(rel), 'utf8');
const subsonicSrc = read('../subsonic.js');
const engineSrc = read('../engine.js');
const appSrc = read('../app.js');
const indexHtml = read('../index.html');
const playerCss = read('../player.css');

const sandbox = {
  window: {},
  TextEncoder,
  URLSearchParams,
  setTimeout,
  clearTimeout,
};
vm.createContext(sandbox);
vm.runInContext(subsonicSrc, sandbox);
vm.runInContext(engineSrc, sandbox);
vm.runInContext(appSrc, sandbox);

const Sub = sandbox.window.OctoSubsonic;
const Eng = sandbox.window.OctoPlayerEngine;
const App = sandbox.window.OctoWebPlayer;

test('RFC 1321 MD5 test vectors match standard digests', () => {
  assert.equal(Sub.md5Hex(''), 'd41d8cd98f00b204e9800998ecf8427e');
  assert.equal(Sub.md5Hex('abc'), '900150983cd24fb0d6963f7d28e17f72');
  assert.equal(Sub.md5Hex('sesamec19b2d'), '26719a1196d2a940705a59634eb18eab');
  assert.equal(Sub.md5Hex('hello world'), '5eb63bbbe01eeed093cb22bb8f5acdc3');
});

test('OpenSubsonic client signs in with salted MD5 token or apiKey and builds stream/cover URLs', async () => {
  const requests = [];
  const store = new Map();
  const storage = {
    getItem: k => (store.has(k) ? store.get(k) : null),
    setItem: (k, v) => store.set(k, v),
    removeItem: k => store.delete(k),
  };

  const client = Sub.createClient({
    storage,
    fetchImpl: async url => {
      requests.push(url);
      return {
        ok: true,
        status: 200,
        async json() {
          return { 'subsonic-response': { status: 'ok', version: '1.16.1', serverVersion: 'Octo' } };
        },
      };
    },
  });

  await client.signIn({ mode: 'token', username: 'brandon', password: 'secret', salt: 'fixedsalt' });
  assert.equal(client.isSignedIn(), true);
  assert.equal(client.getSession().username, 'brandon');
  assert.match(requests[0], /\/rest\/ping\?/);
  assert.match(requests[0], /u=brandon/);
  assert.match(requests[0], /s=fixedsalt/);
  assert.match(requests[0], new RegExp(`t=${Sub.md5Hex('secretfixedsalt')}`));
  assert.doesNotMatch(requests[0], /p=secret/);

  // Original quality omits format/maxBitRate; Opus 192k adds both
  const rawUrl = client.streamUrl('song-1');
  assert.match(rawUrl, /\/rest\/stream\?/);
  assert.match(rawUrl, /id=song-1/);
  assert.doesNotMatch(rawUrl, /maxBitRate=/);

  client.setQuality('opus-192');
  const tcUrl = client.streamUrl('song-1');
  assert.match(tcUrl, /format=opus/);
  assert.match(tcUrl, /maxBitRate=192/);

  const cover = client.coverArtUrl('al-9', 500);
  assert.match(cover, /\/rest\/getCoverArt\?/);
  assert.match(cover, /id=al-9/);
  assert.match(cover, /size=500/);

  client.signOut();
  assert.equal(client.isSignedIn(), false);
});

test('LRC parser handles standard, millisecond, and multi-timestamp lines plus active lookup', () => {
  const lrc = '[00:10.50]First line\n[00:20.00][01:05.250]Chorus\n[00:35.00]Second verse';
  const lines = Eng.parseLrc(lrc);
  assert.equal(lines.length, 4);
  assert.equal(lines[0].text, 'First line');
  assert.equal(lines[0].time, 10.5);
  assert.equal(lines[1].text, 'Chorus');
  assert.equal(lines[1].time, 20);
  assert.equal(lines[2].text, 'Second verse');
  assert.equal(lines[3].text, 'Chorus');
  assert.equal(lines[3].time, 65.25);

  assert.equal(Eng.findActiveLyricIndex(lines, 5), -1);
  assert.equal(Eng.findActiveLyricIndex(lines, 11), 0);
  assert.equal(Eng.findActiveLyricIndex(lines, 25), 1);
  assert.equal(Eng.findActiveLyricIndex(lines, 70), 3);

  const structured = Eng.normalizeStructuredLyrics([
    { synced: true, line: [{ start: 12000, value: 'Hello' }, { start: 25000, value: 'World' }] },
  ]);
  assert.equal(structured.synced, true);
  assert.equal(structured.lines[0].time, 12);
  assert.equal(structured.lines[1].text, 'World');
});

test('player engine manages queue, repeat, playNext, and once-per-play 50% scrobble threshold', () => {
  const listeners = new Map();
  const audio = {
    src: '',
    paused: true,
    volume: 1,
    muted: false,
    currentTime: 0,
    duration: 200,
    addEventListener(type, fn) {
      if (!listeners.has(type)) listeners.set(type, []);
      listeners.get(type).push(fn);
    },
    emit(type) { for (const fn of listeners.get(type) || []) fn(); },
    load() {},
    play() { this.paused = false; this.emit('play'); return Promise.resolve(); },
    pause() { this.paused = true; this.emit('pause'); },
  };

  const scrobbles = [];
  const client = {
    isSignedIn: () => true,
    getQuality: () => ({ key: 'original', shortLabel: 'Original' }),
    streamUrl: id => `/rest/stream?id=${id}`,
    coverArtUrl: id => `/rest/getCoverArt?id=${id}`,
    scrobble: (id, submission) => { scrobbles.push({ id, submission }); return Promise.resolve(); },
    savePlayQueue: () => Promise.resolve(),
  };

  const eng = Eng.createEngine({ audio, client });
  const songs = [
    { id: 's1', title: 'Track 1', duration: 200 },
    { id: 's2', title: 'Track 2', duration: 180 },
  ];

  eng.playTracks(songs, 0);
  assert.equal(eng.getSnapshot().track.id, 's1');
  assert.equal(scrobbles.length, 1);
  assert.equal(scrobbles[0].submission, false);

  // Before 50% -> no submission scrobble
  audio.currentTime = 60;
  audio.emit('timeupdate');
  assert.equal(scrobbles.length, 1);

  // At 50% (100s / 200s) -> submits once and never twice on subsequent updates
  audio.currentTime = 105;
  audio.emit('timeupdate');
  audio.currentTime = 150;
  audio.emit('timeupdate');
  assert.equal(scrobbles.length, 2);
  assert.equal(scrobbles[1].id, 's1');
  assert.equal(scrobbles[1].submission, true);

  // Play next inserts right after current
  eng.playNext({ id: 's3', title: 'Track 3', duration: 150 });
  assert.deepEqual([...eng.getSnapshot().queue.map(t => t.id)], ['s1', 's3', 's2']);

  // Ended advances to s3
  audio.emit('ended');
  assert.equal(eng.getSnapshot().track.id, 's3');

  // Repeat one replays current track
  eng.cycleRepeat(); // all
  eng.cycleRepeat(); // one
  assert.equal(eng.getSnapshot().repeat, 'one');
  audio.emit('ended');
  assert.equal(eng.getSnapshot().track.id, 's3');
});

test('formatters and HTML/CSS wiring have zero external CDN loads and centralized z-index scale', () => {
  assert.equal(App.fmtTime(0), '0:00');
  assert.equal(App.fmtTime(245), '4:05');
  assert.equal(App.fmtTime(3665), '1:01:05');
  assert.equal(App.formatCodecBadge({ suffix: 'flac', bitDepth: 24, samplingRate: 96000, bitRate: 2800 }), 'FLAC · 24-bit / 96 kHz · 2800 kbps');
  assert.equal(
    App.formatCodecBadge({ suffix: 'flac', bitDepth: 24, samplingRate: 96000 }, { isTranscoded: true, format: 'mp3', label: 'MP3 128k' }),
    'FLAC → MP3 128k',
  );
  assert.equal(App.initials('Boards of Canada'), 'BO');
  assert.equal(App.initials('Kestrel & The Glass Choir'), 'KT');
  assert.equal(App.isSubsonicAuthError({ code: 40 }), true);
  assert.equal(App.isSubsonicAuthError({ code: 44 }), true);
  assert.equal(App.isSubsonicAuthError({ code: 0 }), false);
  assert.equal(App.isSubsonicAuthError(new Error('network down')), false);
  assert.deepEqual({ ...App.parseRouteHash('#/album/al-42') }, { name: 'album', id: 'al-42' });
  assert.deepEqual({ ...App.parseRouteHash('#/search?q=kestrel') }, { name: 'search', q: 'kestrel' });
  assert.deepEqual({ ...App.parseRouteHash('#/albums?sort=frequent') }, { name: 'albums', sort: 'frequent' });

  assert.match(indexHtml, /href="\/player\/player\.css"/);
  assert.match(indexHtml, /src="\/player\/subsonic\.js"/);
  assert.match(indexHtml, /src="\/player\/engine\.js"/);
  assert.match(indexHtml, /src="\/player\/app\.js"/);
  assert.match(indexHtml, /id="btn-mobile-more"/);
  assert.match(indexHtml, /id="imm-quality"/);
  assert.match(indexHtml, /id="imm-repeat-one"/);
  assert.doesNotMatch(indexHtml, /https?:\/\//);
  assert.doesNotMatch(playerCss, /https?:\/\//);
  assert.match(playerCss, /--z-modal:\s*60/);
  assert.match(playerCss, /--z-toast:\s*70/);
  assert.match(playerCss, /@media \(max-width: 768px\)/);
});

test('fresh boot volume defaults to 0.85, perceptual volume & unmute-from-zero restore properly', () => {
  const store = new Map();
  const storage = {
    getItem: k => (store.has(k) ? store.get(k) : null),
    setItem: (k, v) => store.set(k, v),
    removeItem: k => store.delete(k),
  };
  const audio = {
    src: '', paused: true, volume: 0, muted: false, currentTime: 0, duration: 200,
    addEventListener() {}, removeEventListener() {}, removeAttribute() {}, load() {},
    play() { return Promise.resolve(); }, pause() {},
  };
  const client = { isSignedIn: () => true, getQuality: () => ({ key: 'original', shortLabel: 'Original' }), streamUrl: id => `/rest/stream?id=${id}` };

  const eng = Eng.createEngine({ audio, client, storage });
  assert.equal(eng.getSnapshot().volume, 0.85);
  assert.equal(eng.getSnapshot().muted, false);
  assert.ok(Math.abs(audio.volume - Math.pow(0.85, 1.5)) < 1e-6);

  // Dragging to 0 mutes, and unmuting restores lastNonZeroVolume (0.85)
  eng.setVolume(0);
  assert.equal(eng.getSnapshot().muted, true);
  assert.equal(audio.volume, 0);
  eng.toggleMute();
  assert.equal(eng.getSnapshot().muted, false);
  assert.equal(eng.getSnapshot().volume, 0.85);
});

test('codec negotiation handles Safari Opus->AAC fallback, non-native ALAC->FLAC, API-key tokenInfo, and enhanced lyrics', async () => {
  const requests = [];
  const safariCaps = { opus: false, ogg: false, flac: true, aac: true, mp3: true, wav: true };
  const client = Sub.createClient({
    codecCaps: safariCaps,
    fetchImpl: async url => {
      requests.push(url);
      if (url.includes('/rest/tokenInfo?')) {
        return { ok: true, status: 200, async json() { return { 'subsonic-response': { status: 'ok', tokenInfo: { username: 'listener1' } } }; } };
      }
      if (url.includes('/rest/getLyricsBySongId?')) {
        return { ok: true, status: 200, async json() { return { 'subsonic-response': { status: 'ok', lyricsList: { structuredLyrics: [] } } }; } };
      }
      return { ok: true, status: 200, async json() { return { 'subsonic-response': { status: 'ok' } }; } };
    },
  });

  await client.signIn({ mode: 'apiKey', apiKey: 'octo_secret_key' });
  assert.equal(client.getSession().username, 'listener1');

  // Original quality on ALAC auto-negotiates lossless FLAC
  const alacUrl = client.streamUrl('s-alac', { track: { id: 's-alac', suffix: 'alac' } });
  assert.match(alacUrl, /format=flac/);

  // Opus 192k on Safari falls back transparently to AAC 192k
  client.setQuality('opus-192');
  const safariOpusUrl = client.streamUrl('s-flac', { track: { id: 's-flac', suffix: 'flac' }, timeOffset: 42 });
  assert.match(safariOpusUrl, /format=aac/);
  assert.match(safariOpusUrl, /maxBitRate=192/);
  assert.match(safariOpusUrl, /timeOffset=42/);

  // Enhanced lyrics param is forwarded
  await client.getLyricsBySongId('s-flac');
  assert.ok(requests.some(u => u.includes('/rest/getLyricsBySongId?') && u.includes('enhanced=true')));
});

test('engine handles transcoded timeOffset seeking, playNonce race, non-destructive shuffle, Undo, MediaSession, and honest scrobble gate', async () => {
  const listeners = new Map();
  let removedMetaCount = 0;
  let lastMediaHandlers = {};
  let lastPositionState = null;
  const audio = {
    src: '',
    paused: true,
    volume: 1,
    muted: false,
    currentTime: 0,
    duration: NaN,
    addEventListener(type, fn) {
      if (!listeners.has(type)) listeners.set(type, []);
      listeners.get(type).push(fn);
    },
    removeEventListener(type, fn) {
      const list = listeners.get(type) || [];
      const idx = list.indexOf(fn);
      if (idx >= 0) {
        list.splice(idx, 1);
        if (type === 'loadedmetadata') removedMetaCount += 1;
      }
    },
    removeAttribute(attr) { if (attr === 'src') this.src = ''; },
    emit(type) { for (const fn of [...(listeners.get(type) || [])]) fn(); },
    load() {},
    play() { this.paused = false; this.emit('play'); return Promise.resolve(); },
    pause() { this.paused = true; this.emit('pause'); },
  };
  const navigatorObj = {
    mediaSession: {
      setActionHandler(action, fn) { lastMediaHandlers[action] = fn; },
      setPositionState(pos) { lastPositionState = pos; },
    },
  };
  const scrobbles = [];
  let qKey = 'mp3-128';
  const client = {
    isSignedIn: () => true,
    getQuality: () => Sub.QUALITY_PRESETS.find(q => q.key === qKey),
    setQuality: k => { qKey = k; },
    resolveStream: (track, _ov, force) => Sub.resolveStreamSpec(track, Sub.QUALITY_PRESETS.find(q => q.key === qKey), null, force),
    streamUrl: (id, opts) => `/rest/stream?id=${id}&format=${qKey}&timeOffset=${opts?.timeOffset || 0}`,
    coverArtUrl: id => `/rest/getCoverArt?id=${id}`,
    scrobble: (id, sub) => { scrobbles.push({ id, sub }); return Promise.resolve(); },
    savePlayQueue: () => Promise.resolve(),
    getPlayQueue: async () => ({
      current: 's2',
      position: 45000,
      entry: [
        { id: 's1', title: 'One', duration: 200, suffix: 'flac' },
        { id: 's2', title: 'Two', duration: 200, suffix: 'flac' },
        { id: 's3', title: 'Three', duration: 200, suffix: 'flac' },
      ],
    }),
  };

  const eng = Eng.createEngine({ audio, client, navigatorObj });

  // Saved queue cold-start restores position & resumes there on play()
  await eng.restoreSavedQueue();
  assert.equal(eng.getSnapshot().track.id, 's2');
  assert.equal(eng.getSnapshot().currentTime, 45);
  eng.play();
  assert.match(audio.src, /id=s2/);
  assert.match(audio.src, /timeOffset=45/);

  // Transcoded seek restarts ffmpeg with timeOffset and reports offset + audio.currentTime
  eng.seek(120);
  assert.match(audio.src, /timeOffset=120/);
  audio.currentTime = 5;
  audio.emit('timeupdate');
  assert.equal(eng.getSnapshot().currentTime, 125);
  // Scrubbing to 120s and playing only 5s MUST NOT trigger a 50% scrobble!
  assert.equal(scrobbles.filter(s => s.sub).length, 0);

  // Separate MediaSession play and pause handlers
  assert.equal(typeof lastMediaHandlers.play, 'function');
  assert.equal(typeof lastMediaHandlers.pause, 'function');
  lastMediaHandlers.pause();
  assert.equal(audio.paused, true);
  lastMediaHandlers.play();
  assert.equal(audio.paused, false);
  assert.ok(lastPositionState && lastPositionState.duration === 200);

  // Switching to original quality cleans up loadedmetadata listener cleanly on next load
  eng.setQuality('original');
  assert.match(audio.src, /format=original/);
  eng.next();
  assert.ok(removedMetaCount >= 1);

  // Non-destructive shuffle OFF restores original queue order anchored on current track
  const beforeShuffle = eng.getSnapshot().queue.map(t => t.id);
  eng.toggleShuffle();
  assert.equal(eng.getSnapshot().shuffle, true);
  eng.toggleShuffle();
  assert.equal(eng.getSnapshot().shuffle, false);
  assert.deepEqual(eng.getSnapshot().queue.map(t => t.id), beforeShuffle);

  // Capture & restore queue state for Undo
  const snapBeforeClear = eng.captureQueueState();
  eng.clearQueue();
  assert.equal(eng.getSnapshot().queue.length, 0);
  eng.restoreQueueState(snapBeforeClear);
  assert.equal(eng.getSnapshot().queue.length, 3);
});
