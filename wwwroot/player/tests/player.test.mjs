// Octo Web Player unit tests (subsonic.js, engine.js, app.js, index.html, player.css):
//   node --test wwwroot/player/tests/player.test.mjs

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';

const here = rel => new URL(rel, import.meta.url);
const read = rel => readFileSync(here(rel), 'utf8');
const prefsSrc = read('../prefs.js');
const dspSrc = read('../dsp.js');
const subsonicSrc = read('../subsonic.js');
const radioMixSrc = read('../radio_mix.js');
const engineSrc = read('../engine.js');
const washSrc = read('../wash.js');
const appSrc = read('../app.js');
const indexHtml = read('../index.html');
const playerCss = read('../player.css');
const manifestSrc = read('../manifest.webmanifest');
const swSrc = read('../sw.js');

const sandbox = {
  window: {},
  TextEncoder,
  URLSearchParams,
  Float32Array,
  setTimeout,
  clearTimeout,
  setInterval,
  clearInterval,
};
vm.createContext(sandbox);
vm.runInContext(prefsSrc, sandbox);
vm.runInContext(dspSrc, sandbox);
vm.runInContext(subsonicSrc, sandbox);
vm.runInContext(radioMixSrc, sandbox);
vm.runInContext(engineSrc, sandbox);
vm.runInContext(washSrc, sandbox);
vm.runInContext(appSrc, sandbox);

const Prefs = sandbox.window.OctoPlayerPrefs;
const Dsp = sandbox.window.OctoPlayerDsp;
const Sub = sandbox.window.OctoSubsonic;
const RadioMix = sandbox.window.OctoRadioMix;
const Eng = sandbox.window.OctoPlayerEngine;
const Wash = sandbox.window.OctoWash;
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

test('layered prefs store isolates device vs per-user settings, clamps ranges, and supports reset/restore', () => {
  const map = new Map();
  const storage = {
    getItem: k => (map.has(k) ? map.get(k) : null),
    setItem: (k, v) => map.set(k, v),
    removeItem: k => map.delete(k),
  };
  const events = [];
  const store = Prefs.createPrefsStore({ storage, username: 'alice' });
  store.subscribe(ev => events.push(ev.scope));

  store.setDevice({ theme: 'oled', density: 'compact', singleKeyShortcuts: false });
  store.setUser({ crossfadeSec: 99, replayGainMode: 'smart', playbackRate: 5, eqBands: [20, -20, 0, 0, 0, 0, 0, 0, 0, 0] });

  assert.equal(store.getDevice().theme, 'oled');
  assert.equal(store.getDevice().singleKeyShortcuts, false);
  assert.equal(store.getUser().crossfadeSec, 12);
  assert.equal(store.getUser().playbackRate, 2.0);
  assert.equal(store.getUser().eqBands[0], 12);
  assert.equal(store.getUser().eqBands[1], -12);

  // Switching to bob keeps device theme/density, but isolates bob's user prefs
  store.setActiveUser('bob');
  assert.equal(store.getDevice().theme, 'oled');
  assert.equal(store.getUser().crossfadeSec, 0);
  assert.equal(store.getUser().replayGainMode, 'off');

  // Switching back to alice restores her saved user prefs
  store.setActiveUser('alice');
  assert.equal(store.getUser().crossfadeSec, 12);
  assert.equal(store.getUser().replayGainMode, 'smart');

  // Reset + restore device settings cleanly
  const prev = store.resetDevice();
  assert.equal(store.getDevice().theme, 'dark');
  store.restoreDevice(prev);
  assert.equal(store.getDevice().theme, 'oled');
  assert.ok(events.includes('device') && events.includes('user'));
});

test('DSP math covers native bypass, ReplayGain peak guard, equal-power crossfade, Album Gapless, and Signal Path', () => {
  assert.equal(Dsp.isDspNeeded(Prefs.DEFAULT_USER, Prefs.DEFAULT_DEVICE), false);
  assert.equal(Dsp.isDspNeeded({ ...Prefs.DEFAULT_USER, eqEnabled: true }, Prefs.DEFAULT_DEVICE), true);
  assert.equal(Dsp.isDspNeeded({ ...Prefs.DEFAULT_USER, replayGainMode: 'smart' }, Prefs.DEFAULT_DEVICE), true);

  // ReplayGain Smart chooses albumGain for sequential album playback and trackGain otherwise
  const flacTrack = {
    id: 't1',
    title: 'Opening',
    suffix: 'flac',
    bitDepth: 24,
    samplingRate: 96000,
    channelCount: 2,
    bitRate: 2800,
    size: 42 * 1024 * 1024,
    replayGain: { trackGain: -6.0, albumGain: -3.0, trackPeak: 0.9, albumPeak: 0.95 },
  };
  const rgAlbum = Dsp.computeReplayGain(flacTrack, 'smart', { isSequentialAlbum: true });
  assert.equal(rgAlbum.source, 'album');
  assert.ok(Math.abs(rgAlbum.appliedDb - (-3.0)) < 0.05);

  const rgTrack = Dsp.computeReplayGain(flacTrack, 'smart', { isSequentialAlbum: false });
  assert.equal(rgTrack.source, 'track');
  assert.ok(Math.abs(rgTrack.appliedDb - (-6.0)) < 0.05);

  // Positive gain with peak guard prevents clipping (> 0.99)
  const quietTrack = { replayGain: { trackGain: 8.0, trackPeak: 0.85 } };
  const rgGuarded = Dsp.computeReplayGain(quietTrack, 'track', {}, { rgPreventClipping: true });
  assert.equal(rgGuarded.clipped, true);
  assert.ok(rgGuarded.linear * 0.85 <= 0.9901);

  // Untagged track falls back to rgUntaggedPreampDb (-4 dB default)
  const untagged = Dsp.computeReplayGain({ id: 'u1' }, 'smart', {});
  assert.equal(untagged.source, 'untagged');
  assert.ok(Math.abs(untagged.appliedDb - (-4.0)) < 0.05);

  // EQ auto-headroom attenuates positive boosts by 0.7x peak band
  assert.equal(Dsp.computeEqHeadroomDb([0, 0, 0, 0, 0, 0, 0, 0, 0, 0]), 0);
  assert.ok(Math.abs(Dsp.computeEqHeadroomDb([6, 2, 0, -4, 0, 0, 0, 0, 0, 0]) - (-4.2)) < 0.001);

  // Equal-power crossfade maintains constant power sin^2 + cos^2 == 1
  const fadeIn = Dsp.computeEqualPowerCurve(64, true);
  const fadeOut = Dsp.computeEqualPowerCurve(64, false);
  for (let i = 0; i < 64; i += 1) {
    assert.ok(Math.abs((fadeIn[i] ** 2) + (fadeOut[i] ** 2) - 1.0) < 1e-5);
  }

  // Smart Album Gapless detects consecutive album tracks and respects shuffle
  const tr1 = { albumId: 'a1', discNumber: 1, track: 3 };
  const tr2 = { albumId: 'a1', discNumber: 1, track: 4 };
  const trOther = { albumId: 'a2', discNumber: 1, track: 4 };
  assert.equal(Dsp.isConsecutiveAlbumTrack(tr1, tr2, { shuffle: false, albumGapless: true }), true);
  assert.equal(Dsp.isConsecutiveAlbumTrack(tr1, tr2, { shuffle: true, albumGapless: true }), false);
  assert.equal(Dsp.isConsecutiveAlbumTrack(tr1, trOther, { shuffle: false, albumGapless: true }), false);

  // Signal Path reports Lossless when direct FLAC + no DSP, Enhanced when DSP active
  const spLossless = Dsp.buildSignalPath({
    track: flacTrack,
    streamSpec: { isTranscoded: false, format: 'raw' },
    quality: { key: 'original', shortLabel: 'Original' },
    dspActive: false,
    outputSampleRate: 48000,
  });
  assert.equal(spLossless.status, 'lossless');
  assert.equal(spLossless.nodes.length, 4);
  assert.match(spLossless.nodes[3].detail, /resampled from 96 kHz/);

  const spEnhanced = Dsp.buildSignalPath({
    track: flacTrack,
    streamSpec: { isTranscoded: false, format: 'raw' },
    quality: { key: 'original', shortLabel: 'Original' },
    dspActive: true,
    replayGain: rgAlbum,
    userPrefs: { eqEnabled: true, eqPreset: 'Vocal' },
  });
  assert.equal(spEnhanced.status, 'enhanced');
  assert.match(spEnhanced.nodes[2].detail, /10-Band EQ \(Vocal\)/);
});

test('dual-deck engine supports moveTrack, playbackRate, sleep timer, Auto-Radio, detached radio, and split onTick', async () => {
  const makeAudio = () => {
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
  };

  const deckA = makeAudio();
  const deckB = makeAudio();
  const radioAudio = makeAudio();
  const prefs = Prefs.createPrefsStore();
  let changeCount = 0;
  let tickCount = 0;

  const client = {
    isSignedIn: () => true,
    getQuality: () => ({ key: 'original', shortLabel: 'Original', format: 'raw', maxBitRate: 0 }),
    streamUrl: id => `/rest/stream?id=${id}`,
    coverArtUrl: id => `/rest/getCoverArt?id=${id}`,
    getSimilarSongs2: async () => [{ id: 'sim-1', title: 'Similar Song', duration: 190 }],
    savePlayQueueByIndex: () => Promise.resolve(),
    scrobble: () => Promise.resolve(),
  };

  const eng = Eng.createEngine({
    audio: deckA,
    audioB: deckB,
    radioAudio,
    client,
    prefs,
    onChange: () => { changeCount += 1; },
    onTick: () => { tickCount += 1; },
  });

  eng.playTracks([
    { id: 't1', title: 'One', duration: 200, albumId: 'alb1', track: 1 },
    { id: 't2', title: 'Two', duration: 200, albumId: 'alb1', track: 2 },
    { id: 't3', title: 'Three', duration: 200, albumId: 'alb1', track: 3 },
  ], 0);

  // Reorder tracks and keep current index accurate
  eng.moveTrack(0, 2);
  assert.deepEqual([...eng.getSnapshot().queue.map(t => t.id)], ['t2', 't3', 't1']);
  assert.equal(eng.getSnapshot().index, 2);

  // Playback speed keeps pitch and applies to decks
  eng.setPlaybackRate(1.5);
  assert.equal(eng.getSnapshot().playbackRate, 1.5);
  assert.equal(deckA.playbackRate, 1.5);
  assert.equal(deckA.preservesPitch, true);

  // timeupdate fires fast-path onTick without triggering structural onChange
  const changesBeforeTick = changeCount;
  deckA.currentTime = 12;
  deckA.emit('timeupdate');
  assert.equal(tickCount, 1);
  assert.equal(changeCount, changesBeforeTick);

  // Sleep timer End of Track stops playback cleanly at ended instead of advancing
  eng.setSleepTimer('endOfTrack');
  assert.equal(eng.getSnapshot().sleepMode, 'endOfTrack');
  deckA.emit('ended');
  assert.equal(eng.getSnapshot().sleepMode, 'off');
  assert.equal(deckA.paused, true);

  // Detached radio uses radioAudio, leaving deckA clean
  eng.playRadio({ id: 'r1', name: 'Jazz FM', streamUrl: '/radio/jazz' });
  assert.equal(radioAudio.src, '/radio/jazz');
  assert.equal(deckA.src, '');
  assert.equal(eng.getSnapshot().activeRadio.name, 'Jazz FM');

  // Auto-Radio appends similar songs when reaching the last track
  eng.playTracks([{ id: 'seed-1', title: 'Seed', duration: 180 }], 0);
  await new Promise(r => setTimeout(r, 15));
  assert.ok(eng.getSnapshot().queue.some(t => t.id === 'sim-1' && t.autoRadio === true));
});

test('subsonic avoids lossy-to-lossy transcoding and PWA manifest + SW obey zero-external-URL policy', () => {
  const client = Sub.createClient({
    codecCaps: { opus: true, ogg: true, flac: true, aac: true, mp3: true, wav: true },
  });
  client.setQuality('opus-192');

  // A 128 kbps MP3 is already playable and <= 192 kbps: serve direct without double-lossy transcoding
  const directMp3 = client.resolveStream({ id: 'm1', suffix: 'mp3', bitRate: 128 });
  assert.equal(directMp3.isTranscoded, false);

  // A 320 kbps MP3 exceeds 192 kbps preset: transcode to Opus 192k
  const transcodedMp3 = client.resolveStream({ id: 'm2', suffix: 'mp3', bitRate: 320 });
  assert.equal(transcodedMp3.isTranscoded, true);
  assert.equal(transcodedMp3.format, 'opus');

  // Manifest JSON & SW rules
  const manifest = JSON.parse(manifestSrc);
  assert.equal(manifest.start_url, '/player/');
  assert.equal(manifest.scope, '/player');
  assert.equal(manifest.display, 'standalone');
  assert.match(swSrc, /\/rest\//);
  assert.match(swSrc, /\/api\//);
  assert.match(swSrc, /\/radio\//);
  assert.match(swSrc, /\/share\//);

  // HTML wires all 5 scripts, dual-deck + radio audio elements, PWA manifest, skip-link, sr-announcer
  assert.match(indexHtml, /href="\/player\/manifest\.webmanifest"/);
  assert.match(indexHtml, /id="audio-el"[^>]*crossorigin="anonymous"/);
  assert.match(indexHtml, /id="audio-deck-b"[^>]*crossorigin="anonymous"/);
  assert.match(indexHtml, /id="audio-radio"/);
  assert.match(indexHtml, /src="\/player\/prefs\.js"/);
  assert.match(indexHtml, /src="\/player\/dsp\.js"/);
  assert.match(indexHtml, /class="skip-link"/);
  assert.match(indexHtml, /id="sr-announcer"/);
  assert.match(indexHtml, /id="btn-open-settings"/);

  const allowedAppUrls = new Set([
    'https://github.com/winters27/octo-player/releases/latest',
    'https://octoplayer.app/testflight/',
    'https://winters27.github.io/octo/fdroid/',
    'https://github.com/winters27/octo-player',
  ]);
  for (const [name, src] of [
    ['index.html', indexHtml],
    ['player.css', playerCss],
    ['prefs.js', prefsSrc],
    ['dsp.js', dspSrc],
    ['subsonic.js', subsonicSrc],
    ['radio_mix.js', radioMixSrc],
    ['engine.js', engineSrc],
    ['wash.js', washSrc],
    ['manifest.webmanifest', manifestSrc],
    ['sw.js', swSrc],
  ]) {
    assert.doesNotMatch(src, /https?:\/\//, `${name} must not contain external URLs`);
  }
  const appUrls = appSrc.match(/https?:\/\/[^\s'"<>]+/g) || [];
  for (const url of allowedAppUrls) assert.ok(appUrls.includes(url), `app.js includes the official Octo app URL ${url}`);
  for (const url of appUrls) {
    assert.ok(allowedAppUrls.has(url), `unexpected external URL in app.js: ${url}`);
  }
});

test('Afterglow visual polish invariants stay enforced across mobile, Daylight, OLED, EQ, and Signal Path', () => {
  // Mobile dock uses theme tokens and inset progress pill strictly >= border-radius (18px)
  const mobileBlock = playerCss.slice(playerCss.indexOf('@media (max-width: 768px)'));
  assert.match(mobileBlock, /\.dock\s*\{[^}]*background:\s*var\(--dock-bg\)/);
  assert.match(mobileBlock, /\.dock\s*\{[^}]*border-radius:\s*18px/);
  assert.match(mobileBlock, /\.dock-mobile-progress\s*\{[^}]*left:\s*18px;[^}]*right:\s*18px;[^}]*bottom:\s*5px;[^}]*background:\s*var\(--rim\)/);

  // Desktop chrome: no caged brand mark, the account trigger and its menu actions keep their
  // hooks (the trigger now also carries the glaze material classes), artwork-reactive dock wash
  assert.doesNotMatch(playerCss, /\.brand-logo\s*\{[^}]*border-radius:\s*50%/);
  assert.match(indexHtml, /class="sidebar-foot-actions"/);
  assert.match(indexHtml, /class="sidebar-account[ "]/);
  assert.match(indexHtml, /id="sidebar-avatar"/);
  assert.match(playerCss, /\.dock::before\s*\{[^}]*var\(--glow-1\)/);
  assert.match(playerCss, /\.settings-shell\s*\{[^}]*grid-template-columns:\s*208px/);
  assert.match(playerCss, /\.settings-select\s*\{[^}]*min-width:\s*228px/);

  // 10-band EQ sliders use absolute 50%/50% centering before -90deg rotation
  assert.match(playerCss, /\.eq-slider-slot\s*\{[^}]*position:\s*relative/);
  assert.match(playerCss, /\.eq-slider\s*\{[^}]*translate\(-50%,\s*-50%\)\s*rotate\(-90deg\)/);

  // Wide modals stay within backdrop padding and stack select rows on mobile
  assert.match(playerCss, /\.modal-card\.modal-wide\s*\{[^}]*width:\s*min\(760px,\s*100%\)/);
  assert.match(mobileBlock, /\.settings-row:has\(\.settings-select\)\s*\{[^}]*flex-direction:\s*column/);

  // Signal Path connector attaches per-node (:not(:last-child)::after) with zero overshoot
  assert.match(playerCss, /\.signal-node:not\(:last-child\)::after/);
  assert.doesNotMatch(playerCss, /\.signal-nodes::before/);

  // History tab header updates and Settings rail uses local SVG icons
  assert.match(appSrc, /showHistory \? `Recently Played\$\{on\}` : `Up Next\$\{on\}`/);
  assert.match(appSrc, /icon:\s*'pi-volume'/);
  assert.match(appSrc, /icon:\s*'pi-keyboard'/);
  assert.doesNotMatch(appSrc, /\u2014/);
  assert.doesNotMatch(playerCss, /\u2014/);

  // Authentic Octo Winters' Glass visual language: zero teal/cyan remnants anywhere in /player/
  const tealRe = /34d6cb|5de4db|2dd4bf|14b8a6|0d7a73|0a5f59|52,\s*214,\s*203|13,\s*122,\s*115|45,\s*212,\s*191/i;
  for (const [name, src] of [
    ['player.css', playerCss],
    ['app.js', appSrc],
    ['index.html', indexHtml],
    ['prefs.js', prefsSrc],
    ['dsp.js', dspSrc],
    ['subsonic.js', subsonicSrc],
    ['radio_mix.js', radioMixSrc],
    ['engine.js', engineSrc],
  ]) {
    assert.doesNotMatch(src, tealRe, `${name} must use Winters Glass palette instead of teal/cyan`);
  }
  assert.match(playerCss, /--bg:\s*#0c0c0d/);
  assert.match(playerCss, /--accent:\s*#97b1b9/);
  assert.match(playerCss, /--accent:\s*#3b5866/);
  assert.match(playerCss, /text-rendering:\s*geometricPrecision/);
  assert.match(playerCss, /\.toast-art\s*\{/);
  assert.match(appSrc, /toast-art/);
  assert.match(appSrc, /engine\.getSnapshot\?\.\(\)\?\.track/);
  assert.match(appSrc, /host\.children\.length >= 2/);
});

// 24x24 RGBA pixels of one color, the size sampleArtLight draws a cover at
const flatCover = (r, g, b) => {
  const px = new Uint8ClampedArray(24 * 24 * 4);
  for (let i = 0; i < px.length; i += 4) { px[i] = r; px[i + 1] = g; px[i + 2] = b; px[i + 3] = 255; }
  return px;
};
const rgbOf = s => s.split(' ').map(Number);

test('artwork light is one normalized hue: orange stays light, grey stays neutral, black says nothing', () => {
  // A burnt-orange cover must not brown the page: its light sits at the warm lightness, so
  // every channel stays well clear of the muddy range, and red still leads
  const orange = App.artLightFromPixels(flatCover(180, 90, 20));
  assert.equal(orange.neutral, false);
  assert.ok(orange.hue >= 40 && orange.hue <= 110, `orange hue ${orange.hue} reads as warm`);
  const [or, og, ob] = rgbOf(orange.light);
  assert.ok(or > og && og > ob, 'orange light keeps its hue order');
  assert.ok((or + og + ob) / 3 > 150, `orange light ${orange.light} is light, not brown`);

  // A grey cover gives the neutral light, not a tint pulled from noise
  const grey = App.artLightFromPixels(flatCover(120, 122, 121));
  assert.equal(grey.neutral, true);
  assert.equal(grey.light, '196 204 208');

  // An all-black cover has no hue to give
  assert.equal(App.artLightFromPixels(flatCover(4, 4, 6)).neutral, true);

  // A deep blue keeps its hue and gains the fixed lightness, and every value is a valid "r g b"
  const blue = App.artLightFromPixels(flatCover(20, 40, 160));
  const [br, bg, bb] = rgbOf(blue.light);
  assert.ok(bb > br && bb > bg, 'blue light stays blue');
  for (const key of ['light', 'glow', 'tint', 'ink']) {
    assert.match(blue[key], /^\d{1,3} \d{1,3} \d{1,3}$/);
    assert.ok(rgbOf(blue[key]).every(v => v >= 0 && v <= 255));
  }
  // Light is lighter than glow, glow lighter than ink
  const lum = s => rgbOf(s).reduce((a, v) => a + v, 0);
  assert.ok(lum(blue.tint) > lum(blue.light) && lum(blue.light) > lum(blue.glow) && lum(blue.glow) > lum(blue.ink));
});

test('Lens: floating frosted glass bar, glaze containers with shaded controls, nothing blurred from a cover', () => {
  assert.match(playerCss, /\.dock\s*\{[^}]*border-radius:\s*18px/);
  assert.match(playerCss, /\.dock-art\s*\{[^}]*border-radius:\s*11px/);
  assert.match(playerCss, /\.dock-progress\s*\{[^}]*opacity:\s*1/);
  assert.doesNotMatch(playerCss, /\.dock-progress\s*\{[^}]*opacity:\s*0\s*;/);
  assert.match(indexHtml, /class="dock glaze frosted" id="player-dock"/);
  // Play sits in a progress ring drawn with pathLength 100, fed by the tick
  assert.match(indexHtml, /id="dock-ring-fill"[^>]*pathLength="100"/);
  assert.match(appSrc, /ringFill\.style\.strokeDashoffset = \(100 - pct\)/);
  // Glaze specular fades at both ends; selected nav and tabs are shaded, not a second pane
  assert.match(playerCss, /\.glaze::after,\s*\.btn::after\s*\{[^}]*mask-image:\s*linear-gradient\(90deg, transparent, #000 50%, transparent\)/);
  assert.match(playerCss, /\.nav-item\.active\s*\{[^}]*background:\s*var\(--shade\)/);
  assert.match(playerCss, /\.mobile-tab\.active\s*\{[^}]*background:\s*var\(--shade\)/);
  // Navigation is Home, Library, Favorites, Radio; Library owns albums, artists and playlists
  for (const label of ['Home', 'Library', 'Favorites', 'Radio']) assert.match(indexHtml, new RegExp(`<span>${label}</span>`));
  assert.equal((indexHtml.match(/data-group="library"/g) || []).length, 1);
  assert.match(indexHtml, /data-nav-group="library"/);
  assert.match(appSrc, /libraryTabs\('albums'\)/);
  assert.match(appSrc, /libraryTabs\('artists'\)/);
  assert.match(appSrc, /libraryTabs\('playlists'\)/);
  // Phones: the slab is concentric with the mini player inside it (30 = 12 + 18)
  const mobileBlock = playerCss.slice(playerCss.indexOf('@media (max-width: 768px)'));
  assert.match(mobileBlock, /\.slab\s*\{[^}]*border-radius:\s*30px/);
  // The light is a normalized color, never a blurred cover image
  assert.doesNotMatch(appSrc, /ambientArt\.style\.backgroundImage|immBgArt\.style\.backgroundImage/);
  assert.doesNotMatch(appSrc, /class="detail-hero-bg" style=/);
  assert.doesNotMatch(playerCss, /\.imm-bg-art\s*\{[^}]*filter:\s*blur/);
  assert.doesNotMatch(playerCss, /\.ambient-art\s*\{[^}]*filter:\s*blur/);
});

test('engine ignores timeupdate while pendingMeta is active on resumed direct track', async () => {
  const listeners = new Map();
  const audio = {
    src: '',
    paused: true,
    volume: 1,
    muted: false,
    currentTime: 0,
    duration: 240,
    addEventListener(type, fn) {
      if (!listeners.has(type)) listeners.set(type, []);
      listeners.get(type).push(fn);
    },
    removeEventListener(type, fn) {
      const list = listeners.get(type) || [];
      const idx = list.indexOf(fn);
      if (idx >= 0) list.splice(idx, 1);
    },
    removeAttribute(attr) { if (attr === 'src') this.src = ''; },
    emit(type) { for (const fn of [...(listeners.get(type) || [])]) fn(); },
    load() {},
    play() { this.paused = false; this.emit('play'); return Promise.resolve(); },
    pause() { this.paused = true; this.emit('pause'); },
  };
  let tickCount = 0;
  const client = {
    isSignedIn: () => true,
    getQuality: () => ({ key: 'original', shortLabel: 'Original', format: 'raw', maxBitRate: 0 }),
    resolveStream: () => ({ format: 'raw', maxBitRate: 0, isTranscoded: false, label: 'Original' }),
    streamUrl: id => `/rest/stream?id=${id}`,
    coverArtUrl: id => `/rest/getCoverArt?id=${id}`,
    scrobble: () => Promise.resolve(),
    savePlayQueue: () => Promise.resolve(),
    getPlayQueue: async () => ({
      current: 's1',
      position: 84000,
      entry: [{ id: 's1', title: 'Resumed Track', duration: 240, suffix: 'flac' }],
    }),
  };

  const eng = Eng.createEngine({
    audio,
    client,
    onTick: () => { tickCount += 1; },
  });

  await eng.restoreSavedQueue();
  assert.equal(eng.getSnapshot().currentTime, 84);
  eng.play();

  audio.currentTime = 0;
  audio.emit('timeupdate');
  assert.equal(eng.getSnapshot().currentTime, 84);
  assert.equal(tickCount, 0);

  audio.emit('loadedmetadata');
  assert.equal(audio.currentTime, 84);
  audio.currentTime = 85;
  audio.emit('timeupdate');
  assert.equal(eng.getSnapshot().currentTime, 85);
  assert.equal(tickCount, 1);
});

test('motion system markup, zero-jolt play stack, buffering arc, back arrow, and CSS transitions', () => {
  assert.match(indexHtml, /id="imm-close"[^>]*aria-label="Back"[^>]*title="Back \(Esc\)"[\s\S]*?<use href="#pi-back"\/>/);
  assert.match(indexHtml, /id="dock-play"[\s\S]*?class="play-icon-stack"[\s\S]*?class="ic ic-play"[\s\S]*?class="ic ic-pause"/);
  assert.match(indexHtml, /id="imm-play"[\s\S]*?class="play-icon-stack"[\s\S]*?class="ic ic-play"[\s\S]*?class="ic ic-pause"/);
  assert.match(indexHtml, /class="play-ring-svg"[\s\S]*?class="play-ring-fill"[\s\S]*?class="play-ring-busy"[^>]*pathLength="100"/);

  assert.doesNotMatch(appSrc, /dockPlay\.innerHTML\s*=/);
  assert.doesNotMatch(appSrc, /immPlay\.innerHTML\s*=/);
  assert.match(appSrc, /syncBufferingVisual/);
  assert.match(appSrc, /ringFill\.style\.transition = 'none'/);
  assert.match(appSrc, /function openOverlay\(/);
  assert.match(appSrc, /function closeOverlay\(/);
  assert.match(appSrc, /function prefersReducedMotion\(/);
  assert.match(appSrc, /function animateStage\(/);

  assert.match(playerCss, /\.play-icon-stack\s*\{/);
  assert.match(playerCss, /\.play-ring-busy\s*\{/);
  assert.match(playerCss, /\.immersive\.is-open\s*\{/);
  assert.match(playerCss, /\.immersive\.is-closing\s*\{/);
  assert.match(playerCss, /\.immersive\[data-playing="false"\]\s+\.imm-art-frame\s*\{/);
  assert.match(playerCss, /\.drawer-backdrop\.is-closing\s*\{/);
  assert.match(playerCss, /\.modal-backdrop\.is-closing\s*\{/);
  assert.match(playerCss, /\.toast\.is-leaving\s*\{/);
  assert.match(playerCss, /\.stage\.is-entering\s*\{/);
  assert.match(playerCss, /\.songs-col-head\s*\{/);
  assert.match(playerCss, /html\[data-theme="oled"\]\s+\.songs-filter-pill/);
  assert.match(playerCss, /html\[data-theme="daylight"\]\s+\.songs-filter-pill\[aria-pressed="true"\]/);
  assert.match(playerCss, /html\[data-motion="reduced"\]/);
  assert.match(playerCss, /@media \(prefers-reduced-motion: reduce\)/);
  assert.doesNotMatch(playerCss, /\.play-pill\[aria-busy="true"\]::after/);
});

test('classic library sort helpers order songs and artists cleanly with missing values at bottom', () => {
  const sampleSongs = [
    { id: '1', title: 'Track 10', artist: 'B', album: 'Beta', created: '2024-01-01T00:00:00Z', playCount: 0, userRating: 0, year: 0, duration: 180 },
    { id: '2', title: 'Track 2', artist: 'A', album: 'Alpha', created: '2025-05-01T00:00:00Z', playCount: 42, userRating: 5, year: 2023, duration: 240 },
    { id: '3', title: 'Track 1', artist: '', album: '', created: '', playCount: 5, userRating: 3, year: 1999, duration: 120 },
  ];
  assert.deepEqual(App.sortClassicSongs(sampleSongs, 'title', 'asc').map(s => s.id), ['3', '2', '1']);
  assert.deepEqual(App.sortClassicSongs(sampleSongs, 'title', 'desc').map(s => s.id), ['1', '2', '3']);
  assert.deepEqual(App.sortClassicSongs(sampleSongs, 'artist', 'asc').map(s => s.id), ['2', '1', '3']);
  assert.deepEqual(App.sortClassicSongs(sampleSongs, 'playCount', 'desc').map(s => s.id), ['2', '3', '1']);
  assert.deepEqual(App.sortClassicSongs(sampleSongs, 'playCount', 'asc').map(s => s.id), ['3', '2', '1']);
  assert.deepEqual(App.sortClassicSongs(sampleSongs, 'rating', 'desc').map(s => s.id), ['2', '3', '1']);
  assert.deepEqual(App.sortClassicSongs(sampleSongs, 'year', 'desc').map(s => s.id), ['2', '3', '1']);
  assert.deepEqual(App.sortClassicSongs(sampleSongs, 'created', 'desc').map(s => s.id), ['2', '1', '3']);
  assert.deepEqual(App.sortClassicSongs(sampleSongs, 'duration', 'asc').map(s => s.id), ['3', '1', '2']);
  assert.equal(App.fmtCompactDuration(0), '');
  assert.equal(App.fmtCompactDuration(240), '4m');
  assert.equal(App.fmtCompactDuration(3840), '1h 04m');
  assert.equal(App.fmtCompactDuration(58320), '16h 12m');

  const sampleArtists = [
    { id: 'a1', name: 'Zeta', albumCount: 2 },
    { id: 'a2', name: 'Alpha', albumCount: 1, starred: '2025-01-01T00:00:00Z' },
    { id: 'a3', name: 'Beta', albumCount: 9 },
  ];
  assert.deepEqual(App.sortClassicArtists(sampleArtists, 'az').map(a => a.id), ['a2', 'a3', 'a1']);
  assert.deepEqual(App.sortClassicArtists(sampleArtists, 'za').map(a => a.id), ['a1', 'a3', 'a2']);
  assert.deepEqual(App.sortClassicArtists(sampleArtists, 'albums').map(a => a.id), ['a3', 'a1', 'a2']);
  assert.deepEqual(App.sortClassicArtists(sampleArtists, 'starred').map(a => a.id), ['a2']);
});

test('parseCreatedTimestamp normalizes nanosecond ISO timestamps and sortClassicSongs breaks created ties by album, disc, track, and title', () => {
  assert.equal(
    App.parseCreatedTimestamp('2026-11-22T04:06:25.307227235Z'),
    Date.parse('2026-11-22T04:06:25.307Z'),
  );
  assert.equal(
    App.parseCreatedTimestamp('2026-11-22T04:06:25.307227235+02:00'),
    Date.parse('2026-11-22T04:06:25.307+02:00'),
  );
  assert.equal(Number.isNaN(App.parseCreatedTimestamp('')), true);

  const sameInstant = '2026-11-22T04:06:25.307227235Z';
  const songs = [
    { id: 'd2-t1', title: 'Disc Two Opener', album: 'Alpha', discNumber: 2, track: 1, created: sameInstant },
    { id: 'd1-t2', title: 'Second Track', album: 'Alpha', discNumber: 1, track: 2, created: sameInstant },
    { id: 'd1-t1', title: 'First Track', album: 'Alpha', discNumber: 1, track: 1, created: sameInstant },
    { id: 'beta-t1', title: 'Beta Track', album: 'Beta', discNumber: 1, track: 1, created: sameInstant },
    { id: 'newest', title: 'Latest Single', album: 'Zeta', discNumber: 1, track: 1, created: '2026-11-22T04:06:25.900123456Z' },
    { id: 'missing', title: 'No Date', album: 'AAA', discNumber: 1, track: 1, created: '' },
  ];
  assert.deepEqual(
    App.sortClassicSongs(songs, 'created', 'desc').map(s => s.id),
    ['newest', 'd1-t1', 'd1-t2', 'd2-t1', 'beta-t1', 'missing'],
  );
  assert.match(appSrc, /decoding="async"/);
});

test('Octo desktop glass dock and full player alignment: face-value scrubber, clean Play, volume row, and centered toggle', () => {
  assert.match(playerCss, /--dock-h:\s*86px/);
  assert.match(playerCss, /--dock-w:\s*1000px/);
  assert.match(playerCss, /--dock-gap:\s*18px/);
  assert.match(playerCss, /\.dock-body\s*\{[^}]*flex-direction:\s*column/);
  assert.match(playerCss, /\.dock-line\s*\{[^}]*grid-template-columns:\s*minmax\(0,\s*1fr\)\s+auto\s+minmax\(0,\s*1fr\)/);
  assert.match(playerCss, /\.play-ring-svg\s*\{[^}]*display:\s*none/);
  assert.match(playerCss, /\.play-pill\[data-buffering="true"\]::after\s*\{[^}]*inset:\s*-4px/);
  assert.match(playerCss, /\.dock-progress\s*\{[^}]*opacity:\s*1;[^}]*pointer-events:\s*auto/);
  assert.match(playerCss, /body:not\(\.has-track\)\s+\.dock-progress \.seek-wrap\s*\{[^}]*opacity:\s*0\.42/);
  assert.doesNotMatch(playerCss, /\.dock:has\([^)]*\)\s+\.dock-sub\s*\{[^}]*opacity:\s*0/);
  assert.match(playerCss, /\.dock-art\s*\{[^}]*width:\s*58px;[^}]*height:\s*58px;[^}]*border-radius:\s*11px/);

  const mobileBlock = playerCss.slice(playerCss.indexOf('@media (max-width: 768px)'));
  assert.match(mobileBlock, /\.dock-art\s*\{[^}]*width:\s*42px;[^}]*height:\s*42px;[^}]*border-radius:\s*9px/);
  assert.match(mobileBlock, /\.dock \.play-pill\s*\{[^}]*width:\s*36px;[^}]*height:\s*36px/);
  assert.match(mobileBlock, /\.dock-mobile-progress\s*\{[^}]*height:\s*3px/);
  assert.match(mobileBlock, /\.dock-mobile-progress-fill\s*\{[^}]*display:\s*block/);

  assert.match(indexHtml, /id="imm-seek-wrap"[\s\S]*?id="imm-seek"[\s\S]*?id="imm-seek-tip"/);
  assert.match(indexHtml, /<button[^>]*class="time-label time-toggle"[^>]*id="imm-duration"/);
  assert.match(indexHtml, /id="imm-vol-wrap"[\s\S]*?id="imm-vol-down"[\s\S]*?id="imm-volume"[\s\S]*?id="imm-vol-up"/);

  assert.match(appSrc, /bindSeekTooltip\(\$\('imm-seek-wrap'\),\s*\$\('imm-seek-tip'\),\s*\$\('imm-seek'\)\)/);
  assert.match(appSrc, /\$\('imm-duration'\)\?\.addEventListener\('click',\s*toggleShowRemaining\)/);
  assert.match(appSrc, /\$\('imm-volume'\)\?\.addEventListener\('input'/);
  assert.match(appSrc, /\$\('imm-vol-down'\)\?\.addEventListener\('click'/);
  assert.match(appSrc, /\$\('imm-vol-up'\)\?\.addEventListener\('click'/);
  assert.match(appSrc, /\$\('imm-vol-wrap'\)\?\.addEventListener\('wheel'/);
  assert.match(appSrc, /function setImmersiveTab\(tab,\s*\{\s*allowToggle = false\s*\} = \{\}\)/);
  assert.match(appSrc, /view\?\.classList\.toggle\('is-centered',\s*ui\.immPanelHidden\)/);
  assert.match(appSrc, /dockPlay\.dataset\.buffering = 'true'/);

  assert.match(playerCss, /\.imm-vol-wrap\s*\{[^}]*display:\s*flex/);
  assert.match(playerCss, /\.imm-right\s*\{[^}]*border-radius:\s*20px/);
  assert.match(playerCss, /\.immersive\.is-centered\s+\.imm-grid\s*\{[^}]*grid-template-columns:\s*minmax\(0,\s*1fr\)/);
  assert.match(playerCss, /\.immersive\.is-centered\s+\.imm-right\s*\{[^}]*display:\s*none/);
});

test('Full-page settings routing, topbar Settings access, live playback broadcast, dynamic favicon, and verified Octo Apps showcase', () => {
  assert.deepEqual({ ...App.parseRouteHash('#/settings') }, { name: 'settings', tab: 'playback' });
  assert.deepEqual({ ...App.parseRouteHash('#/settings/apps') }, { name: 'settings', tab: 'apps' });
  assert.deepEqual({ ...App.parseRouteHash('#/settings/eq') }, { name: 'settings', tab: 'eq' });
  assert.deepEqual({ ...App.parseRouteHash('#/settings/shortcuts') }, { name: 'settings', tab: 'shortcuts' });
  assert.deepEqual({ ...App.parseRouteHash('#/settings/unknown') }, { name: 'settings', tab: 'playback' });

  assert.match(indexHtml, /id="btn-topbar-settings"[^>]*data-view="settings"/);
  assert.match(indexHtml, /id="btn-open-apps"/);
  assert.match(indexHtml, /id="pi-device"/);

  assert.equal(App.LIVE_STATE_KEY, 'octo.player.liveState.v1');
  const store = new Map();
  const storage = {
    getItem: k => (store.has(k) ? store.get(k) : null),
    setItem: (k, v) => store.set(k, String(v)),
    removeItem: k => store.delete(k),
  };
  const posted = [];
  const channel = { postMessage: msg => posted.push(msg) };
  const sampleState = { title: 'Test Song', artist: 'Test Artist', coverUrl: '/rest/getCoverArt?id=1', playing: true, updatedAt: 1234 };
  App.publishLiveState(sampleState, storage, channel);
  assert.deepEqual(JSON.parse(store.get(App.LIVE_STATE_KEY)), sampleState);
  assert.equal(posted.length, 1);
  assert.equal(posted[0].type, 'liveState');
  assert.equal(posted[0].state.title, 'Test Song');

  App.publishLiveState(null, storage, channel);
  assert.equal(store.has(App.LIVE_STATE_KEY), false);
  assert.equal(posted[1].state, null);

  let lastImg = null;
  class FakeImage {
    constructor() {
      this.crossOrigin = '';
      this.naturalWidth = 100;
      this.naturalHeight = 100;
      this.onload = null;
      this.onerror = null;
      lastImg = this;
    }
    set src(val) {
      this._src = val;
    }
    get src() {
      return this._src;
    }
  }
  const fakeLink = { href: '/Assets/octo_logo.png' };
  const fakeDoc = {
    defaultView: { Image: FakeImage },
    querySelector: sel => (sel === 'link[rel="icon"]' ? fakeLink : null),
    createElement: tag => {
      if (tag !== 'canvas') return {};
      return {
        width: 0,
        height: 0,
        getContext: () => ({
          beginPath() {},
          moveTo() {},
          lineTo() {},
          quadraticCurveTo() {},
          closePath() {},
          clip() {},
          drawImage() {},
        }),
        toDataURL: () => 'data:image/png;base64,FAVICON',
      };
    },
  };
  const favState = { lastUrl: null, seq: 0 };
  assert.equal(App.updateDynamicFavicon(fakeDoc, '/rest/getCoverArt?id=a1', favState), true);
  assert.equal(lastImg.crossOrigin, 'anonymous');
  lastImg.onload();
  assert.equal(fakeLink.href, 'data:image/png;base64,FAVICON');
  assert.equal(App.updateDynamicFavicon(fakeDoc, '/rest/getCoverArt?id=a1', favState), false);
  assert.equal(App.updateDynamicFavicon(fakeDoc, '/rest/getCoverArt?id=broken', favState), true);
  lastImg.onerror();
  assert.equal(fakeLink.href, '/Assets/octo_logo.png');
  assert.equal(App.updateDynamicFavicon(fakeDoc, '', favState), true);
  assert.equal(fakeLink.href, '/Assets/octo_logo.png');

  assert.equal(App.OCTO_APP_URLS.releases, 'https://github.com/winters27/octo-player/releases/latest');
  assert.equal(App.OCTO_APP_URLS.fdroid, 'https://winters27.github.io/octo/fdroid/');
  assert.equal(App.OCTO_APP_URLS.fdroidRepo, undefined);
  assert.equal(App.OCTO_APP_URLS.source, 'https://github.com/winters27/octo-player');
  assert.match(appSrc, /function showSettings\(/);
  assert.doesNotMatch(appSrc, /data-copy-fdroid|Copy F-Droid repo|fingerprint=/);
  assert.doesNotMatch(playerCss, /\.apps-card-foot/);
  assert.match(playerCss, /\.settings-page-shell\s*\{/);
  assert.match(playerCss, /\.apps-showcase-grid\s*\{/);
});

test('buffering clears on pause, clearQueue, removeAt empty, and signOut; showSettings dismisses overlays; immersive queue forces Up Next', () => {
  const makeAudio = () => {
    const listeners = new Map();
    return {
      src: '',
      volume: 1,
      paused: true,
      currentTime: 0,
      duration: 180,
      playbackRate: 1,
      addEventListener(ev, fn) {
        if (!listeners.has(ev)) listeners.set(ev, []);
        listeners.get(ev).push(fn);
      },
      removeEventListener(ev, fn) {
        listeners.set(ev, (listeners.get(ev) || []).filter(f => f !== fn));
      },
      emit(ev) {
        for (const fn of [...(listeners.get(ev) || [])]) fn();
      },
      load() {},
      removeAttribute(name) { if (name === 'src') this.src = ''; },
      play() { this.paused = false; this.emit('play'); return Promise.resolve(); },
      pause() { this.paused = true; this.emit('pause'); },
    };
  };
  const deckA = makeAudio();
  const deckB = makeAudio();
  const radio = makeAudio();
  const client = {
    streamUrl: id => `/rest/stream?id=${id}`,
    isSignedIn: () => false,
    getQuality: () => ({ key: 'original', shortLabel: 'Original' }),
  };
  const eng = Eng.createEngine({ client, audio: deckA, audioB: deckB, radioAudio: radio });

  eng.playTracks([{ id: 't1', title: 'Track 1', duration: 180 }], 0);
  deckA.emit('playing');
  assert.equal(eng.getSnapshot().loading, false);

  deckA.emit('waiting');
  assert.equal(eng.getSnapshot().loading, true);
  deckA.emit('pause');
  assert.equal(eng.getSnapshot().playing, false);
  assert.equal(eng.getSnapshot().loading, false);

  deckA.emit('waiting');
  assert.equal(eng.getSnapshot().loading, true);
  eng.clearQueue();
  assert.equal(eng.getSnapshot().loading, false);

  eng.playTracks([{ id: 't2', title: 'Track 2', duration: 200 }], 0);
  deckA.emit('waiting');
  assert.equal(eng.getSnapshot().loading, true);
  eng.removeAt(0);
  assert.equal(eng.getSnapshot().loading, false);

  eng.playRadio({ name: 'Jazz FM', streamUrl: 'https://radio.example/stream' });
  radio.emit('waiting');
  assert.equal(eng.getSnapshot().loading, true);
  radio.emit('pause');
  assert.equal(eng.getSnapshot().loading, false);

  assert.match(appSrc, /syncBufferingVisual\(Boolean\(snap\.loading && \(track \|\| radio\)\)\)/);
  assert.match(appSrc, /function signOutUser\(\)[\s\S]*?syncBufferingVisual\(false\)/);
  assert.match(appSrc, /function showSettings\([\s\S]*?if \(isOverlayActive\(\$\('immersive-view'\)\)\) setImmersiveOpen\(false\);[\s\S]*?if \(isOverlayActive\(\$\('queue-drawer-backdrop'\)\)\) toggleQueueDrawer\(false\);/);
  assert.match(appSrc, /renderQueueList\(queuePanel,\s*engine\.getSnapshot\(\),\s*true\)/);
  assert.match(appSrc, /renderQueueList\(\$\('imm-queue-panel'\),\s*engine\.getSnapshot\(\),\s*true\)/);
});

test('undecorated play/heart/back controls, Firefox-proof overlay keyframes, sliding nav thumb, and dashboard shortcut', () => {
  const immCloseTag = indexHtml.match(/<button[^>]*id="imm-close"[^>]*>/)?.[0] || '';
  const immHeartTag = indexHtml.match(/<button[^>]*id="imm-heart"[^>]*>/)?.[0] || '';
  const immPlayTag = indexHtml.match(/<button[^>]*id="imm-play"[^>]*>/)?.[0] || '';
  assert.ok(immCloseTag && immHeartTag && immPlayTag);
  for (const tag of [immCloseTag, immHeartTag, immPlayTag]) {
    assert.doesNotMatch(tag, /\b(glaze|frosted|lit)\b/);
  }
  assert.match(immCloseTag, /class="icon-btn"/);
  assert.match(immHeartTag, /class="icon-btn"/);
  assert.match(immPlayTag, /class="play-pill play-pill-lg"/);

  assert.match(playerCss, /\.play-pill\s*\{[^}]*background-color:\s*transparent;[^}]*box-shadow:\s*none/);
  assert.doesNotMatch(playerCss, /\.play-pill-lg\.glaze\b/);
  assert.match(playerCss, /\.play-pill-lg\s*\{[^}]*width:\s*60px;[^}]*height:\s*60px;[^}]*background-color:\s*transparent;[^}]*box-shadow:\s*none/);
  assert.match(playerCss, /\.imm-head #imm-heart\s*\{[^}]*background:\s*transparent;[^}]*box-shadow:\s*none/);
  assert.match(playerCss, /\.imm-top #imm-close\s*\{[^}]*background:\s*transparent;[^}]*box-shadow:\s*none/);

  for (const kf of [
    'immOverlayIn',
    'immOverlayOut',
    'immArtEnter',
    'backdropIn',
    'backdropOut',
    'drawerSlideIn',
    'drawerSlideOut',
    'drawerSheetIn',
    'drawerSheetOut',
    'modalCardIn',
    'modalCardOut',
    'menuOut',
    'nudgeLeft',
    'nudgeRight',
  ]) {
    assert.match(playerCss, new RegExp(`@keyframes ${kf}\\s*\\{`), `missing @keyframes ${kf}`);
  }
  assert.match(appSrc, /el\.addEventListener\('animationend',\s*onEnd\)/);
  assert.match(appSrc, /el\.removeEventListener\('animationend',\s*entry\.onEnd\)/);
  assert.match(appSrc, /closeOverlay\(menu,\s*160\)/);
  assert.match(appSrc, /function syncSlidingThumb\(/);
  assert.match(appSrc, /function triggerNudge\(/);

  assert.match(indexHtml, /<nav class="nav-list" data-orient="vertical">\s*<span class="nav-pill-thumb" id="nav-pill-thumb" aria-hidden="true"><\/span>/);
  assert.match(indexHtml, /id="queue-tabs-thumb"/);
  assert.match(indexHtml, /id="imm-tabs-thumb"/);
  assert.match(playerCss, /\.nav-pill-thumb\s*\{/);
  assert.match(playerCss, /\.nav-list\.has-thumb\s+\.nav-item\.active\s*\{[^}]*background:\s*transparent/);

  assert.match(indexHtml, /<a class="sidebar-dashboard-card" id="btn-topbar-admin" href="\/admin" aria-label="Return to server dashboard" title="Return to server dashboard" hidden>/);
  assert.match(indexHtml, /class="sidebar-dashboard-emblem"[\s\S]*?#pi-sliders[\s\S]*?class="sidebar-dashboard-title">Server dashboard<[\s\S]*?class="sidebar-dashboard-sub">Return to server<[\s\S]*?class="sidebar-dashboard-arrow"[\s\S]*?#pi-back/);
  assert.match(playerCss, /\.sidebar-dashboard-card\s*\{/);
  assert.match(playerCss, /body\.sidebar-rail \.sidebar-dashboard-card\s*\{[^}]*width:\s*40px;[^}]*height:\s*40px/);
  assert.match(playerCss, /\.drawer-backdrop\.is-closing\s*\{[^}]*animation:\s*backdropOut 210ms/);
  assert.match(playerCss, /\.modal-backdrop\.is-closing\s*\{[^}]*animation:\s*backdropOut 180ms/);
  assert.match(indexHtml, /id="sidebar-admin-link" href="\/admin" role="menuitem">[\s\S]*?<span>Server dashboard<\/span>/);
  assert.doesNotMatch(indexHtml, /<span>Server admin<\/span>/);
  assert.match(appSrc, /const topbarAdmin = \$\('btn-topbar-admin'\);\s*if \(topbarAdmin\) topbarAdmin\.hidden = prof\.adminRole === false;/);
  assert.match(appSrc, /\/admin#migration/);
  assert.doesNotMatch(appSrc, /\/admin#subsonic\/move-to-octo-hub/);
});

test('Octo Desktop left glass sidebar structure, rail collapse, collapsible groups, live playlists, and dock alignment', () => {
  assert.match(indexHtml, /<aside class="sidebar" id="app-sidebar" aria-label="Library navigation">/);
  assert.match(indexHtml, /id="btn-sidebar-rail"/);
  assert.match(indexHtml, /id="btn-sidebar-search-rail"/);
  assert.match(indexHtml, /id="global-search"/);
  assert.match(indexHtml, /id="search-clear"/);
  assert.match(indexHtml, /data-nav-group="library"/);
  assert.match(indexHtml, /data-nav-group="yours"/);
  assert.match(indexHtml, /class="nav-group sidebar-playlists" data-nav-group="playlists"/);
  assert.doesNotMatch(indexHtml, /class="[^"]*sidebar-playlists[^"]*"[^>]*\bhidden\b/);
  assert.match(indexHtml, /id="sidebar-new-playlist"/);
  assert.match(indexHtml, /id="sidebar-playlist-list"/);
  assert.match(indexHtml, /id="sidebar-nav-attention"[^>]*data-view="attention"[^>]*hidden/);
  assert.match(indexHtml, /id="sidebar-attention-badge"/);
  assert.match(indexHtml, /id="sidebar-nav-wanted"[^>]*data-view="wanted"[^>]*hidden/);
  for (const view of ['home', 'songs', 'albums', 'artists', 'genres', 'favorites', 'recent', 'explore', 'settings']) {
    assert.match(indexHtml, new RegExp(`data-view="${view}"`), `missing sidebar view ${view}`);
  }
  assert.match(indexHtml, /id="btn-topbar-settings"[^>]*data-view="settings"/);
  assert.match(indexHtml, /id="btn-topbar-admin"[^>]*href="\/admin"[^>]*hidden/);
  assert.match(indexHtml, /class="sidebar-account-meta"/);
  assert.doesNotMatch(indexHtml, /class="sidebar-account-meta sr-only"/);
  assert.match(indexHtml, /id="btn-nav-back"/);
  assert.match(indexHtml, /id="btn-nav-forward"/);
  assert.match(indexHtml, /id="mobile-search"/);
  assert.match(indexHtml, /id="btn-mobile-account"/);

  assert.match(playerCss, /--sidebar-w:\s*232px/);
  assert.match(playerCss, /--sidebar-rail-w:\s*64px/);
  assert.match(playerCss, /--sidebar-selected:\s*rgba\(0,\s*0,\s*0,\s*0\.72\)/);
  assert.match(playerCss, /--page-shade:\s*rgba\(12,\s*12,\s*13,\s*0\.34\)/);
  assert.match(playerCss, /\.workspace\s*\{[^}]*margin-left:\s*var\(--sidebar-cur-w\)/);
  assert.match(playerCss, /\.dock\s*\{[^}]*left:\s*calc\(var\(--sidebar-cur-w\)\s*\+\s*\(100vw\s*-\s*var\(--sidebar-cur-w\)\)\s*\/\s*2\)/);
  assert.match(playerCss, /body\.inspector-open \.dock\s*\{[^}]*var\(--sidebar-cur-w\)/);

  assert.match(appSrc, /octo_player_sidebar_rail/);
  assert.match(appSrc, /octo_player_sidebar_groups/);
  assert.deepEqual({ ...App.parseRouteHash('#/genres') }, { name: 'genres' });
  assert.deepEqual({ ...App.parseRouteHash('#/recent') }, { name: 'recent' });
});

test('Desktop Songs FilterBar helpers filter by text, added date, never played, favorites, lossless, rating, genre, and decade', () => {
  const now = Date.parse('2026-12-10T12:00:00Z');
  const songs = [
    { id: 's1', title: 'Midnight Glass', artist: 'Kestrel', album: 'Harbor', genre: 'Electronic', year: 2024, suffix: 'flac', playCount: 12, userRating: 5, starred: '2026-12-01T00:00:00Z', created: '2026-12-08T10:00:00Z' },
    { id: 's2', title: 'Warm Tape', artist: 'Solis', album: 'Drift', genre: 'Jazz', year: 2016, suffix: 'mp3', playCount: 0, userRating: 4, created: '2026-11-20T10:00:00Z' },
    { id: 's3', title: 'Cold Vinyl', artist: 'Marrow', album: 'North', genre: 'Rock', year: 1998, suffix: 'alac', playCount: 0, userRating: 2, created: '2026-04-01T10:00:00Z' },
    { id: 's4', title: 'Old Archive', artist: 'Marrow', album: 'Vault', genre: 'Jazz', year: 1984, suffix: 'wav', playCount: 5, userRating: 3, created: '2024-01-01T10:00:00Z' },
    { id: 's5', title: 'Studio Master', artist: 'Aurelia', album: 'Pulse', genre: 'Electronic', year: 2021, suffix: 'dsf', playCount: 1, userRating: 5, starred: '2026-10-01T00:00:00Z', created: '2026-12-09T10:00:00Z' },
  ];

  assert.equal(App.isLosslessSong({ suffix: 'flac' }), true);
  assert.equal(App.isLosslessSong({ suffix: 'ALAC' }), true);
  assert.equal(App.isLosslessSong({ suffix: 'wav' }), true);
  assert.equal(App.isLosslessSong({ suffix: 'aiff' }), true);
  assert.equal(App.isLosslessSong({ suffix: 'dsd' }), true);
  assert.equal(App.isLosslessSong({ suffix: 'mp3' }), false);
  assert.equal(App.isLosslessSong({ suffix: 'opus' }), false);

  const facets = App.extractSongFilterFacets(songs);
  assert.deepEqual([...facets.genres], ['Electronic', 'Jazz', 'Rock']);
  assert.deepEqual([...facets.decades], [2020, 2010, 1990, 1980]);

  assert.deepEqual(App.applySongFilterRules(songs, { text: 'marrow' }, now).map(s => s.id), ['s3', 's4']);
  assert.deepEqual(App.applySongFilterRules(songs, { rules: { added: 'week' } }, now).map(s => s.id), ['s1', 's5']);
  assert.deepEqual(App.applySongFilterRules(songs, { rules: { added: 'month' } }, now).map(s => s.id), ['s1', 's2', 's5']);
  assert.deepEqual(App.applySongFilterRules(songs, { rules: { added: 'year' } }, now).map(s => s.id), ['s1', 's2', 's3', 's5']);
  assert.deepEqual(App.applySongFilterRules(songs, { rules: { played: 'never' } }, now).map(s => s.id), ['s2', 's3']);
  assert.deepEqual(App.applySongFilterRules(songs, { rules: { favorites: true } }, now).map(s => s.id), ['s1', 's5']);
  assert.deepEqual(App.applySongFilterRules(songs, { rules: { lossless: true } }, now).map(s => s.id), ['s1', 's3', 's4', 's5']);
  assert.deepEqual(App.applySongFilterRules(songs, { rules: { rating: 5 } }, now).map(s => s.id), ['s1', 's5']);
  assert.deepEqual(App.applySongFilterRules(songs, { rules: { rating: 4 } }, now).map(s => s.id), ['s1', 's2', 's5']);
  assert.deepEqual(App.applySongFilterRules(songs, { rules: { genre: 'Jazz' } }, now).map(s => s.id), ['s2', 's4']);
  assert.deepEqual(App.applySongFilterRules(songs, { rules: { decade: 2020 } }, now).map(s => s.id), ['s1', 's5']);
  assert.deepEqual(App.applySongFilterRules(songs, { rules: { lossless: true, played: 'never', decade: 1990 } }, now).map(s => s.id), ['s3']);

  const pills = App.describeSongFilterRules({
    added: 'week',
    played: 'never',
    favorites: true,
    lossless: true,
    rating: 4,
    genre: 'Jazz',
    decade: 2010,
  });
  assert.deepEqual([...pills.map(p => `${p.key}:${p.label}`)], [
    'added:Added in the last week',
    'played:Never played',
    'favorites:Favorites',
    'lossless:Lossless',
    'rating:4+ stars',
    'genre:Jazz',
    'decade:2010s',
  ]);
  assert.deepEqual([...App.describeSongFilterRules({ rating: 5 }).map(p => p.label)], ['5 stars']);

  assert.match(appSrc, /placeholder="Filter these songs"/);
  assert.match(appSrc, /id="songs-add-filter"/);
  assert.match(appSrc, /id="songs-filter-pills"/);
  assert.match(appSrc, /Clear all/);
  assert.match(appSrc, /No songs match these filters/);
  assert.match(playerCss, /\.filter-bar\s*\{/);
  assert.match(playerCss, /\.filter-pill\s*\{/);
  assert.match(playerCss, /\.filter-menu\s*\{/);
});

test('OctoWash Afterglow 3-light ambient handles cover updates, neutral monochrome fallback, reduced-motion pause, 0 FPS grain, and cleanup without curveY', () => {
  assert.equal(Wash.CANVAS_SIZE, 960);
  assert.equal(Wash.DEFAULT_WIDTH, 960);
  assert.equal(Wash.DEFAULT_HEIGHT, 540);
  assert.equal(Wash.IDLE_PALETTE.length, 4);
  assert.ok(Wash.THEME_CONFIG && Wash.THEME_CONFIG.dark && Wash.THEME_CONFIG.oled && Wash.THEME_CONFIG.daylight);
  assert.doesNotMatch(washSrc, /curveY/);
  assert.doesNotMatch(washSrc, /curveSlope/);
  assert.equal(Wash.FRAGMENT_SHADER_SRC, undefined);
  assert.match(indexHtml, /<span class="ambient-light a1"><\/span>/);
  assert.match(indexHtml, /<span class="ambient-light a2"><\/span>/);
  assert.match(indexHtml, /<span class="ambient-light a3"><\/span>/);
  assert.match(indexHtml, /<div class="ambient-veil"><\/div>/);
  assert.match(indexHtml, /<canvas class="ambient-wash" id="ambient-wash-canvas" width="960" height="540" aria-hidden="true"><\/canvas>/);
  assert.match(indexHtml, /<script src="\/player\/wash\.js" defer><\/script>/);
  assert.doesNotMatch(washSrc, /\/\/|\/\*/);
  assert.doesNotMatch(washSrc, /[\u2013\u2014]/);

  assert.deepEqual({ ...Wash.computeCanvasSize(null, null) }, { width: 960, height: 540 });
  assert.deepEqual(
    { ...Wash.computeCanvasSize({ getBoundingClientRect: () => ({ width: 1440, height: 900 }) }, { devicePixelRatio: 1 }) },
    { width: 1440, height: 900 },
  );
  assert.deepEqual(
    { ...Wash.computeCanvasSize({ getBoundingClientRect: () => ({ width: 1440, height: 900 }) }, { devicePixelRatio: 2 }) },
    { width: 1920, height: 1080 },
  );
  assert.deepEqual(
    { ...Wash.computeCanvasSize({ getBoundingClientRect: () => ({ width: 200, height: 120 }) }, { devicePixelRatio: 1 }) },
    { width: 320, height: 240 },
  );

  assert.equal(Wash.computeTargetFps({ hidden: false, glowOff: false, reducedMotion: false, focused: true, playing: true }), 0);
  assert.equal(Wash.computeTargetFps({ hidden: false, glowOff: false, reducedMotion: false, focused: true, playing: false }), 0);

  const motion = Wash.createWashMotion();
  motion.step(0.05, 0.025);
  assert.ok(motion.state.time > 0 && motion.state.time < 0.01);
  assert.ok(motion.getBreathing() >= 0.94 && motion.getBreathing() <= 1.06);

  const pal = Wash.paletteFromPixels(flatCover(180, 70, 220), 24, 24);
  assert.equal(pal.length, 4);
  assert.ok(pal.every(c => c.length === 3 && c.every(v => v >= 0 && v <= 1)));

  const darkVibrant = Wash.afterglowColorsFromPalette(pal, 'dark');
  assert.equal(darkVibrant.length, 3);
  for (const c of darkVibrant) assert.match(c, /^rgb\(\d+, \d+, \d+\)$/);
  assert.notDeepEqual(darkVibrant, [...Wash.AFTERGLOW_IDLE.dark]);

  const daylightVibrant = Wash.afterglowColorsFromPalette(pal, 'daylight');
  assert.equal(daylightVibrant.length, 3);
  for (const c of daylightVibrant) {
    const nums = c.match(/\d+/g).map(Number);
    assert.ok((nums[0] + nums[1] + nums[2]) / 3 > 165);
  }

  const neutralDark = Wash.afterglowColorsFromPalette(Wash.paletteFromPixels(flatCover(128, 129, 128), 24, 24), 'dark');
  assert.deepEqual([...neutralDark], ['rgb(42, 62, 84)', 'rgb(30, 44, 62)', 'rgb(52, 44, 72)']);

  const docListeners = new Map();
  const winListeners = new Map();
  const addTo = (map, type, fn) => { if (!map.has(type)) map.set(type, new Set()); map.get(type).add(fn); };
  const remFrom = (map, type, fn) => { map.get(type)?.delete(fn); };
  const emitMap = (map, type, ev = {}) => { for (const fn of [...(map.get(type) || [])]) fn(ev); };

  let grainDraws = 0;
  const mock2d = {
    createImageData: (w, h) => ({ width: w, height: h, data: new Uint8ClampedArray(w * h * 4) }),
    putImageData() { grainDraws += 1; },
  };
  const styleProps = new Map();
  const rootAttrs = new Map();
  const canvasClasses = new Set();
  const bodyClasses = new Set();
  const fakeDoc = {
    hidden: false,
    hasFocus: () => true,
    documentElement: {
      style: {
        setProperty: (k, v) => styleProps.set(k, v),
        removeProperty: k => styleProps.delete(k),
      },
      setAttribute: (k, v) => rootAttrs.set(k, v),
      removeAttribute: k => rootAttrs.delete(k),
    },
    body: { classList: { toggle(k, v) { if (v) bodyClasses.add(k); else bodyClasses.delete(k); } } },
    addEventListener: (t, fn) => addTo(docListeners, t, fn),
    removeEventListener: (t, fn) => remFrom(docListeners, t, fn),
  };
  const fakeWin = {
    addEventListener: (t, fn) => addTo(winListeners, t, fn),
    removeEventListener: (t, fn) => remFrom(winListeners, t, fn),
  };
  const fakeCanvas = {
    width: 0,
    height: 0,
    classList: { toggle(k, v) { if (v) canvasClasses.add(k); else canvasClasses.delete(k); } },
    getContext: type => (type === '2d' ? mock2d : null),
  };

  const ctl = Wash.createWashController({ canvas: fakeCanvas, doc: fakeDoc, win: fakeWin });
  assert.equal(ctl.isWebGlActive(), false);
  assert.equal(ctl.isRunning(), false);
  assert.equal(ctl.getTargetFps(), 0);
  assert.equal(grainDraws, 1);
  assert.equal(canvasClasses.has('is-ready'), true);
  assert.equal(bodyClasses.has('has-wash'), true);
  assert.equal(rootAttrs.get('data-ambient-playing'), 'false');

  ctl.setCover('/rest/getCoverArt?id=a1', pal);
  assert.equal(ctl.getState().hasCover, true);
  assert.equal(styleProps.get('--amb-1'), darkVibrant[0]);
  assert.equal(styleProps.get('--amb-2'), darkVibrant[1]);
  assert.equal(styleProps.get('--amb-3'), darkVibrant[2]);

  ctl.setPlaying(true);
  assert.equal(ctl.isDrifting(), true);
  assert.equal(rootAttrs.get('data-ambient-playing'), 'true');

  emitMap(winListeners, 'blur');
  assert.equal(ctl.isDrifting(), false);
  assert.equal(rootAttrs.get('data-ambient-playing'), 'false');
  emitMap(winListeners, 'focus');
  assert.equal(ctl.isDrifting(), true);
  assert.equal(rootAttrs.get('data-ambient-playing'), 'true');

  fakeDoc.hidden = true;
  emitMap(docListeners, 'visibilitychange');
  assert.equal(rootAttrs.get('data-ambient-playing'), 'false');
  fakeDoc.hidden = false;
  emitMap(docListeners, 'visibilitychange');
  assert.equal(rootAttrs.get('data-ambient-playing'), 'true');

  ctl.setAppearance({ glow: false });
  assert.equal(rootAttrs.get('data-ambient-playing'), 'false');
  ctl.setAppearance({ glow: true });
  assert.equal(rootAttrs.get('data-ambient-playing'), 'true');

  ctl.setAppearance({ reducedMotion: true });
  assert.equal(ctl.isDrifting(), false);
  assert.equal(rootAttrs.get('data-ambient-playing'), 'false');
  ctl.setAppearance({ reducedMotion: false });
  assert.equal(ctl.isDrifting(), true);

  ctl.setAppearance({ theme: 'daylight' });
  assert.equal(styleProps.get('--amb-1'), daylightVibrant[0]);

  ctl.clearCover();
  assert.equal(ctl.getState().hasCover, false);
  assert.equal(styleProps.has('--amb-1'), false);
  assert.equal(styleProps.has('--amb-2'), false);
  assert.equal(styleProps.has('--amb-3'), false);

  emitMap(winListeners, 'pagehide', { persisted: true });
  assert.equal(ctl.getState().destroyed, false);
  assert.equal(rootAttrs.get('data-ambient-playing'), 'false');

  emitMap(winListeners, 'pageshow', { persisted: true });
  assert.equal(ctl.getState().destroyed, false);
  assert.equal(rootAttrs.get('data-ambient-playing'), 'true');

  emitMap(winListeners, 'pagehide', { persisted: false });
  assert.equal(ctl.getState().destroyed, true);
  assert.equal(rootAttrs.has('data-ambient-playing'), false);
  assert.equal(winListeners.get('pageshow')?.size || 0, 0);
});

test('OctoWash Afterglow CSS tokens, initial muted prefs, clearNowPlayingLight race cancellation, Home pill sizing, and desktop Shuffle placement', () => {
  assert.match(swSrc, /const CACHE_NAME = 'octo-afterglow-shell-v14';/);

  assert.match(playerCss, /--amb-1:\s*rgb\(42,\s*62,\s*84\);/);
  assert.match(playerCss, /--amb-2:\s*rgb\(30,\s*44,\s*62\);/);
  assert.match(playerCss, /--amb-3:\s*rgb\(52,\s*44,\s*72\);/);
  assert.match(playerCss, /--amb-strength:\s*0\.40;/);
  assert.match(playerCss, /--amb-strength:\s*0\.24;/);
  assert.match(playerCss, /--amb-strength:\s*0\.44;/);
  assert.match(playerCss, /\.ambient-light\s*\{[^}]*filter:\s*blur\(150px\)/);
  assert.match(playerCss, /html\[data-ambient-playing="true"\]\s+\.ambient-light\s*\{[^}]*animation-play-state:\s*running/);
  assert.match(playerCss, /@media \(prefers-reduced-transparency: reduce\)\s*\{[^}]*\.ambient-light/);
  assert.match(playerCss, /\.ambient::after\s*\{[^}]*rgba\(10,\s*10,\s*15,\s*0\.24\)/);
  assert.match(playerCss, /\.ambient-wash\.is-ready\s*\{\s*opacity:\s*0\.45;\s*\}/);
  assert.match(playerCss, /html\[data-theme="oled"\]\s+\.ambient-wash\.is-ready\s*\{\s*opacity:\s*0\.30;\s*\}/);
  assert.match(playerCss, /html\[data-theme="daylight"\]\s+\.ambient-wash\.is-ready\s*\{\s*opacity:\s*0\.28;\s*\}/);
  assert.match(playerCss, /\.nav-item\s*\{[^}]*flex-shrink:\s*0;[^}]*min-height:\s*34px/);
  assert.match(playerCss, /\.nav-group\s*\{[^}]*flex-shrink:\s*0/);
  assert.match(playerCss, /\.sidebar-pl-btn\s*\{[^}]*flex-shrink:\s*0;[^}]*min-height:\s*36px/);
  assert.match(playerCss, /\.topbar-shuffle-btn\s*\{[^}]*display:\s*none/);
  const mobileBlock = playerCss.slice(playerCss.indexOf('@media (max-width: 768px)'));
  assert.match(mobileBlock, /\.topbar-shuffle-btn\s*\{[^}]*display:\s*inline-flex/);
  assert.match(playerCss, /\.home-head-row\s*\{/);
  assert.match(appSrc, /id="btn-home-shuffle" data-action="quick-shuffle"/);
  assert.match(appSrc, /ev\.target\.closest\('\[data-action="quick-shuffle"\]'\)/);

  let initGrainDraws = 0;
  const mock2d = {
    createImageData: (w, h) => ({ width: w, height: h, data: new Uint8ClampedArray(w * h * 4) }),
    putImageData() { initGrainDraws += 1; },
  };
  const makeFakeDoc = () => ({
    hidden: false,
    hasFocus: () => true,
    documentElement: {
      style: { setProperty() {}, removeProperty() {} },
      setAttribute() {},
      removeAttribute() {},
    },
    body: { classList: { toggle() {} } },
    addEventListener() {},
    removeEventListener() {},
  });
  const fakeWin = {
    addEventListener() {},
    removeEventListener() {},
  };
  const makeCanvas = () => ({
    width: 0,
    height: 0,
    classList: { toggle() {} },
    getContext: type => (type === '2d' ? mock2d : null),
  });

  const mutedCtl = Wash.createWashController({
    canvas: makeCanvas(),
    doc: makeFakeDoc(),
    win: fakeWin,
    theme: 'daylight',
    glow: false,
    reducedMotion: true,
  });
  assert.equal(mutedCtl.getState().theme, 'daylight');
  assert.equal(mutedCtl.getState().glowOn, false);
  assert.equal(mutedCtl.getState().reducedMotion, true);
  assert.equal(mutedCtl.isRunning(), false);
  assert.equal(mutedCtl.isDrifting(), false);
  assert.equal(initGrainDraws, 0);
  mutedCtl.destroy();

  let pendingImg = null;
  class FakeLightImage {
    constructor() {
      this.crossOrigin = '';
      this.onload = null;
      this.onerror = null;
      pendingImg = this;
    }
    set src(v) { this._src = v; }
    get src() { return this._src; }
  }
  const styleProps = new Map();
  const ambientArtClasses = new Set();
  let washSetCount = 0;
  let washClearCount = 0;
  const lightDoc = {
    defaultView: { Image: FakeLightImage },
    getElementById(id) {
      if (id === 'ambient-art') {
        return {
          classList: {
            add(c) { ambientArtClasses.add(c); },
            remove(c) { ambientArtClasses.delete(c); },
            contains(c) { return ambientArtClasses.has(c); },
          },
        };
      }
      return null;
    },
    documentElement: {
      style: {
        setProperty(k, v) { styleProps.set(k, v); },
        removeProperty(k) { styleProps.delete(k); },
      },
    },
    createElement: () => ({
      width: 24,
      height: 24,
      getContext: () => ({
        drawImage() {},
        getImageData: () => ({ data: flatCover(20, 60, 180) }),
      }),
    }),
  };
  const lightWash = {
    setCover() { washSetCount += 1; },
    clearCover() { washClearCount += 1; },
  };
  App.applyNowPlayingLight(lightDoc, '/rest/getCoverArt?id=slow', lightWash);
  const staleImg = pendingImg;
  App.clearNowPlayingLight(lightDoc, lightWash);
  assert.equal(washClearCount, 1);
  staleImg.onload();
  assert.equal(washSetCount, 0);
  assert.equal(styleProps.size, 0);

  ambientArtClasses.add('has-art');
  App.applyNowPlayingLight(lightDoc, '/rest/getCoverArt?id=good', lightWash);
  pendingImg.onload();
  assert.equal(washSetCount, 1);
  assert.equal(styleProps.has('--np-light'), true);
  assert.equal(ambientArtClasses.has('has-art'), true);

  App.applyNowPlayingLight(lightDoc, '/rest/getCoverArt?id=missing-404', lightWash);
  const brokenImg = pendingImg;
  brokenImg.onerror();
  assert.equal(ambientArtClasses.has('has-art'), false);
  assert.equal(washClearCount, 2);
  assert.equal(styleProps.has('--np-light'), false);

  ambientArtClasses.add('has-art');
  App.applyNowPlayingLight(lightDoc, '/rest/getCoverArt?id=slow-404', lightWash);
  const staleErrImg = pendingImg;
  App.applyNowPlayingLight(lightDoc, '/rest/getCoverArt?id=next-ok', lightWash);
  const nextOkImg = pendingImg;
  nextOkImg.onload();
  staleErrImg.onerror();
  assert.equal(ambientArtClasses.has('has-art'), true);
  assert.equal(washClearCount, 2);
  assert.equal(styleProps.has('--np-light'), true);

  App.applyPageLight(lightDoc, '/rest/getCoverArt?id=album-404');
  const page404Img = pendingImg;
  page404Img.onerror();
  assert.equal(styleProps.get('--pg-light'), '196 204 208');
});

test('Desktop shell visual polish, sidebar playlists reachability, filter-menu Escape isolation, dock narrow collapse, and mobile 360px row layout', () => {
  const manageCss = read('../manage.css');
  assert.match(indexHtml, /<button type="button" class="nav-item" data-view="playlists" title="Playlists">/);
  assert.match(playerCss, /\.nav-item \.nav-badge,\s*\.nav-badge\.lib-tab-count\s*\{[^}]*margin-left:\s*auto/);
  assert.match(playerCss, /body\.sidebar-rail \.sidebar \.sidebar-account\s*\{/);
  assert.doesNotMatch(playerCss, /body\.sidebar-rail \.sidebar-account\s*\{/);
  assert.match(playerCss, /@media \(min-width: 769px\)\s*\{[\s\S]*?\.topbar \.search-wrap\s*\{\s*display:\s*none;\s*\}[\s\S]*?\.lib-tabs\s*\{\s*display:\s*none;\s*\}/);
  assert.match(playerCss, /@container dock \(max-width: 580px\)\s*\{[\s\S]*?\.vol-wrap \.range-bar\s*\{[^}]*width:\s*0/);
  assert.match(playerCss, /\.songs-col-head\s*\{[^}]*grid-template-columns:[^;]*minmax\(220px,\s*2\.2fr\)\s+minmax\(120px,\s*1fr\)/);
  assert.match(playerCss, /\.track-row\.has-cols\s*\{[^}]*grid-template-columns:[^;]*minmax\(220px,\s*2\.2fr\)\s+minmax\(120px,\s*1fr\)/);
  assert.match(read('../phone-rows.css'), /@media \(max-width: 768px\) \{\s*\.track-row,\s*\.track-row\.has-cols \{[^}]*grid-template-columns: 44px minmax\(0, 1fr\) auto auto;/);
  assert.match(manageCss, /\.workspace\s*\{\s*transition:\s*margin-left 220ms var\(--ease-out\),\s*padding-right 240ms var\(--ease-out\);/);
  assert.match(appSrc, /applySidebarRail\(w > 768 && w <= 1023,\s*false\)/);
  assert.match(appSrc, /if \(ev\.key !== 'Escape' && typeof ui\.closeSongsFilterMenu === 'function'\) return;/);
  assert.match(appSrc, /if \(ui\.closeSongsFilterMenu === closeThis\) ui\.closeSongsFilterMenu = null;/);
  assert.match(appSrc, /if \(trigger === \$\('sidebar-account'\) && winW > 768\)/);
  assert.doesNotMatch(appSrc, /songs-fav-only|songs-genre-select/);
});

test('Mobile search placeholder fits narrow screens and cover art slots recover cleanly from 404 errors', () => {
  assert.match(indexHtml, /id="mobile-search"[\s\S]*?placeholder="Search library"/);
  assert.doesNotMatch(indexHtml, /placeholder="Search your library"/);
  assert.doesNotMatch(appSrc, /onerror="this\.remove\(\)"/);
  assert.match(appSrc, /bindArtImageListeners\(doc\)/);
  assert.match(appSrc, /dockArt\.innerHTML = buildArtHtml\(artUrl, DEFAULT_ART_FALLBACK, \{ lazy: false \}\)/);
  assert.match(appSrc, /immArt\.innerHTML = buildArtHtml\(bigArtUrl, DEFAULT_ART_FALLBACK, \{ lazy: false \}\)/);
  assert.match(appSrc, /artImgTag\(artist\.coverArt, 240, esc\(initials\(artist\.name\)\)\)/);
  assert.match(appSrc, /artImgTag\(artist\.coverArt, 400, `<span class="detail-art-initials">\$\{esc\(initials\(artist\.name\)\)\}<\/span>`\)/);
  assert.match(appSrc, /const coverFallback = '<span class="art-fallback" aria-hidden="true"><svg class="ic" aria-hidden="true"><use href="#pi-playlist"\/><\/svg><\/span>'/);
  assert.match(appSrc, /artImgTag\(pl\.coverArt, 320, PLAYLIST_ART_FALLBACK\)/);
  assert.match(appSrc, /artImgTag\(pl\.coverArt, 400, PLAYLIST_ART_FALLBACK\)/);

  const lazyMarkup = App.buildArtHtml('/rest/getCoverArt?id=al-1&size=300');
  assert.match(lazyMarkup, /^<span class="art-fallback" aria-hidden="true"><svg class="ic" aria-hidden="true"><use href="#pi-note"\/><\/svg><\/span><img src="\/rest\/getCoverArt\?id=al-1&amp;size=300" alt="" data-art-img="1" loading="lazy" decoding="async" \/>$/);

  const eagerMarkup = App.buildArtHtml('/rest/getCoverArt?id=al-1&size=600', App.PLAYLIST_ART_FALLBACK, { lazy: false });
  assert.match(eagerMarkup, /#pi-playlist/);
  assert.match(eagerMarkup, /data-art-img="1" decoding="async" \/>$/);
  assert.doesNotMatch(eagerMarkup, /loading="lazy"/);
  assert.doesNotMatch(eagerMarkup, /onerror=/);

  const emptyMarkup = App.buildArtHtml('', 'BC');
  assert.equal(emptyMarkup, '<span class="art-fallback" aria-hidden="true">BC</span>');

  const handlers = new Map();
  const immBgClasses = new Set();
  const fakeDoc = {
    addEventListener(type, fn, capture) {
      handlers.set(type, { fn, capture });
    },
    getElementById(id) {
      if (id === 'imm-bg-art') {
        return {
          classList: {
            add(cls) { immBgClasses.add(cls); },
            remove(cls) { immBgClasses.delete(cls); },
          },
        };
      }
      return null;
    },
  };
  App.bindArtImageListeners(fakeDoc);
  assert.equal(handlers.get('load')?.capture, true);
  assert.equal(handlers.get('error')?.capture, true);

  let fallbackRemoved = false;
  let imgRemoved = false;
  const makeParent = id => ({
    id,
    querySelector(sel) {
      if (sel === '.art-fallback') {
        return { remove() { fallbackRemoved = true; } };
      }
      return null;
    },
  });

  const loadedImmImg = {
    tagName: 'IMG',
    dataset: { artImg: '1' },
    parentElement: makeParent('imm-art'),
    remove() { imgRemoved = true; },
  };
  handlers.get('load').fn({ target: loadedImmImg });
  assert.equal(fallbackRemoved, true);
  assert.equal(imgRemoved, false);
  assert.equal(immBgClasses.has('has-art'), true);

  fallbackRemoved = false;
  imgRemoved = false;
  const failedImmImg = {
    tagName: 'IMG',
    dataset: { artImg: '1' },
    parentElement: makeParent('imm-art'),
    remove() { imgRemoved = true; },
  };
  handlers.get('error').fn({ target: failedImmImg });
  assert.equal(imgRemoved, true);
  assert.equal(fallbackRemoved, false);
  assert.equal(immBgClasses.has('has-art'), false);

  fallbackRemoved = false;
  imgRemoved = false;
  const failedCardImg = {
    tagName: 'IMG',
    dataset: { artImg: '1' },
    parentElement: makeParent(''),
    remove() { imgRemoved = true; },
  };
  handlers.get('error').fn({ target: failedCardImg });
  assert.equal(imgRemoved, true);
  assert.equal(fallbackRemoved, false);

  let unrelatedRemoved = false;
  const unrelatedImg = {
    tagName: 'IMG',
    dataset: {},
    parentElement: makeParent('imm-art'),
    remove() { unrelatedRemoved = true; },
  };
  handlers.get('error').fn({ target: unrelatedImg });
  assert.equal(unrelatedRemoved, false);

  assert.match(playerCss, /\.art-fallback\s*\{[^}]*display:\s*grid;[^}]*place-items:\s*center/);
  assert.match(playerCss, /img\[data-art-img\]\s*\{[^}]*position:\s*absolute;[^}]*inset:\s*0;[^}]*z-index:\s*1/);
  assert.match(playerCss, /\.sidebar-pl-cover\s*\{[^}]*position:\s*relative/);
  assert.match(playerCss, /\.imm-art-frame\s*\{[^}]*position:\s*relative/);
  assert.match(playerCss, /\.album-art-scrim\s*\{[^}]*z-index:\s*2/);
  assert.match(playerCss, /\.album-card-play,\s*\.feature-play\s*\{[^}]*z-index:\s*3/);
});

test('dsp.buildSignalPath reports honest Octo Zero-Wait Stream and Online stream for external tracks', () => {
  const extDirect = Dsp.buildSignalPath({
    track: { id: 'ext-yt-1', title: 'Midnight', suffix: 'm4a', bitRate: 128, isExternal: true },
    streamSpec: { isTranscoded: false, format: 'raw' },
    quality: { key: 'original', shortLabel: 'Original' },
    dspActive: false,
  });
  assert.equal(extDirect.isExternal, true);
  assert.equal(extDirect.landed, false);
  assert.equal(extDirect.nodes[0].detail, 'M4A · 128 kbps · Online stream');
  assert.equal(extDirect.nodes[1].title, 'Octo Zero-Wait Stream');
  assert.equal(extDirect.nodes[1].detail, 'Streamed live through Octo; add to your library to keep a permanent copy');
  assert.doesNotMatch(extDirect.nodes[1].detail, /from your Octo library/i);

  const extLanded = Dsp.buildSignalPath({
    track: { id: 'ext-yt-1', title: 'Midnight', suffix: 'm4a', bitRate: 128, isExternal: true },
    streamSpec: { isTranscoded: false, format: 'raw' },
    quality: { key: 'original', shortLabel: 'Original' },
    dspActive: false,
    landed: true,
  });
  assert.equal(extLanded.isExternal, true);
  assert.equal(extLanded.landed, true);
  assert.equal(extLanded.nodes[0].detail, 'M4A · 128 kbps · Online stream · Saved to library');
  assert.equal(extLanded.nodes[1].title, 'Octo Zero-Wait Stream');
  assert.equal(extLanded.nodes[1].detail, 'Streamed live through Octo; saved to your library (future plays use your local copy)');
  assert.doesNotMatch(extLanded.nodes[1].detail, /add to your library to keep a permanent copy/i);

  const extLandedTranscoded = Dsp.buildSignalPath({
    track: { id: 'ext-2', title: 'Transcoded Online', suffix: 'opus', bitRate: 160, isExternal: true, landedInLibrary: true },
    streamSpec: { isTranscoded: true, format: 'mp3', label: 'MP3 192k', maxBitRate: 192 },
    quality: { key: 'mp3-192', shortLabel: 'MP3 192k' },
    dspActive: false,
  });
  assert.equal(extLandedTranscoded.landed, true);
  assert.match(extLandedTranscoded.nodes[0].detail, /Online stream · Saved to library/);
  assert.match(extLandedTranscoded.nodes[1].detail, /saved to your library/i);

  const extBare = Dsp.buildSignalPath({
    track: { id: 'EXT-99', title: 'Bare Stream' },
    streamSpec: { isTranscoded: false, format: 'raw' },
    quality: { key: 'original', shortLabel: 'Original' },
    dspActive: false,
  });
  assert.equal(extBare.isExternal, true);
  assert.equal(extBare.nodes[0].detail, 'Online stream');
  assert.equal(extBare.nodes[1].title, 'Octo Zero-Wait Stream');

  const extTranscoded = Dsp.buildSignalPath({
    track: { id: 'ext-2', title: 'Transcoded Online', suffix: 'opus', bitRate: 160, isExternal: true },
    streamSpec: { isTranscoded: true, format: 'mp3', label: 'MP3 192k', maxBitRate: 192 },
    quality: { key: 'mp3-192', shortLabel: 'MP3 192k' },
    dspActive: false,
  });
  assert.equal(extTranscoded.isExternal, true);
  assert.equal(extTranscoded.nodes[1].title, 'Server Transcode (MP3 192k)');
  assert.equal(extTranscoded.nodes[1].detail, 'Live online stream transcoded for browser playback');

  const libTrack = Dsp.buildSignalPath({
    track: { id: 'song-42', title: 'Owned', suffix: 'flac', bitDepth: 16, samplingRate: 44100, bitRate: 900 },
    streamSpec: { isTranscoded: false, format: 'raw' },
    quality: { key: 'original', shortLabel: 'Original' },
    dspActive: false,
  });
  assert.equal(libTrack.isExternal, false);
  assert.equal(libTrack.nodes[1].title, 'Direct Play (HTTP 206 Byte-Range)');
  assert.equal(libTrack.nodes[1].detail, 'Unmodified audio bytes directly from your Octo library');

  const idleSp = Dsp.buildSignalPath({});
  assert.equal(idleSp.isExternal, false);
  assert.equal(idleSp.landed, false);
});

test('OctoSubsonic client fetches getAcquisitions rows cleanly', async () => {
  const urls = [];
  const sampleRows = [
    { id: 'ext-s1', state: 'downloading', progress: 0.58, kind: 'download', album: 'Solar Drift', artist: 'Kestrel' },
    { id: 'ext-alb-2', state: 'done', progress: 1.0, libraryId: 'lib-alb-2', kind: 'album', album: 'Solar Drift', artist: 'Kestrel' },
  ];
  const client = Sub.createClient({
    fetchImpl: async url => {
      urls.push(url);
      if (url.includes('/rest/getAcquisitions?')) {
        return {
          ok: true,
          status: 200,
          async json() {
            return { 'subsonic-response': { status: 'ok', acquisitions: { acquisition: sampleRows } } };
          },
        };
      }
      return {
        ok: true,
        status: 200,
        async json() {
          return { 'subsonic-response': { status: 'ok', version: '1.16.1', serverVersion: 'Octo' } };
        },
      };
    },
  });

  await client.signIn({ mode: 'token', username: 'alice', password: 'pw', salt: 'salt123' });
  const rows = await client.getAcquisitions();
  assert.equal(rows.length, 2);
  assert.equal(rows[0].id, 'ext-s1');
  assert.equal(rows[0].progress, 0.58);
  assert.equal(rows[0].kind, 'download');
  assert.equal(rows[1].libraryId, 'lib-alb-2');
  assert.ok(urls.some(u => u.includes('/rest/getAcquisitions?')));

  const emptyClient = Sub.createClient({
    fetchImpl: async () => ({
      ok: true,
      status: 200,
      async json() {
        return { 'subsonic-response': { status: 'ok' } };
      },
    }),
  });
  await emptyClient.signIn({ mode: 'token', username: 'alice', password: 'pw', salt: 'salt123' });
  const emptyRows = await emptyClient.getAcquisitions();
  assert.deepEqual([...emptyRows], []);
});

test('Acquisition helpers classify external items, map all 7 server states, format labels, and render SVG rings', () => {
  assert.equal(App.isExternalItem(null), false);
  assert.equal(App.isExternalItem({ id: 'lib-1' }), false);
  assert.equal(App.isExternalItem({ id: 'lib-1', isExternal: false }), false);
  assert.equal(App.isExternalItem({ id: 'lib-1', isExternal: true }), true);
  assert.equal(App.isExternalItem({ id: 'ext-track-1' }), true);
  assert.equal(App.isExternalItem({ id: 'EXT-ALB-9' }), true);
  const landed = new Map([['ext-track-1', 'lib-track-7']]);
  assert.equal(App.isExternalItem({ id: 'ext-track-1', isExternal: true }, landed), false);
  assert.equal(App.isExternalItem({ id: 'ext-track-2', isExternal: true }, landed), true);

  const cases = [
    [{ id: 'e1', state: 'queued', kind: 'download' }, 'waiting', 'Waiting its turn'],
    [{ id: 'e2', state: 'searching', kind: 'download' }, 'searching', 'Searching for a source'],
    [{ id: 'e3', state: 'downloading', progress: 0.42, kind: 'download' }, 'downloading', 'Downloading 42%'],
    [{ id: 'e3b', state: 'downloading', progress: 0.99, kind: 'download' }, 'downloading', 'Downloading 99%'],
    [{ id: 'e3c', state: 'downloading', progress: 1.0, kind: 'download' }, 'downloading', 'Downloading 100%'],
    [{ id: 'e3d', state: 'downloading', progress: 0, kind: 'download' }, 'downloading', 'Downloading 0%'],
    [{ id: 'e4', state: 'downloading', progress: null, kind: 'download' }, 'downloading', 'Downloading'],
    [{ id: 'e5', state: 'verifying', kind: 'download' }, 'checking', 'Checking it is the right song'],
    [{ id: 'e6', state: 'importing', kind: 'download' }, 'adding', 'Adding to your library'],
    [{ id: 'e7', state: 'done', progress: 1.0, libraryId: 'lib-77', kind: 'download' }, 'done', 'In your library'],
    [{ id: 'e8', state: 'failed', error: 'No peers online', kind: 'download' }, 'failed', 'Could not add it: No peers online. Click to try again.'],
  ];
  for (const [row, expectedPhase, expectedLabel] of cases) {
    const mapped = App.mapAcquisitionRow(row);
    assert.ok(mapped, `expected mapped row for ${row.state}`);
    assert.equal(mapped.phase, expectedPhase);
    assert.equal(App.phaseLabel(mapped), expectedLabel);
  }
  const mapped42 = App.mapAcquisitionRow({ id: 'e3', state: 'downloading', progress: 0.42, kind: 'download' });
  assert.equal(mapped42.progress, 42);
  assert.equal(App.phaseLabel(mapped42), 'Downloading 42%');
  assert.match(App.renderAddButtonInner(mapped42, 16), /stroke-dashoffset:58\.0/);
  const mapped99 = App.mapAcquisitionRow({ id: 'e3b', state: 'downloading', progress: 0.99, kind: 'download' });
  assert.equal(mapped99.progress, 99);
  assert.equal(App.phaseLabel(mapped99), 'Downloading 99%');
  assert.match(App.renderAddButtonInner(mapped99, 16), /stroke-dashoffset:1\.0/);
  assert.equal(App.mapAcquisitionRow({ id: 'e7', state: 'done', libraryId: 'lib-77' }).libraryId, 'lib-77');
  assert.equal(App.mapAcquisitionRow({ id: 'e9', state: 'unknown' }), null);
  assert.equal(App.mapAcquisitionRow({ id: 'e10', state: '' }), null);
  assert.equal(App.mapAcquisitionRow(null), null);
  assert.equal(App.phaseLabel(null), 'Add to library');
  assert.equal(App.phaseLabel({ phase: 'failed', error: '' }), 'Could not add it. Click to try again.');

  assert.equal(App.sameAlbumKey('Solar Drift', 'Kestrel', { name: '  solar   drift ', artist: 'kestrel' }), true);
  assert.equal(App.sameAlbumKey('Solar Drift', 'Other', { name: 'Solar Drift', artist: 'Kestrel' }), false);
  assert.equal(App.sameAlbumKey('Solar Drift', '', { name: 'Solar Drift', artist: 'Kestrel' }), true);

  const aggMixed = App.aggregateAlbumEntries([
    { phase: 'done', progress: 100, kind: 'download', album: 'Solar Drift', artist: 'Kestrel' },
    { phase: 'downloading', progress: 60, kind: 'download', album: 'Solar Drift', artist: 'Kestrel' },
  ]);
  assert.equal(aggMixed.phase, 'downloading');
  assert.equal(aggMixed.progress, 80);
  const aggPartialNotDone = App.aggregateAlbumEntries([{ phase: 'done', progress: 100, kind: 'download' }], 2);
  assert.equal(aggPartialNotDone, null);
  const aggAllDone = App.aggregateAlbumEntries([
    { phase: 'done', progress: 100, kind: 'download', libraryId: 'lib-s1' },
    { phase: 'done', progress: 100, kind: 'download', libraryId: 'lib-s2' },
  ], 2);
  assert.equal(aggAllDone.phase, 'done');
  assert.equal(aggAllDone.libraryId, '');
  const aggFailed = App.aggregateAlbumEntries([
    { phase: 'done', progress: 100, kind: 'download' },
    { phase: 'failed', progress: null, error: 'Source offline', kind: 'download' },
  ], 2);
  assert.equal(aggFailed.phase, 'failed');
  assert.equal(aggFailed.error, 'Source offline');

  assert.match(App.renderAddButtonInner(null, 16), /#pi-plus/);
  assert.match(App.renderAddButtonInner({ phase: 'waiting' }, 16), /class="add-ring is-indeterminate"/);
  assert.match(App.renderAddButtonInner({ phase: 'searching' }, 16), /class="add-ring is-indeterminate"/);
  assert.match(App.renderAddButtonInner({ phase: 'checking' }, 16), /class="add-ring is-indeterminate"/);
  assert.match(App.renderAddButtonInner({ phase: 'adding' }, 16), /class="add-ring is-indeterminate"/);
  assert.match(App.renderAddButtonInner({ phase: 'downloading', progress: null }, 16), /class="add-ring is-indeterminate"/);
  const mapped58 = App.mapAcquisitionRow({ id: 'e58', state: 'downloading', progress: 0.58, kind: 'download' });
  const detRing = App.renderAddButtonInner(mapped58, 16);
  assert.match(detRing, /class="add-ring"/);
  assert.doesNotMatch(detRing, /is-indeterminate/);
  assert.match(detRing, /stroke-dashoffset:42\.0/);
  assert.match(App.renderAddButtonInner({ phase: 'done' }, 16), /#pi-check/);
  assert.match(App.renderAddButtonInner({ phase: 'failed' }, 16), /#pi-alert/);
  assert.match(App.renderDetailAddAlbumContent(mapped58), /Downloading 58%/);
  assert.match(App.renderDetailAddAlbumContent({ phase: 'done' }), /#pi-check[\s\S]*In your library/);
  assert.match(App.renderDetailAddAlbumContent(null, 'Add 2 missing songs'), /Add 2 missing songs/);
});

test('Add-to-library controls wire all 4 UI surfaces, polling lifecycle, and Phosphor alert icon cleanly', () => {
  assert.match(indexHtml, /<symbol id="pi-alert" viewBox="0 0 256 256">/);
  assert.match(indexHtml, /<symbol id="pi-playlist-add" viewBox="0 0 256 256">/);
  assert.match(indexHtml, /id="imm-add-pl"[\s\S]*?<use href="#pi-playlist-add"\/>/);
  assert.match(swSrc, /const CACHE_NAME = 'octo-afterglow-shell-v14';/);

  assert.match(appSrc, /const MAX_ACQ_ENTRIES = 500;/);
  assert.match(appSrc, /const ACQ_POLL_MS = 2000;/);
  assert.match(appSrc, /const ACQ_MISSING_GRACE_MS = 12000;/);
  assert.match(appSrc, /class="album-card-add\$\{addCls\}" data-add-library-album="\$\{esc\(album\.id\)\}"/);
  assert.match(appSrc, /id="btn-detail-add-album" data-add-library-album="\$\{esc\(album\.id\)\}"/);
  assert.match(appSrc, /class="icon-btn-sm add-lib-btn\$\{songAddCls\}" data-add-library-song="\$\{esc\(song\.id\)\}"/);
  assert.match(appSrc, /data-add-to-pl="\$\{esc\(song\.id\)\}"[\s\S]*?<use href="#pi-playlist-add"\/>/);
  assert.match(appSrc, /function syncTrackHeartOrAdd\(btn, track\)/);
  assert.match(appSrc, /syncTrackHeartOrAdd\(dockHeart, track\)/);
  assert.match(appSrc, /syncTrackHeartOrAdd\(\$\('imm-heart'\), track\)/);
  assert.match(appSrc, /id="sp-add-library" data-add-library-song="\$\{esc\(spTrackId\)\}"/);
  assert.match(appSrc, /if \(isExternalLive\(t\)\) requestAddSong\(t\.id, t\.title \|\| ''\)/);
  assert.match(appSrc, /doc\.addEventListener\('visibilitychange'/);
  assert.match(appSrc, /resetAcquisitions\(\)/);
  assert.match(appSrc, /resumeAcquisitions\(\)/);

  assert.match(playerCss, /\.album-card-add\s*\{[^}]*top:\s*8px;[^}]*right:\s*8px;[^}]*z-index:\s*3;[^}]*width:\s*30px;[^}]*height:\s*30px;/);
  assert.match(playerCss, /\.album-card-add\s*\{[^}]*background:\s*rgba\(12,\s*12,\s*14,\s*0\.64\)/);
  assert.match(playerCss, /\.add-ring\.is-indeterminate \.add-ring-fill\s*\{[^}]*animation:\s*addRingSpin/);
  const mobileBlock = playerCss.slice(playerCss.indexOf('@media (max-width: 768px)'));
  assert.match(mobileBlock, /\.track-tools \.add-lib-btn:not\(\.is-busy\):not\(\.is-done\):not\(\.is-failed\)\s*\{[^}]*opacity:\s*0\.82/);
});

function sliceBlock(src, startNeedle, endNeedle) {
  const start = src.indexOf(startNeedle);
  assert.ok(start >= 0, `missing start anchor: ${startNeedle}`);
  const end = src.indexOf(endNeedle, start);
  assert.ok(end > start, `missing end anchor: ${endNeedle}`);
  return src.slice(start, end);
}

test('Runtime surfaces render Add-to-library for external items, Heart for owned items, and poll progress through done', async () => {
  const acqBlock = sliceBlock(appSrc, '    const acq = {', '    function beginViewLoad()');
  const cardRowBlock = sliceBlock(appSrc, '    function albumCardHtml(album)', '    const LIBRARY_VIEWS =');
  const albumDetailBlock = sliceBlock(appSrc, '    async function showAlbumDetail(', '    async function showArtists(');
  const addPlModalBlock = sliceBlock(appSrc, '    function openAddToPlaylistModal(', '    async function openShareModal(');
  const signalModalBlock = sliceBlock(appSrc, '    function openSignalPathModal()', '    const KEYBOARD_SHORTCUTS');
  const starRateBlock = sliceBlock(appSrc, '    async function toggleStarSong(', '    async function triggerQuickShuffle(');
  const helpersBlock = sliceBlock(appSrc, '  function esc(value)', '  function greetingForHour(');
  const acqPureBlock = sliceBlock(appSrc, '  const MAX_ACQ_ENTRIES = 500;', '  const NEUTRAL_LIGHT =');

  const makeEl = (id = '') => {
    const classes = new Set();
    const attrs = new Map();
    const listeners = new Map();
    return {
      id,
      innerHTML: '',
      textContent: '',
      title: '',
      hidden: false,
      dataset: {},
      classList: {
        add(...cs) { for (const c of cs) classes.add(c); },
        remove(...cs) { for (const c of cs) classes.delete(c); },
        contains(c) { return classes.has(c); },
        toggle(c, on) { if (on) classes.add(c); else classes.delete(c); },
      },
      setAttribute(k, v) { attrs.set(k, String(v)); },
      getAttribute(k) { return attrs.has(k) ? attrs.get(k) : null; },
      removeAttribute(k) { attrs.delete(k); },
      addEventListener(t, fn) { listeners.set(t, fn); },
      trigger(t, ev) { listeners.get(t)?.(ev); },
    };
  };

  const stageEl = makeEl('main-stage');
  const dockHeart = makeEl('dock-heart');
  const immHeart = makeEl('imm-heart');
  const modalBackdrop = makeEl('modal-backdrop');
  modalBackdrop.hidden = true;
  const modalTitle = makeEl('modal-title');
  const trackRowAddBtn = makeEl('');
  trackRowAddBtn.dataset.addLibrarySong = 'ext-s1';
  trackRowAddBtn.setAttribute('data-add-library-song', 'ext-s1');
  trackRowAddBtn.classList.add('add-lib-btn');
  const noLibRowBtn = makeEl('');
  noLibRowBtn.dataset.addLibrarySong = 'ext-nolib';
  noLibRowBtn.setAttribute('data-add-library-song', 'ext-nolib');
  noLibRowBtn.classList.add('add-lib-btn');
  const partialDetailBtn = makeEl('btn-detail-add-album');
  partialDetailBtn.dataset.addLibraryAlbum = 'al-1';
  partialDetailBtn.dataset.addLibraryMissingTracks = 'ext-m1,ext-m2';
  partialDetailBtn.dataset.defaultLabel = 'Add 2 missing songs';
  partialDetailBtn.dataset.albumName = 'Half Owned';
  partialDetailBtn.dataset.albumArtist = 'Kestrel';

  const els = new Map([
    ['main-stage', stageEl],
    ['dock-heart', dockHeart],
    ['imm-heart', immHeart],
    ['modal-backdrop', modalBackdrop],
    ['modal-title', modalTitle],
  ]);
  const starCalls = [];
  const ratingCalls = [];
  const playlistUpdateCalls = [];
  const createPlaylistCalls = [];
  const toasts = [];
  const scheduledDelays = [];
  let modalHtml = '';
  let modalBody = null;
  let acqRows = [];
  let acqError = null;
  let acqPendingResolve = null;
  let chromeRefreshes = 0;
  let playingTrack = { id: 'ext-s1', title: 'Midnight Drift', artist: 'Kestrel', suffix: 'm4a', bitRate: 128, isExternal: true };

  const viewCache = {
    home: { stale: false },
    songs: { songs: [] },
    albums: new Map([['newest', []]]),
    artists: { list: [] },
    playlists: [{ id: 'pl-1', name: 'Mix' }],
  };
  const ui = {
    viewNonce: 0,
    view: 'home',
    detailSongs: [{ id: 'ext-s1', title: 'Midnight Drift', userRating: 0 }],
    playlists: [{ id: 'pl-1', name: 'Late Night', songCount: 3 }],
    userProfile: { shareRole: true, maxBitRate: 0 },
    lastRatingSig: 'x',
  };
  const client = {
    isSignedIn: () => true,
    coverArtUrl: id => `/rest/getCoverArt?id=${id}`,
    getQuality: () => Sub.QUALITY_PRESETS[0],
    star: async args => { starCalls.push(args); return {}; },
    unstar: async args => { starCalls.push({ unstar: true, ...args }); return {}; },
    setRating: async (id, rating) => { ratingCalls.push({ id, rating }); return {}; },
    updatePlaylist: async (plId, opts) => { playlistUpdateCalls.push({ plId, opts }); return {}; },
    getAcquisitions: async () => {
      if (acqPendingResolve) {
        return new Promise(resolve => {
          acqPendingResolve = resolve;
        });
      }
      if (acqError) throw acqError;
      return acqRows;
    },
    getAlbum: async id => {
      if (id === 'ext-alb-1') {
        return {
          id: 'ext-alb-1',
          name: 'Solar Drift',
          artist: 'Kestrel',
          isExternal: true,
          year: 2025,
          song: [
            { id: 'ext-s1', title: 'Midnight Drift', artist: 'Kestrel', duration: 210, track: 1, isExternal: true },
            { id: 'lib-s2', title: 'Owned Bonus', artist: 'Kestrel', duration: 195, track: 2, isExternal: false, starred: '2026-01-01' },
          ],
        };
      }
      if (id === 'al-1') {
        return {
          id: 'al-1',
          name: 'Half Owned',
          artist: 'Kestrel',
          isExternal: false,
          year: 2025,
          song: [
            { id: 'lib-o1', title: 'Owned One', artist: 'Kestrel', duration: 180, track: 1, isExternal: false },
            { id: 'ext-m1', title: 'Missing One', artist: 'Kestrel', duration: 200, track: 2, isExternal: true },
            { id: 'ext-m2', title: 'Missing Two', artist: 'Kestrel', duration: 205, track: 3, isExternal: true },
          ],
        };
      }
      if (id === 'al-single') {
        return {
          id: 'al-single',
          name: 'Almost Owned',
          artist: 'Kestrel',
          isExternal: false,
          year: 2025,
          song: [
            { id: 'lib-o2', title: 'Owned Track', artist: 'Kestrel', duration: 180, track: 1, isExternal: false },
            { id: 'ext-m3', title: 'One Missing', artist: 'Kestrel', duration: 200, track: 2, isExternal: true },
          ],
        };
      }
      return {
        id: 'lib-alb-1',
        name: 'Archive',
        artist: 'Kestrel',
        isExternal: false,
        year: 2024,
        song: [{ id: 'lib-s1', title: 'Track One', artist: 'Kestrel', duration: 180, track: 1, isExternal: false }],
      };
    },
  };
  const engine = {
    getSnapshot: () => ({
      track: playingTrack,
      playing: true,
      quality: Sub.QUALITY_PRESETS[0],
      streamSpec: { isTranscoded: false, format: 'raw' },
      signalPath: Dsp.buildSignalPath({
        track: playingTrack,
        streamSpec: { isTranscoded: false, format: 'raw' },
        quality: Sub.QUALITY_PRESETS[0],
        dspActive: false,
      }),
    }),
    getSignalPath(opts = {}) {
      return Dsp.buildSignalPath({
        track: playingTrack,
        streamSpec: { isTranscoded: false, format: 'raw' },
        quality: Sub.QUALITY_PRESETS[0],
        dspActive: false,
        landed: Boolean(opts?.landed),
      });
    },
    updateTrackMetadata(id, patch) {
      if (playingTrack && playingTrack.id === id) Object.assign(playingTrack, patch);
    },
    setQuality() {},
  };

  let dynamicSongBtns = [trackRowAddBtn, noLibRowBtn];
  let dynamicAlbumBtns = [partialDetailBtn];
  const ctx = {
    root: { OctoSubsonic: Sub, OctoPlayerDsp: Dsp },
    CSS: { escape: s => String(s) },
    doc: {
      hidden: false,
      querySelectorAll: sel => {
        if (sel === '[data-add-library-song]') return dynamicSongBtns.filter(b => b.dataset.addLibrarySong);
        if (sel === '[data-add-library-album]') return dynamicAlbumBtns;
        return [];
      },
    },
    $: id => els.get(id) || null,
    client,
    engine,
    prefs: { getUser: () => ({ replayGainMode: 'off', eqEnabled: false }), setUser() {} },
    ui,
    viewCache,
    formatCodecBadge: App.formatCodecBadge,
    initials: App.initials,
    artImgTag: id => `<img src="${id || ''}"/>`,
    renderStarButtons: () => '',
    pushHash() {},
    setLoading() {},
    setError(msg) { throw new Error(msg); },
    applyPageLight() {},
    animateStage() {},
    stateCard: t => `<div>${t}</div>`,
    toast: (msg, kind = 'info') => toasts.push({ msg, kind }),
    renderPlayerChrome: () => { chromeRefreshes += 1; },
    openSettingsModal() {},
    closeModal() { modalBackdrop.hidden = true; },
    refreshSidebarPlaylists() {},
    openCreatePlaylistModal(ids) { createPlaylistCalls.push(ids); },
    triggerPop() {},
    openModal: (title, html, onReady) => {
      modalBackdrop.hidden = false;
      modalTitle.textContent = title;
      modalHtml = html;
      modalBody = makeEl('modal-body');
      if (typeof onReady === 'function') onReady(modalBody);
    },
    setTimeout: (fn, ms) => {
      scheduledDelays.push(ms);
      ctx.lastTimer = fn;
      return scheduledDelays.length;
    },
    clearTimeout: () => { ctx.lastTimer = null; },
    lastTimer: null,
  };
  vm.createContext(ctx);
  vm.runInContext(
    `${helpersBlock}\n${acqPureBlock}\n${acqBlock}\n${cardRowBlock}\n${albumDetailBlock}\n${addPlModalBlock}\n${signalModalBlock}\n${starRateBlock}\nthis.api = { acq, albumCardHtml, trackRowHtml, showAlbumDetail, openSignalPathModal, openAddToPlaylistModal, syncTrackHeartOrAdd, syncAcquisitionControls, findAlbumAcquisition, requestAddSong, requestAddAlbum, requestAddTracksForAlbum, pollAcquisitions, resumeAcquisitions, resetAcquisitions, pruneAcqMaps, toggleStarSong, rateSong };`,
    ctx,
  );
  const { api } = ctx;

  const ownedCard = api.albumCardHtml({ id: 'lib-alb-1', name: 'Archive', artist: 'Kestrel', isExternal: false });
  assert.doesNotMatch(ownedCard, /data-add-library-album/);

  const extCard = api.albumCardHtml({ id: 'ext-alb-1', name: 'Solar Drift', artist: 'Kestrel', isExternal: true });
  assert.match(extCard, /class="album-card-add" data-add-library-album="ext-alb-1"/);
  assert.match(extCard, /#pi-plus/);

  const partialCard = api.albumCardHtml({ id: 'mix-alb-1', name: 'Partial', artist: 'Kestrel', ownedCount: 2, songCount: 10 });
  assert.match(partialCard, /data-add-library-album="mix-alb-1"/);

  const extRow = api.trackRowHtml({ id: 'ext-s1', title: 'Midnight Drift', artist: 'Kestrel', duration: 210, isExternal: true }, 0);
  assert.match(extRow, /data-add-library-song="ext-s1"/);
  assert.match(extRow, /data-add-to-pl="ext-s1"[\s\S]*?#pi-playlist-add/);
  assert.doesNotMatch(extRow, /data-toggle-star=/);

  const ownedRow = api.trackRowHtml({ id: 'lib-s2', title: 'Owned Bonus', artist: 'Kestrel', duration: 195, isExternal: false, starred: '2026-01-01' }, 1);
  assert.match(ownedRow, /data-toggle-star="lib-s2"/);
  assert.doesNotMatch(ownedRow, /data-add-library-song=/);

  await api.showAlbumDetail('ext-alb-1', { updateHash: false });
  assert.match(stageEl.innerHTML, /id="btn-detail-add-album" data-add-library-album="ext-alb-1"/);
  assert.match(stageEl.innerHTML, /Add to library/);
  assert.match(stageEl.innerHTML, /data-add-library-song="ext-s1"/);
  assert.match(stageEl.innerHTML, /data-toggle-star="lib-s2"/);

  await api.showAlbumDetail('al-1', { updateHash: false });
  assert.match(stageEl.innerHTML, /id="btn-detail-add-album" data-add-library-album="al-1" data-add-library-missing-tracks="ext-m1,ext-m2"/);
  assert.match(stageEl.innerHTML, /Add 2 missing songs/);

  await api.showAlbumDetail('al-single', { updateHash: false });
  assert.match(stageEl.innerHTML, /data-add-library-missing-tracks="ext-m3"/);
  assert.match(stageEl.innerHTML, /Add missing song/);

  await api.showAlbumDetail('lib-alb-1', { updateHash: false });
  assert.doesNotMatch(stageEl.innerHTML, /id="btn-detail-add-album"/);

  api.syncTrackHeartOrAdd(dockHeart, playingTrack);
  api.syncTrackHeartOrAdd(immHeart, playingTrack);
  assert.equal(dockHeart.dataset.mode, 'add');
  assert.equal(immHeart.dataset.mode, 'add');
  assert.match(dockHeart.innerHTML, /#pi-plus/);
  assert.match(immHeart.innerHTML, /#pi-plus/);
  assert.equal(dockHeart.getAttribute('aria-label'), 'Not in your library. Click to add it');

  api.openSignalPathModal();
  assert.match(modalHtml, /Octo Zero-Wait Stream/);
  assert.match(modalHtml, /Online stream/);
  assert.match(modalHtml, /add to your library to keep a permanent copy/);
  assert.match(modalHtml, /id="sp-add-library" data-add-library-song="ext-s1"/);

  await api.requestAddSong('ext-s1', 'Midnight Drift');
  assert.equal(starCalls.length, 1);
  assert.equal(starCalls[0].id, 'ext-s1');
  assert.equal(dockHeart.classList.contains('is-waiting'), true);
  assert.match(dockHeart.innerHTML, /add-ring is-indeterminate/);

  acqRows = [{ id: 'ext-s1', state: 'downloading', progress: 0.58, kind: 'download', album: 'Solar Drift', artist: 'Kestrel' }];
  await api.pollAcquisitions();
  assert.equal(dockHeart.classList.contains('is-downloading'), true);
  assert.match(dockHeart.innerHTML, /stroke-dashoffset:42\.0/);
  assert.equal(dockHeart.title, 'Downloading 58%');

  const inferredAlbumEntry = api.findAlbumAcquisition('ext-alb-1', 'Solar Drift', 'Kestrel');
  assert.equal(inferredAlbumEntry?.phase, 'downloading');
  assert.equal(inferredAlbumEntry?.progress, 58);

  acqRows = [
    { id: 'ext-s1', state: 'done', progress: 1.0, libraryId: 'lib-real-1', kind: 'download', album: 'Solar Drift', artist: 'Kestrel' },
    { id: 'ext-nolib', state: 'done', progress: 1.0, kind: 'download' },
  ];
  await api.pollAcquisitions();
  assert.equal(api.acq.landed.get('ext-s1'), 'lib-real-1');
  assert.equal(api.acq.landed.has('ext-nolib'), false);
  assert.equal(noLibRowBtn.dataset.addLibrarySong, 'ext-nolib');
  assert.equal(noLibRowBtn.classList.contains('is-done'), true);
  assert.match(noLibRowBtn.innerHTML, /#pi-check/);

  assert.equal(trackRowAddBtn.dataset.addLibrarySong, undefined);
  assert.equal(trackRowAddBtn.getAttribute('data-add-library-song'), null);
  assert.equal(trackRowAddBtn.classList.contains('add-lib-btn'), false);
  assert.equal(trackRowAddBtn.dataset.toggleStar, 'lib-real-1');
  assert.equal(trackRowAddBtn.getAttribute('aria-label'), 'Love track');
  assert.equal(trackRowAddBtn.getAttribute('aria-pressed'), 'false');
  assert.match(trackRowAddBtn.innerHTML, /#pi-heart/);

  assert.doesNotMatch(modalHtml, /add to your library to keep a permanent copy/i);
  assert.match(modalHtml, /Online stream · Saved to library/);
  assert.match(modalHtml, /saved to your library/i);

  assert.equal(viewCache.home, null);
  assert.equal(viewCache.songs, null);
  assert.equal(viewCache.artists, null);
  assert.equal(viewCache.albums.size, 0);
  assert.equal(chromeRefreshes, 1);
  assert.equal(dockHeart.dataset.mode, 'heart');
  assert.equal(immHeart.dataset.mode, 'heart');
  assert.match(dockHeart.innerHTML, /#pi-heart/);

  await api.rateSong('ext-s1', 5);
  assert.equal(ratingCalls.length, 1);
  assert.equal(ratingCalls[0].id, 'lib-real-1');
  assert.equal(ratingCalls[0].rating, 5);

  api.openAddToPlaylistModal('ext-s1');
  modalBody.onclick({ target: { closest: sel => (sel === '[data-pick-pl]' ? { dataset: { pickPl: 'pl-1' } } : null) } });
  await Promise.resolve();
  assert.equal(playlistUpdateCalls.length, 1);
  assert.equal(playlistUpdateCalls[0].opts.songIdToAdd, 'lib-real-1');

  api.openAddToPlaylistModal(['ext-s1', 'lib-s2']);
  modalBody.onclick({ target: { closest: sel => (sel === '#modal-new-pl-with-song' ? {} : null) } });
  assert.deepEqual([...createPlaylistCalls[0]], ['lib-real-1', 'lib-s2']);

  await api.requestAddTracksForAlbum('al-1', ['ext-m1', 'ext-m2'], 'Half Owned', 'Kestrel');
  const partialStarCall = starCalls[starCalls.length - 1];
  assert.deepEqual([...partialStarCall.id], ['ext-m1', 'ext-m2']);
  assert.equal(partialStarCall.albumId, undefined);
  assert.equal(partialDetailBtn.classList.contains('is-waiting'), true);

  acqRows = [
    { id: 'ext-m1', state: 'downloading', progress: 0.5, kind: 'download', album: 'Half Owned', artist: 'Kestrel' },
    { id: 'ext-m2', state: 'queued', kind: 'download', album: 'Half Owned', artist: 'Kestrel' },
  ];
  await api.pollAcquisitions();
  assert.equal(partialDetailBtn.classList.contains('is-downloading'), true);
  assert.match(partialDetailBtn.innerHTML, /Downloading 25%/);

  acqRows = [
    { id: 'ext-m1', state: 'done', progress: 1.0, libraryId: 'lib-m1', kind: 'download', album: 'Half Owned', artist: 'Kestrel' },
    { id: 'ext-m2', state: 'done', progress: 1.0, libraryId: 'lib-m2', kind: 'download', album: 'Half Owned', artist: 'Kestrel' },
  ];
  await api.pollAcquisitions();
  assert.equal(partialDetailBtn.classList.contains('is-done'), true);
  assert.match(partialDetailBtn.innerHTML, /In your library/);

  api.resetAcquisitions();
  await api.requestAddAlbum('ext-alb-9', 'Deep Orbit', 'Vesper');
  assert.equal(starCalls[starCalls.length - 1].albumId, 'ext-alb-9');
  api.acq.phases.get('ext-alb-9').askedAt = Date.now() - 20000;
  acqRows = [
    { id: 'ext-o1', state: 'downloading', progress: 0.42, kind: 'download', album: 'Deep Orbit', artist: 'Vesper' },
    { id: 'ext-o2', state: 'queued', kind: 'download', album: 'Deep Orbit', artist: 'Vesper' },
  ];
  await api.pollAcquisitions();
  assert.equal(api.acq.phases.get('ext-alb-9')?.phase, 'downloading');
  assert.equal(api.acq.phases.get('ext-alb-9')?.progress, 21);

  acqRows = [
    { id: 'ext-o1', state: 'done', progress: 1.0, libraryId: 'lib-o1', kind: 'download', album: 'Deep Orbit', artist: 'Vesper' },
    { id: 'ext-o2', state: 'done', progress: 1.0, libraryId: 'lib-o2', kind: 'download', album: 'Deep Orbit', artist: 'Vesper' },
  ];
  await api.pollAcquisitions();
  assert.equal(api.acq.phases.get('ext-alb-9')?.phase, 'done');

  api.resetAcquisitions();
  scheduledDelays.length = 0;
  await api.requestAddSong('ext-err', 'Unstable Track');
  acqError = new Error('HTTP 500');
  for (let i = 0; i < 5; i += 1) {
    ctx.lastTimer = null;
    api.acq.timer = null;
    await api.pollAcquisitions();
  }
  assert.deepEqual(scheduledDelays.slice(-4), [4000, 8000, 16000, 30000]);
  assert.equal(api.acq.consecutiveErrors, 5);
  assert.equal(api.acq.timer, null);
  assert.equal(ctx.lastTimer, null);
  assert.equal(api.acq.phases.get('ext-err')?.phase, 'failed');
  assert.equal(api.acq.phases.get('ext-err')?.error, 'Could not check download status');
  acqError = null;

  api.resetAcquisitions();
  let releasePoll = null;
  acqPendingResolve = () => {};
  const stalePollPromise = api.pollAcquisitions();
  releasePoll = acqPendingResolve;
  acqPendingResolve = null;
  api.resetAcquisitions();
  assert.equal(api.acq.gen > 0, true);
  releasePoll([{ id: 'ext-stale', state: 'downloading', progress: 0.5, kind: 'download' }]);
  await stalePollPromise;
  assert.equal(api.acq.phases.has('ext-stale'), false);

  playingTrack = { id: 'lib-s2', title: 'Owned Bonus', artist: 'Kestrel', suffix: 'flac', isExternal: false, starred: '2026-01-01' };
  api.openSignalPathModal();
  assert.doesNotMatch(modalHtml, /id="sp-add-library"/);
  assert.match(modalHtml, /Direct Play \(HTTP 206 Byte-Range\)/);

  api.syncTrackHeartOrAdd(dockHeart, playingTrack);
  assert.equal(dockHeart.dataset.mode, 'heart');
  assert.equal(dockHeart.getAttribute('aria-pressed'), 'true');
  assert.match(dockHeart.innerHTML, /#pi-heart-fill/);

  api.resetAcquisitions();
  assert.equal(api.acq.phases.size, 0);
  assert.equal(api.acq.landed.size, 0);
  assert.equal(api.acq.albumTracks.size, 0);
});

test('Album acquisition scoping, partial-album eviction, missing album guard, and Signal Path click deduplication', async () => {
  const acqBlock = sliceBlock(appSrc, '    const acq = {', '    function beginViewLoad()');
  const cardRowBlock = sliceBlock(appSrc, '    function albumCardHtml(album)', '    const LIBRARY_VIEWS =');
  const albumDetailBlock = sliceBlock(appSrc, '    async function showAlbumDetail(', '    async function showArtists(');
  const modalBlock = sliceBlock(appSrc, '    function openModal(', '    function syncHistoryButtons()');
  const signalModalBlock = sliceBlock(appSrc, '    function openSignalPathModal()', '    const KEYBOARD_SHORTCUTS');
  const helpersBlock = sliceBlock(appSrc, '  function esc(value)', '  function greetingForHour(');
  const acqPureBlock = sliceBlock(appSrc, '  const MAX_ACQ_ENTRIES = 500;', '  const NEUTRAL_LIGHT =');

  const makeEl = (id = '') => {
    const classes = new Set();
    const attrs = new Map();
    const listeners = new Map();
    const el = {
      id,
      innerHTML: '',
      textContent: '',
      title: '',
      hidden: false,
      dataset: {},
      onclick: null,
      classList: {
        add(...cs) { for (const c of cs) classes.add(c); },
        remove(...cs) { for (const c of cs) classes.delete(c); },
        contains(c) { return classes.has(c); },
        toggle(c, on) { if (on) classes.add(c); else classes.delete(c); },
      },
      setAttribute(k, v) { attrs.set(k, String(v)); },
      getAttribute(k) { return attrs.has(k) ? attrs.get(k) : null; },
      removeAttribute(k) { attrs.delete(k); },
      contains() { return false; },
      querySelectorAll() { return []; },
      addEventListener(t, fn) {
        const arr = listeners.get(t) || [];
        arr.push(fn);
        listeners.set(t, arr);
      },
      clickTarget(sel) {
        const ev = { target: { closest: q => (q === sel ? { dataset: {} } : null) } };
        if (typeof el.onclick === 'function') el.onclick(ev);
        for (const fn of listeners.get('click') || []) fn(ev);
      },
    };
    return el;
  };

  const stageEl = makeEl('main-stage');
  const dockHeart = makeEl('dock-heart');
  const immHeart = makeEl('imm-heart');
  const modalBackdrop = makeEl('modal-backdrop');
  modalBackdrop.hidden = true;
  const modalCard = makeEl('modal-card');
  const modalTitle = makeEl('modal-title');
  const modalBody = makeEl('modal-body');

  const els = new Map([
    ['main-stage', stageEl],
    ['dock-heart', dockHeart],
    ['imm-heart', immHeart],
    ['modal-backdrop', modalBackdrop],
    ['modal-card', modalCard],
    ['modal-title', modalTitle],
    ['modal-body', modalBody],
  ]);

  const starCalls = [];
  const toasts = [];
  const scheduledDelays = [];
  const prefsSetCalls = [];
  let userPrefs = { replayGainMode: 'off', eqEnabled: false, eqPreset: 'Flat' };
  let acqRows = [];
  const playingTrack = { id: 'lib-s9', title: 'Signal Track', artist: 'Kestrel', suffix: 'flac', isExternal: false };

  const viewCache = {
    home: { stale: false },
    songs: { songs: [] },
    albums: new Map([['newest', []]]),
    artists: { list: [] },
  };
  const ui = {
    viewNonce: 0,
    view: 'home',
    detailSongs: [],
    lastRatingSig: '',
    lastModalTrigger: null,
    modalOnClose: null,
  };

  const client = {
    isSignedIn: () => true,
    coverArtUrl: id => `/rest/getCoverArt?id=${id}`,
    getQuality: () => Sub.QUALITY_PRESETS[0],
    star: async args => { starCalls.push(args); return {}; },
    getAcquisitions: async () => acqRows,
    getAlbum: async id => {
      if (id === 'ext-alb-1') {
        return {
          id: 'ext-alb-1',
          name: 'Solar Drift',
          artist: 'Kestrel',
          isExternal: true,
          year: 2025,
          song: [
            { id: 'ext-s1', title: 'Track 1', artist: 'Kestrel', duration: 200, track: 1, isExternal: true },
            { id: 'ext-s2', title: 'Track 2', artist: 'Kestrel', duration: 210, track: 2, isExternal: true },
            { id: 'ext-s3', title: 'Track 3', artist: 'Kestrel', duration: 220, track: 3, isExternal: true },
          ],
        };
      }
      if (id === 'al-partial') {
        return {
          id: 'al-partial',
          name: 'Solar Drift',
          artist: 'Kestrel',
          isExternal: false,
          ownedCount: 1,
          songCount: 3,
          year: 2025,
          song: [
            { id: 'lib-s1', title: 'Track 1', artist: 'Kestrel', duration: 200, track: 1, isExternal: false },
            { id: 'ext-s2', title: 'Track 2', artist: 'Kestrel', duration: 210, track: 2, isExternal: true },
            { id: 'ext-s3', title: 'Track 3', artist: 'Kestrel', duration: 220, track: 3, isExternal: true },
          ],
        };
      }
      if (id === 'missing-alb') {
        return null;
      }
      if (id === 'al-filling') {
        fillingAsks += 1;
        const own = [{ id: 'lib-f1', title: 'Fill Track 1', artist: 'Kestrel', duration: 200, track: 1, isExternal: false }];
        return fillingAsks === 1
          ? { id: 'al-filling', name: 'Half Moon', artist: 'Kestrel', octoFillInPending: true, song: own }
          : {
            id: 'al-filling',
            name: 'Half Moon',
            artist: 'Kestrel',
            song: [...own, { id: 'ext-f2', title: 'Fill Track 2', artist: 'Kestrel', duration: 210, track: 2, isExternal: true }],
          };
      }
      return null;
    },
  };
  let fillingAsks = 0;

  const engine = {
    getSnapshot: () => ({
      track: playingTrack,
      playing: true,
      quality: Sub.QUALITY_PRESETS[0],
      streamSpec: { isTranscoded: false, format: 'raw' },
      signalPath: Dsp.buildSignalPath({
        track: playingTrack,
        streamSpec: { isTranscoded: false, format: 'raw' },
        quality: Sub.QUALITY_PRESETS[0],
        dspActive: false,
      }),
    }),
    getSignalPath() {
      return Dsp.buildSignalPath({
        track: playingTrack,
        streamSpec: { isTranscoded: false, format: 'raw' },
        quality: Sub.QUALITY_PRESETS[0],
        dspActive: false,
      });
    },
    setQuality() {},
  };

  const mockAlbumBtn = makeEl('btn-detail-add-album');
  mockAlbumBtn.dataset.addLibraryAlbum = 'ext-alb-1';
  mockAlbumBtn.dataset.albumName = 'Solar Drift';
  mockAlbumBtn.dataset.albumArtist = 'Kestrel';
  mockAlbumBtn.classList.add('detail-add-btn');

  const ctx = {
    root: { OctoSubsonic: Sub, OctoPlayerDsp: Dsp },
    CSS: { escape: s => String(s) },
    doc: {
      hidden: false,
      activeElement: null,
      body: makeEl('body'),
      querySelectorAll: sel => (sel === '[data-add-library-album]' ? [mockAlbumBtn] : []),
    },
    $: id => els.get(id) || null,
    client,
    engine,
    prefs: {
      getUser: () => ({ ...userPrefs }),
      setUser: patch => {
        prefsSetCalls.push(patch);
        userPrefs = { ...userPrefs, ...patch };
      },
    },
    ui,
    viewCache,
    formatCodecBadge: App.formatCodecBadge,
    initials: App.initials,
    artImgTag: id => `<img src="${id || ''}"/>`,
    renderStarButtons: () => '',
    pushHash() {},
    setLoading() {},
    setError(msg) { throw new Error(msg); },
    applyPageLight() {},
    animateStage() {},
    toast: (msg, kind = 'info') => toasts.push({ msg, kind }),
    renderPlayerChrome() {},
    openSettingsModal() {},
    isOverlayActive: el => Boolean(el && !el.hidden),
    openOverlay: el => { if (el) el.hidden = false; },
    closeOverlay: (el, _ms, cb) => { if (el) el.hidden = true; if (cb) cb(); },
    syncOverlayScrollLock() {},
    getFocusable: () => [],
    setTimeout: (fn, ms) => {
      scheduledDelays.push(ms);
      ctx.lastTimer = fn;
      return scheduledDelays.length;
    },
    clearTimeout: () => { ctx.lastTimer = null; },
    lastTimer: null,
  };
  vm.createContext(ctx);
  vm.runInContext(
    `${helpersBlock}\n${acqPureBlock}\n${acqBlock}\n${cardRowBlock}\n${albumDetailBlock}\n${modalBlock}\n${signalModalBlock}\nthis.api = { acq, hasInFlightAcquisitions, syncAcquisitionControls, albumCardHtml, showAlbumDetail, openModal, closeModal, openSignalPathModal, findAlbumAcquisition, requestAddSong, requestAddAlbum, requestAddTracksForAlbum, pollAcquisitions, resetAcquisitions };`,
    ctx,
  );
  const { api } = ctx;

  await api.requestAddSong('ext-s1', 'Track 1');
  acqRows = [{ id: 'ext-s1', state: 'downloading', progress: 0.42, kind: 'download', album: 'Solar Drift', artist: 'Kestrel' }];
  await api.pollAcquisitions();

  await api.showAlbumDetail('ext-alb-1', { updateHash: false });
  assert.doesNotMatch(stageEl.innerHTML, /In your library/);
  assert.doesNotMatch(stageEl.innerHTML, /is-done/);
  const downloadingPartialCard = api.albumCardHtml({ id: 'al-partial', name: 'Solar Drift', artist: 'Kestrel', ownedCount: 1, songCount: 3 });
  assert.doesNotMatch(downloadingPartialCard, /In your library/);
  assert.doesNotMatch(downloadingPartialCard, /is-done/);

  const starsBeforeDownloadingAlbumAdd = starCalls.length;
  await api.requestAddAlbum('ext-alb-1', 'Solar Drift', 'Kestrel');
  assert.equal(starCalls.length, starsBeforeDownloadingAlbumAdd + 1);
  assert.equal(starCalls[starCalls.length - 1].albumId, 'ext-alb-1');

  api.resetAcquisitions();
  starCalls.length = 0;
  await api.requestAddSong('ext-s1', 'Track 1');
  acqRows = [{ id: 'ext-s1', state: 'done', progress: 1.0, libraryId: 'lib-1', kind: 'download', album: 'Solar Drift', artist: 'Kestrel' }];
  await api.pollAcquisitions();
  assert.equal(api.acq.landed.get('ext-s1'), 'lib-1');
  assert.equal(api.findAlbumAcquisition('ext-alb-1', 'Solar Drift', 'Kestrel'), null);

  await api.showAlbumDetail('ext-alb-1', { updateHash: false });
  assert.match(stageEl.innerHTML, /id="btn-detail-add-album" data-add-library-album="ext-alb-1"/);
  assert.match(stageEl.innerHTML, /Add to library/);
  assert.doesNotMatch(stageEl.innerHTML, /In your library/);
  assert.doesNotMatch(stageEl.innerHTML, /is-done/);

  const donePartialCard = api.albumCardHtml({ id: 'al-partial', name: 'Solar Drift', artist: 'Kestrel', ownedCount: 1, songCount: 3 });
  assert.match(donePartialCard, /data-add-library-album="al-partial"/);
  assert.doesNotMatch(donePartialCard, /In your library/);
  assert.doesNotMatch(donePartialCard, /is-done/);

  scheduledDelays.length = 0;
  await api.showAlbumDetail('al-filling', { updateHash: false });
  assert.match(stageEl.innerHTML, /Fill Track 1/, 'the library songs show at once');
  assert.doesNotMatch(stageEl.innerHTML, /Fill Track 2/);
  assert.deepEqual(scheduledDelays, [700], 'a pending fill-in is asked for again');
  await ctx.lastTimer();
  assert.equal(fillingAsks, 2);
  assert.match(stageEl.innerHTML, /Fill Track 2/, 'the missing song joins the page when it comes');
  assert.deepEqual(scheduledDelays, [700], 'nothing more is asked once it came');

  const starsBeforeDoneAlbumAdd = starCalls.length;
  await api.requestAddAlbum('ext-alb-1', 'Solar Drift', 'Kestrel');
  assert.equal(starCalls.length, starsBeforeDoneAlbumAdd + 1);
  assert.equal(starCalls[starCalls.length - 1].albumId, 'ext-alb-1');
  await api.pollAcquisitions();
  assert.equal(api.acq.phases.get('ext-alb-1')?.phase, 'waiting');
  assert.equal(api.hasInFlightAcquisitions(), true);
  acqRows = [
    { id: 'ext-s1', state: 'done', progress: 1.0, libraryId: 'lib-1', kind: 'download', album: 'Solar Drift', artist: 'Kestrel' },
    { id: 'ext-s2', state: 'downloading', progress: 0.5, kind: 'download', album: 'Solar Drift', artist: 'Kestrel' },
    { id: 'ext-s3', state: 'queued', kind: 'download', album: 'Solar Drift', artist: 'Kestrel' },
  ];
  await api.pollAcquisitions();
  assert.equal(api.acq.phases.get('ext-alb-1')?.phase, 'downloading');
  assert.equal(api.acq.phases.get('ext-alb-1')?.progress, 25);
  acqRows = [
    { id: 'ext-s1', state: 'done', progress: 1.0, libraryId: 'lib-1', kind: 'download', album: 'Solar Drift', artist: 'Kestrel' },
    { id: 'ext-s2', state: 'done', progress: 1.0, libraryId: 'lib-2', kind: 'download', album: 'Solar Drift', artist: 'Kestrel' },
    { id: 'ext-s3', state: 'done', progress: 1.0, libraryId: 'lib-3', kind: 'download', album: 'Solar Drift', artist: 'Kestrel' },
  ];
  await api.pollAcquisitions();
  assert.equal(api.acq.phases.get('ext-alb-1')?.phase, 'done');
  assert.equal(api.hasInFlightAcquisitions(), false);

  api.resetAcquisitions();
  starCalls.length = 0;
  api.acq.phases.set('ext-alb-other', {
    phase: 'done',
    progress: 100,
    error: '',
    libraryId: 'lib-alb-other',
    kind: 'album',
    album: 'Solar Drift',
    artist: 'Kestrel',
    askedAt: Date.now(),
    lastSeenAt: Date.now(),
  });
  assert.equal(api.findAlbumAcquisition('ext-alb-1', 'Solar Drift', 'Kestrel'), null);
  assert.equal(api.findAlbumAcquisition('ext-alb-1', 'Solar Drift', 'Kestrel', null, { explicitOnly: true }), null);
  await api.showAlbumDetail('ext-alb-1', { updateHash: false });
  assert.match(stageEl.innerHTML, /Add to library/);
  assert.doesNotMatch(stageEl.innerHTML, /In your library/);
  api.syncAcquisitionControls();
  assert.equal(mockAlbumBtn.classList.contains('is-done'), false);
  assert.doesNotMatch(mockAlbumBtn.innerHTML, /In your library/);
  const foreignCardHtml = api.albumCardHtml({ id: 'ext-alb-1', name: 'Solar Drift', artist: 'Kestrel', isExternal: true });
  assert.doesNotMatch(foreignCardHtml, /In your library/);
  assert.doesNotMatch(foreignCardHtml, /is-done/);
  await api.requestAddAlbum('ext-alb-1', 'Solar Drift', 'Kestrel');
  assert.equal(starCalls.length, 1);
  assert.equal(starCalls[0].albumId, 'ext-alb-1');
  acqRows = [
    { id: 'ext-alb-other', state: 'done', progress: 1.0, libraryId: 'lib-alb-other', kind: 'album', album: 'Solar Drift', artist: 'Kestrel' },
  ];
  await api.pollAcquisitions();
  assert.equal(api.acq.phases.get('ext-alb-1')?.phase, 'waiting');
  assert.equal(api.hasInFlightAcquisitions(), true);

  api.resetAcquisitions();
  starCalls.length = 0;
  await api.requestAddAlbum('ext-alb-1', 'Solar Drift', 'Kestrel');
  acqRows = [
    { id: 'ext-s1', state: 'failed', error: 'Timeout', kind: 'download', album: 'Solar Drift', artist: 'Kestrel' },
    { id: 'ext-s2', state: 'failed', error: 'Timeout', kind: 'download', album: 'Solar Drift', artist: 'Kestrel' },
  ];
  await api.pollAcquisitions();
  assert.equal(api.acq.phases.get('ext-alb-1')?.phase, 'failed');
  await api.requestAddAlbum('ext-alb-1', 'Solar Drift', 'Kestrel');
  acqRows = [
    { id: 'ext-s1', state: 'downloading', progress: 0.5, kind: 'download', album: 'Solar Drift', artist: 'Kestrel' },
    { id: 'ext-s2', state: 'queued', kind: 'download', album: 'Solar Drift', artist: 'Kestrel' },
  ];
  await api.pollAcquisitions();
  assert.equal(api.acq.phases.get('ext-alb-1')?.phase, 'downloading');
  acqRows = [
    { id: 'ext-s1', state: 'done', progress: 1.0, libraryId: 'lib-1', kind: 'download', album: 'Solar Drift', artist: 'Kestrel' },
    { id: 'ext-s2', state: 'done', progress: 1.0, libraryId: 'lib-2', kind: 'download', album: 'Solar Drift', artist: 'Kestrel' },
  ];
  await api.pollAcquisitions();
  assert.equal(api.acq.phases.get('ext-alb-1')?.phase, 'done');
  assert.equal(api.hasInFlightAcquisitions(), false);

  api.resetAcquisitions();
  starCalls.length = 0;
  await api.requestAddAlbum('ext-alb-1', 'Solar Drift', 'Kestrel');
  acqRows = [
    { id: 'ext-s1', state: 'done', progress: 1.0, libraryId: 'lib-1', kind: 'download', album: 'Solar Drift', artist: 'Kestrel' },
    { id: 'ext-s2', state: 'failed', error: 'No source', kind: 'download', album: 'Solar Drift', artist: 'Kestrel' },
  ];
  await api.pollAcquisitions();
  assert.equal(api.acq.phases.get('ext-alb-1')?.phase, 'failed');
  await api.requestAddAlbum('ext-alb-1', 'Solar Drift', 'Kestrel');
  acqRows = [
    { id: 'ext-s1', state: 'done', progress: 1.0, libraryId: 'lib-1', kind: 'download', album: 'Solar Drift', artist: 'Kestrel' },
    { id: 'ext-s2', state: 'downloading', progress: 0.7, kind: 'download', album: 'Solar Drift', artist: 'Kestrel' },
  ];
  await api.pollAcquisitions();
  assert.equal(api.acq.phases.get('ext-alb-1')?.phase, 'downloading');
  assert.equal(api.acq.phases.get('ext-alb-1')?.progress, 70);
  acqRows = [
    { id: 'ext-s1', state: 'done', progress: 1.0, libraryId: 'lib-1', kind: 'download', album: 'Solar Drift', artist: 'Kestrel' },
    { id: 'ext-s2', state: 'done', progress: 1.0, libraryId: 'lib-2', kind: 'download', album: 'Solar Drift', artist: 'Kestrel' },
  ];
  await api.pollAcquisitions();
  assert.equal(api.acq.phases.get('ext-alb-1')?.phase, 'done');
  assert.equal(api.hasInFlightAcquisitions(), false);

  api.resetAcquisitions();
  starCalls.length = 0;
  await api.requestAddSong('ext-s1', 'Track 1');
  acqRows = [{ id: 'ext-s1', state: 'downloading', progress: 0.42, kind: 'download', album: 'Solar Drift', artist: 'Kestrel' }];
  await api.pollAcquisitions();
  await api.requestAddAlbum('ext-alb-1', 'Solar Drift', 'Kestrel');
  acqRows = [
    { id: 'ext-s1', state: 'failed', error: 'Duration mismatch', kind: 'download', album: 'Solar Drift', artist: 'Kestrel' },
    { id: 'ext-s2', state: 'done', progress: 1.0, libraryId: 'lib-2', kind: 'download', album: 'Solar Drift', artist: 'Kestrel' },
    { id: 'ext-s3', state: 'done', progress: 1.0, libraryId: 'lib-3', kind: 'download', album: 'Solar Drift', artist: 'Kestrel' },
  ];
  await api.pollAcquisitions();
  assert.equal(api.acq.phases.get('ext-alb-1')?.phase, 'failed');
  assert.equal(api.hasInFlightAcquisitions(), false);

  api.resetAcquisitions();
  starCalls.length = 0;
  await api.requestAddSong('ext-s1', 'Track 1');
  await api.requestAddAlbum('ext-alb-1', 'Solar Drift', 'Kestrel');
  acqRows = [{ id: 'ext-s1', state: 'done', progress: 1.0, libraryId: 'lib-1', kind: 'download', album: 'Solar Drift', artist: 'Kestrel' }];
  await api.pollAcquisitions();
  assert.equal(api.acq.phases.get('ext-alb-1')?.phase, 'waiting');
  assert.equal(api.hasInFlightAcquisitions(), true);

  api.resetAcquisitions();
  starCalls.length = 0;
  await api.requestAddAlbum('ext-alb-1', 'Solar Drift', 'Kestrel');
  assert.equal(starCalls.length, 1);
  assert.equal(starCalls[0].albumId, 'ext-alb-1');
  acqRows = [
    { id: 'ext-s1', state: 'downloading', progress: 0.42, kind: 'download', album: 'Solar Drift', artist: 'Kestrel' },
    { id: 'ext-s2', state: 'queued', kind: 'download', album: 'Solar Drift', artist: 'Kestrel' },
    { id: 'ext-s3', state: 'queued', kind: 'download', album: 'Solar Drift', artist: 'Kestrel' },
  ];
  await api.pollAcquisitions();
  assert.equal(api.acq.phases.get('ext-alb-1')?.phase, 'downloading');
  assert.equal(api.acq.phases.get('ext-alb-1')?.progress, 14);
  acqRows = [
    { id: 'ext-s1', state: 'done', progress: 1.0, libraryId: 'lib-1', kind: 'download', album: 'Solar Drift', artist: 'Kestrel' },
    { id: 'ext-s2', state: 'done', progress: 1.0, libraryId: 'lib-2', kind: 'download', album: 'Solar Drift', artist: 'Kestrel' },
    { id: 'ext-s3', state: 'done', progress: 1.0, libraryId: 'lib-3', kind: 'download', album: 'Solar Drift', artist: 'Kestrel' },
  ];
  await api.pollAcquisitions();
  assert.equal(api.acq.phases.get('ext-alb-1')?.phase, 'done');

  api.resetAcquisitions();
  starCalls.length = 0;
  scheduledDelays.length = 0;
  await api.requestAddTracksForAlbum('al-partial', ['ext-s2', 'ext-s3'], 'Solar Drift', 'Kestrel');
  assert.deepEqual([...starCalls[0].id], ['ext-s2', 'ext-s3']);
  acqRows = [{ id: 'ext-s2', state: 'downloading', progress: 0.5, kind: 'download', album: 'Solar Drift', artist: 'Kestrel' }];
  await api.pollAcquisitions();
  assert.equal(api.acq.phases.get('al-partial')?.phase, 'downloading');
  assert.equal(api.hasInFlightAcquisitions(), true);

  api.acq.phases.get('ext-s3').askedAt = Date.now() - 20000;
  api.acq.timer = null;
  ctx.lastTimer = null;
  scheduledDelays.length = 0;
  acqRows = [{ id: 'ext-s2', state: 'done', progress: 1.0, libraryId: 'lib-s2', kind: 'download', album: 'Solar Drift', artist: 'Kestrel' }];
  await api.pollAcquisitions();
  assert.equal(api.acq.phases.has('ext-s3'), false);
  assert.equal(api.acq.phases.get('al-partial'), undefined);
  assert.equal(api.hasInFlightAcquisitions(), false);
  assert.equal(api.acq.timer, null);
  assert.equal(ctx.lastTimer, null);
  assert.equal(scheduledDelays.length, 0);

  await api.pollAcquisitions();
  assert.equal(api.hasInFlightAcquisitions(), false);
  assert.equal(scheduledDelays.length, 0);

  api.resetAcquisitions();
  starCalls.length = 0;
  await api.requestAddSong('ext-s2', 'Track 2');
  acqRows = [{ id: 'ext-s2', state: 'downloading', progress: 0.42, kind: 'download', album: 'Solar Drift', artist: 'Kestrel' }];
  await api.pollAcquisitions();
  await api.requestAddAlbum('al-partial', 'Solar Drift', 'Kestrel');
  assert.equal(starCalls.length, 2);
  assert.deepEqual([...starCalls[1].id], ['ext-s3']);

  api.resetAcquisitions();
  starCalls.length = 0;
  toasts.length = 0;
  await api.requestAddAlbum('missing-alb', 'Ghost Album', 'Kestrel');
  assert.equal(starCalls.length, 0);
  assert.equal(api.acq.phases.has('missing-alb'), false);
  assert.deepEqual(toasts[toasts.length - 1], { msg: 'Album not found.', kind: 'error' });

  api.openSignalPathModal();
  api.openSignalPathModal();
  api.openSignalPathModal();
  prefsSetCalls.length = 0;
  modalBody.clickTarget('#sp-toggle-rg');
  assert.equal(prefsSetCalls.length, 1);
  assert.deepEqual({ ...prefsSetCalls[0] }, { replayGainMode: 'smart' });
  assert.equal(userPrefs.replayGainMode, 'smart');

  modalBody.clickTarget('#sp-toggle-eq');
  assert.equal(prefsSetCalls.length, 2);
  assert.deepEqual({ ...prefsSetCalls[1] }, { eqEnabled: true });
  assert.equal(userPrefs.eqEnabled, true);

  api.openModal('Keyboard Shortcuts', '<p>Shortcuts</p>');
  assert.equal(modalBody.onclick, null);
  modalBody.clickTarget('#sp-toggle-rg');
  assert.equal(prefsSetCalls.length, 2);
});

test('OctoWash selects vibrant bottom-quadrant accents, keeps monochrome covers neutral, and derives calm Afterglow bloom triples', () => {
  assert.doesNotMatch(washSrc, /curveY/);
  const vibrantThree = Wash.afterglowColorsFromPalette([
    [0.85, 0.14, 0.22],
    [0.95, 0.56, 0.16],
    [0.20, 0.45, 0.88],
    [0.12, 0.12, 0.14],
  ], 'dark');
  assert.equal(vibrantThree.length, 3);
  assert.equal(new Set(vibrantThree).size, 3);
  const oledThree = Wash.afterglowColorsFromPalette([[0.85, 0.14, 0.22], [0.20, 0.45, 0.88]], 'oled');
  assert.equal(oledThree.length, 3);
  assert.ok(oledThree[0].match(/\d+/g).map(Number).reduce((a, b) => a + b, 0) < vibrantThree[0].match(/\d+/g).map(Number).reduce((a, b) => a + b, 0));

  const bottomVibrant = new Uint8ClampedArray(24 * 24 * 4);
  for (let y = 0; y < 24; y += 1) {
    for (let x = 0; x < 24; x += 1) {
      const idx = (y * 24 + x) * 4;
      if (y < 12) {
        bottomVibrant[idx] = 24;
        bottomVibrant[idx + 1] = 24;
        bottomVibrant[idx + 2] = 26;
      } else if (x < 12) {
        bottomVibrant[idx] = 215;
        bottomVibrant[idx + 1] = 28;
        bottomVibrant[idx + 2] = 48;
      } else {
        bottomVibrant[idx] = 240;
        bottomVibrant[idx + 1] = 138;
        bottomVibrant[idx + 2] = 42;
      }
      bottomVibrant[idx + 3] = 255;
    }
  }
  const bottomPal = Wash.paletteFromPixels(bottomVibrant, 24, 24);
  const [accent0, accent1] = Wash.selectAccentPair(bottomPal);
  assert.ok(accent0[0] > 0.85 && accent0[0] - Math.min(accent0[1], accent0[2]) > 0.55);
  assert.ok(accent1[0] > 0.85 && accent1[0] - Math.min(accent1[1], accent1[2]) > 0.55);
  assert.ok(Math.hypot(accent1[0] - accent0[0], accent1[1] - accent0[1], accent1[2] - accent0[2]) > 0.25);

  const directPair = Wash.selectAccentPair([
    [0.09, 0.09, 0.10],
    [0.12, 0.12, 0.13],
    [0.15, 0.82, 0.96],
    [0.74, 0.36, 0.96],
  ]);
  assert.deepEqual([...directPair[0]], [0.15, 0.82, 0.96]);
  assert.deepEqual([...directPair[1]], [0.74, 0.36, 0.96]);

  const monoPal = Wash.paletteFromPixels(flatCover(128, 130, 129), 24, 24);
  for (const sw of monoPal) {
    assert.deepEqual([...sw], [0.76, 0.78, 0.82]);
  }
  const monoPair = Wash.selectAccentPair(monoPal);
  assert.deepEqual([...monoPair[0]], [0.76, 0.78, 0.82]);
  assert.deepEqual([...monoPair[1]], [0.76, 0.78, 0.82]);

  for (const rgb of [[0, 0, 0], [12, 12, 12], [255, 255, 255]]) {
    const pal = Wash.paletteFromPixels(flatCover(rgb[0], rgb[1], rgb[2]), 24, 24);
    for (const sw of pal) assert.deepEqual([...sw], [0.76, 0.78, 0.82]);
    const pair = Wash.selectAccentPair(pal);
    assert.deepEqual([...pair[0]], [0.76, 0.78, 0.82]);
    assert.deepEqual([...pair[1]], [0.76, 0.78, 0.82]);
  }

  const charcoalBottomMuted = new Uint8ClampedArray(24 * 24 * 4);
  for (let y = 0; y < 24; y += 1) {
    for (let x = 0; x < 24; x += 1) {
      const idx = (y * 24 + x) * 4;
      if (y < 12) {
        charcoalBottomMuted[idx] = 12;
        charcoalBottomMuted[idx + 1] = 12;
        charcoalBottomMuted[idx + 2] = 12;
      } else if (x < 12) {
        charcoalBottomMuted[idx] = 40;
        charcoalBottomMuted[idx + 1] = 85;
        charcoalBottomMuted[idx + 2] = 95;
      } else {
        charcoalBottomMuted[idx] = 85;
        charcoalBottomMuted[idx + 1] = 45;
        charcoalBottomMuted[idx + 2] = 80;
      }
      charcoalBottomMuted[idx + 3] = 255;
    }
  }
  const charcoalPair = Wash.selectAccentPair(Wash.paletteFromPixels(charcoalBottomMuted, 24, 24));
  assert.ok(charcoalPair[0][2] > charcoalPair[0][0] + 0.3);
  assert.ok(charcoalPair[1][0] > charcoalPair[1][1] + 0.25 && charcoalPair[1][2] > charcoalPair[1][1] + 0.25);

  const nanSafePair = Wash.selectAccentPair([[NaN, 0.5, 0.5], [0.1, 0.8, 0.9]]);
  assert.deepEqual([...nanSafePair[0]], [0.1, 0.8, 0.9]);
  assert.deepEqual([...nanSafePair[1]], [0.1, 0.8, 0.9]);
  const allNanPair = Wash.selectAccentPair([[NaN, NaN, NaN], [Infinity, 0, 0]]);
  assert.ok(allNanPair[0].every(Number.isFinite) && allNanPair[1].every(Number.isFinite));
});

test('Smoked frosted glass surface tokens cover Dark, OLED, and Daylight across settings, song lists, reading cards, and manage tables', () => {
  assert.match(swSrc, /const CACHE_NAME = 'octo-afterglow-shell-v14';/);

  const rootBlock = sliceBlock(playerCss, ':root {', 'html[data-theme="oled"] {');
  const oledBlock = sliceBlock(playerCss, 'html[data-theme="oled"] {', 'html[data-theme="daylight"] {');
  const daylightBlock = sliceBlock(playerCss, 'html[data-theme="daylight"] {', 'html[data-glow="off"]');

  for (const [label, block] of [['Dark', rootBlock], ['OLED', oledBlock], ['Daylight', daylightBlock]]) {
    for (const token of ['--surface-glass-bg:', '--list-glass-bg:', '--surface-glass-blur:', '--surface-glass-depth:']) {
      assert.ok(block.includes(token), `${label} theme defines ${token}`);
    }
  }
  assert.match(rootBlock, /--inset:\s*rgba\(0,\s*0,\s*0,\s*0\.38\)/);

  assert.match(playerCss, /\.settings-card\s*\{[^}]*background:\s*var\(--surface-glass-bg\);[^}]*backdrop-filter:\s*var\(--surface-glass-blur\);[^}]*box-shadow:\s*var\(--surface-glass-depth\);/);
  assert.match(playerCss, /\.settings-disclosure\s*\{[^}]*background:\s*var\(--surface-glass-bg\);[^}]*backdrop-filter:\s*var\(--surface-glass-blur\);[^}]*box-shadow:\s*var\(--surface-glass-depth\);/);
  assert.match(playerCss, /\.settings-page-nav,\s*\.settings-page-nav\.glaze\.frosted\s*\{[^}]*background:\s*var\(--surface-glass-bg\);[^}]*backdrop-filter:\s*var\(--surface-glass-blur\);[^}]*box-shadow:\s*var\(--surface-glass-depth\);/);
  assert.match(playerCss, /\.apps-showcase-card\s*\{[^}]*background:\s*var\(--surface-glass-bg\);[^}]*backdrop-filter:\s*var\(--surface-glass-blur\);[^}]*box-shadow:\s*var\(--surface-glass-depth\);/);
  assert.match(playerCss, /\.apps-showcase-hero\s*\{[^}]*var\(--surface-glass-bg\);[^}]*backdrop-filter:\s*var\(--surface-glass-blur\);[^}]*box-shadow:\s*var\(--surface-glass-depth\);/);
  assert.match(playerCss, /\.settings-group-title\s*\{[^}]*text-shadow:\s*0 1px 10px rgba\(0,\s*0,\s*0,\s*0\.45\)/);
  assert.match(playerCss, /html\[data-theme="daylight"\]\s+\.settings-group-title\s*\{\s*text-shadow:\s*none;\s*\}/);

  assert.match(appSrc, /<div class="songs-sheet">\s*<div class="songs-col-head" id="songs-col-head" hidden><\/div>\s*<section class="track-table" id="songs-table"><\/section>\s*<\/div>/);
  assert.match(playerCss, /\.songs-sheet\s*\{[^}]*background:\s*var\(--list-glass-bg\);[^}]*backdrop-filter:\s*var\(--surface-glass-blur\);[^}]*box-shadow:\s*var\(--surface-glass-depth\);/);
  assert.match(playerCss, /\.songs-sheet:has\(>\s*\.state-card:only-child\)[\s\S]*?background:\s*none;[\s\S]*?backdrop-filter:\s*none;[\s\S]*?box-shadow:\s*none;[\s\S]*?padding:\s*0;/);
  assert.match(playerCss, /\.track-table:where\(:not\(\.songs-sheet \.track-table\):not\(:empty\):not\(:has\(>\s*\.state-card:only-child\)\)\)\s*\{[^}]*background:\s*var\(--list-glass-bg\);[^}]*backdrop-filter:\s*var\(--surface-glass-blur\);[^}]*box-shadow:\s*var\(--surface-glass-depth\);/);

  assert.match(playerCss, /\.feature-tile\s*\{[^}]*background:\s*var\(--surface-glass-bg\);[^}]*backdrop-filter:\s*var\(--surface-glass-blur\);[^}]*box-shadow:\s*var\(--surface-glass-depth\);/);
  assert.match(playerCss, /\.colophon\s*\{[^}]*background:\s*var\(--list-glass-bg\);[^}]*backdrop-filter:\s*var\(--surface-glass-blur\);[^}]*box-shadow:\s*var\(--surface-glass-depth\);/);
  assert.match(playerCss, /\.state-card\s*\{[^}]*background:\s*var\(--surface-glass-bg\);[^}]*backdrop-filter:\s*var\(--surface-glass-blur\);[^}]*box-shadow:\s*var\(--surface-glass-depth\);/);
  assert.match(playerCss, /\.imm-panel > \.state-card,\s*\.modal-body > \.state-card\s*\{[^}]*background:\s*none;[^}]*backdrop-filter:\s*none;[^}]*box-shadow:\s*none;/);
  assert.match(playerCss, /\.modal-body \.settings-card\s*\{[^}]*background:\s*var\(--card-bg\);[^}]*backdrop-filter:\s*none;/);

  const manageCss = read('../manage.css');
  const mGridRule = (manageCss.match(/\.m-grid\s*\{([^}]*)\}/) || [])[1] || '';
  assert.doesNotMatch(mGridRule, /overflow:\s*hidden/);
  const mListGridMatch = manageCss.match(/\.m-list\[data-m-view="table"\]\s+\.m-grid,\s*\.m-grid:has\(\.m-headrow:not\(\[hidden\]\)\)\s*\{([^}]*)\}/);
  assert.ok(mListGridMatch, 'manage.css styles list-mode .m-grid with frosted glass');
  const mListGridBody = mListGridMatch[1];
  assert.match(mListGridBody, /padding:\s*6px;/);
  assert.match(mListGridBody, /background:\s*var\(--list-glass-bg\);/);
  assert.match(mListGridBody, /backdrop-filter:\s*var\(--surface-glass-blur\);/);
  assert.match(mListGridBody, /box-shadow:\s*var\(--surface-glass-depth\);/);
  assert.doesNotMatch(mListGridBody, /overflow:\s*hidden/);
  const mHeadRowBody = (manageCss.match(/\.m-headrow\s*\{([^}]*)\}/) || [])[1] || '';
  assert.doesNotMatch(mHeadRowBody, /backdrop-filter:/);
});

test('Sidebar places owner account and Server dashboard in top-left meta above search while keeping Settings in bottom footer, and scanning card renders live state', () => {
  const topEnd = indexHtml.indexOf('<div class="sidebar-top-meta">');
  const searchAt = indexHtml.indexOf('<div class="sidebar-search">');
  const navAt = indexHtml.indexOf('<nav class="nav-list"');
  const footerAt = indexHtml.indexOf('<div class="sidebar-footer">');
  assert.ok(topEnd > indexHtml.indexOf('<div class="sidebar-top">'));
  assert.ok(searchAt > topEnd);
  assert.ok(navAt > searchAt);
  assert.ok(footerAt > navAt);

  const topMetaBlock = indexHtml.slice(topEnd, searchAt);
  assert.match(topMetaBlock, /id="sidebar-account"/);
  assert.match(topMetaBlock, /id="sidebar-avatar"/);
  assert.match(topMetaBlock, /id="sidebar-user"/);
  assert.match(topMetaBlock, /id="sidebar-role"/);
  assert.match(topMetaBlock, /id="btn-topbar-admin"/);
  assert.ok(topMetaBlock.indexOf('id="sidebar-account"') < topMetaBlock.indexOf('id="btn-topbar-admin"'));

  const footerBlock = indexHtml.slice(footerAt, indexHtml.indexOf('</aside>', footerAt));
  assert.match(footerBlock, /id="btn-topbar-settings"/);
  assert.doesNotMatch(footerBlock, /id="sidebar-account"/);
  assert.doesNotMatch(footerBlock, /id="btn-topbar-admin"/);

  assert.match(playerCss, /\.sidebar-top-meta\s*\{[^}]*display:\s*flex;[^}]*flex-direction:\s*column/);
  assert.match(playerCss, /body\.sidebar-rail \.sidebar-top-meta\s*\{[^}]*align-items:\s*center/);
  assert.match(playerCss, /body\.sidebar-rail \.sidebar \.sidebar-account\s*\{[^}]*width:\s*40px;[^}]*height:\s*40px/);
  assert.match(playerCss, /\.state-card\.is-scanning \.state-mark\s*\{/);

  const zeroCard = App.renderScanningLibraryCard({ scanning: true, count: 0 });
  assert.match(zeroCard, /class="state-card is-scanning"/);
  assert.match(zeroCard, /Octo is scanning your library/);
  assert.match(zeroCard, /Finding and indexing songs in your music folder/);
  assert.match(zeroCard, /id="btn-scan-show-now"[^>]*hidden/);

  const oneCard = App.renderScanningLibraryCard({ scanning: true, count: 1 });
  assert.match(oneCard, /Indexed 1 song so far\./);
  assert.doesNotMatch(oneCard, /id="btn-scan-show-now"[^>]*hidden/);

  const manyCard = App.renderScanningLibraryCard({ scanning: true, count: 1234 });
  assert.match(manyCard, /Indexed 1,234 songs so far\./);
  assert.doesNotMatch(manyCard, /No music here yet/);
});

test('Command Palette markup, z-index layer, buildCommandPaletteItems filtering, Octo-admin gating, and keyboard navigation helper work cleanly', () => {
  assert.match(indexHtml, /<div class="cmd-palette-backdrop" id="command-palette" role="dialog" aria-modal="true" aria-label="Quick search and commands" hidden>/);
  assert.match(indexHtml, /id="cmd-palette-input"/);
  assert.match(indexHtml, /id="cmd-palette-list"/);
  assert.match(indexHtml, /id="btn-cmd-palette-hint"/);
  assert.match(playerCss, /--z-palette:\s*68;/);
  assert.match(playerCss, /\.cmd-palette-backdrop\s*\{[^}]*z-index:\s*var\(--z-palette\)/);
  assert.equal(typeof sandbox.window.OctoCommandPalette?.buildCommandPaletteItems, 'function');
  assert.equal(typeof sandbox.window.OctoPlayer?.buildCommandPaletteItems, 'function');

  const listenerView = App.buildCommandPaletteItems('', {
    isAdmin: false,
    octoAdmin: false,
    playlists: [{ id: 'pl-1', name: 'Late Night Synth', songCount: 18 }],
  });
  const listenerTitles = listenerView.items.map(i => i.title);
  assert.ok(listenerTitles.includes('Home'));
  assert.ok(listenerTitles.includes('Songs'));
  assert.ok(listenerTitles.includes('Shuffle library'));
  assert.ok(listenerTitles.includes('Open Settings'));
  assert.ok(listenerTitles.includes('Switch theme: OLED'));
  assert.ok(listenerTitles.includes('Late Night Synth'));
  assert.equal(listenerTitles.includes('Server dashboard'), false);
  assert.equal(listenerTitles.includes('Needs attention'), false);
  assert.equal(listenerTitles.includes('Trash'), false);
  assert.equal(listenerTitles.includes('Wanted'), false);

  const adminNoOcto = App.buildCommandPaletteItems('', { isAdmin: true, octoAdmin: false });
  const adminNoOctoTitles = adminNoOcto.items.map(i => i.title);
  assert.equal(adminNoOctoTitles.includes('Server dashboard'), true);
  assert.equal(adminNoOctoTitles.includes('Needs attention'), false);
  assert.equal(adminNoOctoTitles.includes('Trash'), false);
  assert.equal(adminNoOctoTitles.includes('Wanted'), false);

  const octoAdminView = App.buildCommandPaletteItems('', { isAdmin: true, octoAdmin: true, hasWanted: true });
  const octoTitles = octoAdminView.items.map(i => i.title);
  assert.equal(octoTitles.includes('Server dashboard'), true);
  assert.equal(octoTitles.includes('Needs attention'), true);
  assert.equal(octoTitles.includes('Trash'), true);
  assert.equal(octoTitles.includes('Wanted'), true);

  const octoNoWanted = App.buildCommandPaletteItems('', { isAdmin: true, octoAdmin: true, hasWanted: false });
  assert.equal(octoNoWanted.items.some(i => i.title === 'Trash'), true);
  assert.equal(octoNoWanted.items.some(i => i.title === 'Wanted'), false);

  const searchRes = App.buildCommandPaletteItems('kestrel', {
    isAdmin: true,
    octoAdmin: true,
    songs: [
      { id: 's-1', title: 'Glass Kestrel', artist: 'Winter Choir', album: 'Skylight' },
      { id: 's-2', title: 'Kestrel Dawn', artist: 'Winter Choir', album: 'Skylight' },
    ],
    albums: [{ id: 'a-1', name: 'Kestrel Sessions', artist: 'Winter Choir', year: 2025 }],
    artists: [{ id: 'ar-1', name: 'Kestrel Choir', albumCount: 3 }],
    playlists: [{ id: 'pl-9', name: 'Kestrel Favorites', songCount: 12 }],
    remote: {
      songs: [
        { id: 's-2', title: 'Kestrel Dawn', artist: 'Winter Choir', album: 'Skylight' },
        { id: 's-3', title: 'Kestrel Acoustic', artist: 'Winter Choir', album: 'B-Sides' },
      ],
      albums: [],
      artists: [],
    },
  });
  const songGroup = searchRes.groups.find(g => g.id === 'songs');
  assert.ok(songGroup);
  assert.equal(songGroup.items.length, 3);
  assert.equal(songGroup.items[0].title, 'Kestrel Dawn');
  assert.equal(searchRes.groups.some(g => g.id === 'albums'), true);
  assert.equal(searchRes.groups.some(g => g.id === 'artists'), true);
  assert.equal(searchRes.groups.some(g => g.id === 'playlists'), true);

  assert.equal(App.stepCommandPaletteIndex(0, 'ArrowDown', 4), 1);
  assert.equal(App.stepCommandPaletteIndex(3, 'ArrowDown', 4), 0);
  assert.equal(App.stepCommandPaletteIndex(0, 'ArrowUp', 4), 3);
  assert.equal(App.stepCommandPaletteIndex(2, 'Home', 4), 0);
  assert.equal(App.stepCommandPaletteIndex(0, 'End', 4), 3);
  assert.equal(App.stepCommandPaletteIndex(0, 'ArrowDown', 0), -1);
});

test('Album and artist cards provide hover action strip with Quick-Play and context button, and manage.js Shift-click range selection tracks lastAnchorId', () => {
  assert.match(appSrc, /class="card-more-btn" data-card-menu="album" data-card-id="\$\{esc\(album\.id\)\}"/);
  assert.match(appSrc, /class="card-more-btn" data-card-menu="artist" data-card-id="\$\{esc\(artist\.id\)\}"/);
  assert.match(appSrc, /data-play-artist="\$\{esc\(artist\.id\)\}"/);
  assert.match(appSrc, /class="artist-media"/);
  assert.match(playerCss, /\.album-card:hover \.card-more-btn,\s*\.album-card:focus-within \.card-more-btn/);
  assert.match(playerCss, /\.artist-card:hover \.album-card-play,\s*\.artist-card:focus-within \.album-card-play/);
  assert.match(playerCss, /\.artist-card-actions\s*\{/);

  const manageCoreSrc = read('../manage-core.js');
  const manageSrc = read('../manage.js');
  const manageSandbox = { window: {}, URLSearchParams, setTimeout, clearTimeout };
  vm.createContext(manageSandbox);
  vm.runInContext(manageCoreSrc, manageSandbox);
  vm.runInContext(manageSrc, manageSandbox);
  const Manage = manageSandbox.window.OctoManage;

  assert.equal(typeof Manage.computeRangeSelectionIds, 'function');
  const order = ['s1', 's2', 's3', 's4', 's5'];
  assert.deepEqual([...Manage.computeRangeSelectionIds(order, 's2', 's4')], ['s2', 's3', 's4']);
  assert.deepEqual([...Manage.computeRangeSelectionIds(order, 's5', 's3')], ['s3', 's4', 's5']);
  assert.deepEqual([...Manage.computeRangeSelectionIds(order, 's3', 's3')], ['s3']);
  assert.deepEqual([...Manage.computeRangeSelectionIds(order, null, 's2')], ['s2']);
  assert.deepEqual([...Manage.computeRangeSelectionIds(order, 'missing', 's4')], ['s4']);
  assert.deepEqual([...Manage.computeRangeSelectionIds(order, 's1', 'nope')], []);

  assert.match(manageSrc, /let lastAnchorId = null;/);
  const clickIdx = manageSrc.indexOf('function onGridClick(ev)');
  const clickSnippet = manageSrc.slice(clickIdx, clickIdx + 1800);
  const shiftIdx = clickSnippet.indexOf('if (ev.shiftKey)');
  const checkIdx = clickSnippet.indexOf("ev.target.closest('[data-m-check]')");
  assert.ok(shiftIdx > 0 && checkIdx > shiftIdx);
  const clearIdx = manageSrc.indexOf('function clearSelection()');
  assert.match(manageSrc.slice(clearIdx, clearIdx + 260), /lastAnchorId = null;/);
});

test('Command Palette runtime enforces gating, overlay handoff, shortcut isolation, diacritic/remote search loading/error states, broken cover fallback, and hydrated isAdmin', async () => {
  const helpersBlock = sliceBlock(appSrc, '  function esc(value)', '  function greetingForHour(');
  const cmdPureBlock = sliceBlock(appSrc, '  function normalizeCommandText(value)', '  function boot()');
  const authBlock = sliceBlock(appSrc, "    function showAuthScreen(errorMsg = '')", '    function showShell()');
  const cmdBlock = sliceBlock(appSrc, '    const cmdPalette = {', "    doc.querySelectorAll('[data-toggle-group]').forEach");
  const keyBlock = sliceBlock(appSrc, "    doc.addEventListener('keydown', ev => {", '    async function bootSession() {');

  const makeEl = (id = '', hidden = false) => {
    const listeners = new Map();
    const attrs = new Map();
    const classes = new Set();
    let focusedCount = 0;
    const el = {
      id,
      tagName: id === 'cmd-palette-input' ? 'INPUT' : 'DIV',
      hidden,
      value: '',
      innerHTML: '',
      textContent: '',
      clientWidth: 500,
      dataset: {},
      classList: {
        add(...cs) { for (const c of cs) classes.add(c); },
        remove(...cs) { for (const c of cs) classes.delete(c); },
        contains(c) { return classes.has(c); },
        toggle(c, on) { if (on) classes.add(c); else classes.delete(c); },
      },
      setAttribute(k, v) { attrs.set(k, String(v)); },
      getAttribute(k) { return attrs.has(k) ? attrs.get(k) : null; },
      removeAttribute(k) { attrs.delete(k); },
      getBoundingClientRect: () => ({ left: 100, top: 100, width: 520, height: 300 }),
      querySelectorAll: () => [],
      closest: () => null,
      focus() { focusedCount += 1; doc.activeElement = el; },
      get focusedCount() { return focusedCount; },
      addEventListener(type, fn, capture = false) {
        const key = `${type}:${Boolean(capture)}`;
        if (!listeners.has(key)) listeners.set(key, []);
        listeners.get(key).push(fn);
      },
      emit(type, ev = {}, capture = false) {
        const key = `${type}:${Boolean(capture)}`;
        for (const fn of listeners.get(key) || []) fn(ev);
      },
    };
    return el;
  };

  const els = new Map([
    ['app-shell', makeEl('app-shell', false)],
    ['auth-screen', makeEl('auth-screen', true)],
    ['auth-error', makeEl('auth-error', true)],
    ['auth-user', makeEl('auth-user', false)],
    ['player-dock', makeEl('player-dock', false)],
    ['mobile-tabs', makeEl('mobile-tabs', false)],
    ['modal-backdrop', makeEl('modal-backdrop', true)],
    ['immersive-view', makeEl('immersive-view', true)],
    ['queue-drawer-backdrop', makeEl('queue-drawer-backdrop', true)],
    ['account-menu', makeEl('account-menu', true)],
    ['command-palette', makeEl('command-palette', true)],
    ['cmd-palette-input', makeEl('cmd-palette-input', false)],
    ['cmd-palette-list', makeEl('cmd-palette-list', false)],
    ['btn-sidebar-search-rail', makeEl('btn-sidebar-search-rail', false)],
    ['btn-cmd-palette-hint', makeEl('btn-cmd-palette-hint', false)],
  ]);

  const doc = makeEl('document', false);
  doc.documentElement = { dataset: { theme: 'dark' } };
  doc.activeElement = makeEl('trigger-btn', false);

  const navCalls = [];
  const overlayCalls = [];
  const leaked = [];
  const playedTracks = [];
  const toasts = [];
  let sheetOpen = false;
  let searchImpl = async () => ({ songs: [], albums: [], artists: [] });
  const pendingTimers = new Map();
  let timerSeq = 0;

  const ui = {
    userProfile: null,
    playlists: [{ id: 'pl-1', name: 'Focus Mix', songCount: 8, coverArt: 'pl-art-1' }],
    detailSongs: [],
    albumsLoaded: [],
    stageTracks: new Map(),
    stageAlbums: new Map(),
    stageArtists: new Map(),
    closeSongsFilterMenu: null,
    accountAnchor: null,
  };

  const ctx = {
    doc,
    window: { location: { href: '/player' } },
    $: id => els.get(id) || null,
    ui,
    viewCache: { albums: new Map(), songs: null, artists: null },
    capabilities: { current: () => ({ state: 'ok', octoMode: true, canManage: true, hasWanted: true }) },
    manage: {
      isSheetOpen: () => sheetOpen,
      closePop() {},
      ownsKeys: () => false,
      handleUndoKey: () => { leaked.push('manageUndo'); return true; },
      handleEscape: () => false,
    },
    client: {
      isSignedIn: () => true,
      coverArtUrl: (id, size) => `/rest/getCoverArt?id=${id}&size=${size}`,
      search3: (q, opts) => searchImpl(q, opts),
    },
    prefs: {
      getDevice: () => ({ singleKeyShortcuts: true }),
      setDevice: patch => { doc.documentElement.dataset.theme = patch.theme; },
    },
    engine: {
      getSnapshot: () => ({ track: { id: 's-1', title: 'Now' }, currentTime: 40 }),
      togglePlay: () => leaked.push('togglePlay'),
      toggleMute: () => leaked.push('toggleMute'),
      toggleShuffle: () => leaked.push('toggleShuffle'),
      cycleRepeat: () => leaked.push('cycleRepeat'),
      next: () => leaked.push('next'),
      prev: () => leaked.push('prev'),
      seek: () => leaked.push('seek'),
    },
    isOverlayActive: el => Boolean(el && !el.hidden && !el.classList.contains('is-closing')),
    openOverlay: el => { if (el) el.hidden = false; },
    closeOverlay: (el, _ms, cb) => { if (el) el.hidden = true; if (cb) cb(); },
    syncOverlayScrollLock() {},
    getFocusable: () => [],
    setAccountMenuOpen() {},
    closeItemContextMenu() {},
    isItemContextMenuOpen: () => false,
    closeModal() {},
    setImmersiveOpen: open => {
      overlayCalls.push(['immersive', Boolean(open)]);
      els.get('immersive-view').hidden = !open;
    },
    toggleQueueDrawer: open => {
      overlayCalls.push(['queue', Boolean(open)]);
      els.get('queue-drawer-backdrop').hidden = !open;
    },
    navigateRoute: route => navCalls.push(route),
    openSettingsModal: tab => navCalls.push({ name: 'settings', tab }),
    openSignalPathModal: () => leaked.push('signalPath'),
    focusGlobalSearch: () => leaked.push('focusSearch'),
    triggerQuickShuffle: () => navCalls.push({ name: 'shuffle' }),
    playTracksWithUndo: tracks => playedTracks.push(tracks),
    runUndo: () => { leaked.push('runUndo'); return true; },
    isExternalLive: () => false,
    requestAddSong: () => leaked.push('addSong'),
    toggleStarSong: () => leaked.push('star'),
    toast: msg => toasts.push(msg),
    setTimeout: (fn, ms) => {
      timerSeq += 1;
      pendingTimers.set(timerSeq, { fn, ms });
      return timerSeq;
    },
    clearTimeout: id => { pendingTimers.delete(id); },
  };
  vm.createContext(ctx);
  vm.runInContext(
    `${helpersBlock}\n${cmdPureBlock}\n${authBlock}\n${cmdBlock}\n${keyBlock}\nthis.api = { cmdPalette, canOpenCommandPalette, isCommandPaletteOpen, openCommandPalette, closeCommandPalette, executeCommandPaletteItem, showAuthScreen, buildCommandPaletteItems, scoreCommandMatch };`,
    ctx,
  );
  const { api } = ctx;

  const fireKey = (key, opts = {}) => {
    let prevented = false;
    doc.emit('keydown', {
      key,
      ctrlKey: Boolean(opts.ctrlKey),
      metaKey: Boolean(opts.metaKey),
      altKey: Boolean(opts.altKey),
      shiftKey: Boolean(opts.shiftKey),
      isComposing: Boolean(opts.isComposing),
      target: opts.target || { tagName: 'DIV' },
      preventDefault() { prevented = true; },
    });
    return prevented;
  };

  els.get('auth-screen').hidden = false;
  assert.equal(api.canOpenCommandPalette(), false);
  assert.equal(fireKey('k', { ctrlKey: true }), false);
  assert.equal(api.isCommandPaletteOpen(), false);
  api.openCommandPalette();
  assert.equal(api.isCommandPaletteOpen(), false);
  els.get('auth-screen').hidden = true;

  els.get('app-shell').hidden = true;
  assert.equal(api.canOpenCommandPalette(), false);
  assert.equal(fireKey('k', { ctrlKey: true }), false);
  els.get('app-shell').hidden = false;

  els.get('modal-backdrop').hidden = false;
  assert.equal(api.canOpenCommandPalette(), false);
  assert.equal(fireKey('k', { ctrlKey: true }), false);
  els.get('modal-backdrop').hidden = true;

  sheetOpen = true;
  assert.equal(api.canOpenCommandPalette(), false);
  assert.equal(fireKey('k', { metaKey: true }), false);
  sheetOpen = false;

  assert.equal(api.canOpenCommandPalette(), true);
  assert.equal(fireKey('k', { ctrlKey: true }), true);
  assert.equal(api.isCommandPaletteOpen(), true);
  assert.equal(api.cmdPalette.items.some(i => i.title === 'Server dashboard'), false);

  sheetOpen = true;
  assert.equal(fireKey('k', { ctrlKey: true }), true);
  assert.equal(api.isCommandPaletteOpen(), false);
  sheetOpen = false;

  ui.userProfile = { adminRole: false };
  api.openCommandPalette();
  assert.equal(api.cmdPalette.items.some(i => i.title === 'Server dashboard'), false);
  api.closeCommandPalette({ restoreFocus: false });

  ui.userProfile = { adminRole: true };
  api.openCommandPalette();
  assert.equal(api.cmdPalette.items.some(i => i.title === 'Server dashboard'), true);

  const beforeAuthFocus = doc.activeElement;
  api.showAuthScreen('Signed out');
  assert.equal(api.isCommandPaletteOpen(), false);
  assert.equal(doc.activeElement, els.get('auth-user'));
  assert.notEqual(doc.activeElement, beforeAuthFocus);

  els.get('auth-screen').hidden = true;
  els.get('app-shell').hidden = false;
  els.get('immersive-view').hidden = false;
  els.get('queue-drawer-backdrop').hidden = false;
  api.openCommandPalette();
  const homeItem = api.cmdPalette.items.find(i => i.route === 'home');
  api.executeCommandPaletteItem(homeItem);
  assert.equal(els.get('immersive-view').hidden, true);
  assert.equal(els.get('queue-drawer-backdrop').hidden, true);
  assert.equal(navCalls[navCalls.length - 1].name, 'home');

  els.get('immersive-view').hidden = false;
  api.openCommandPalette();
  api.executeCommandPaletteItem({ kind: 'song', payload: { id: 's-42', title: 'Track' } });
  assert.equal(els.get('immersive-view').hidden, false);
  assert.equal(playedTracks.length, 1);

  api.openCommandPalette();
  assert.equal(api.cmdPalette.activeIdx, 0);
  assert.equal(fireKey('ArrowDown'), true);
  assert.equal(api.cmdPalette.activeIdx, 1);
  assert.equal(fireKey('End'), true);
  assert.equal(api.cmdPalette.activeIdx, api.cmdPalette.items.length - 1);
  assert.equal(fireKey('Home'), true);
  assert.equal(api.cmdPalette.activeIdx, 0);
  assert.equal(fireKey('ArrowUp'), true);
  assert.equal(api.cmdPalette.activeIdx, api.cmdPalette.items.length - 1);

  leaked.length = 0;
  for (const k of [' ', 'k', '/', '?', ',', 'n', 'p', 'f', 'q', 'm', 's', 'r', 'i', 'l', 'ArrowLeft', 'ArrowRight']) {
    fireKey(k);
  }
  fireKey('z', { ctrlKey: true });
  assert.deepEqual(leaked, []);

  const beforeComposing = navCalls.length;
  fireKey('Enter', { isComposing: true });
  assert.equal(api.isCommandPaletteOpen(), true);
  assert.equal(navCalls.length, beforeComposing);

  let cardDownPrevented = false;
  els.get('command-palette').emit('mousedown', {
    target: { closest: sel => (sel === '.cmd-palette-card' ? {} : null) },
    preventDefault() { cardDownPrevented = true; },
  });
  assert.equal(cardDownPrevented, true);

  let inputDownPrevented = false;
  els.get('command-palette').emit('mousedown', {
    target: els.get('cmd-palette-input'),
    preventDefault() { inputDownPrevented = true; },
  });
  assert.equal(inputDownPrevented, false);

  let scrollbarDownPrevented = false;
  els.get('command-palette').emit('mousedown', {
    target: els.get('cmd-palette-list'),
    clientX: 605,
    preventDefault() { scrollbarDownPrevented = true; },
  });
  assert.equal(scrollbarDownPrevented, false);

  let resolveSearch = null;
  searchImpl = () => new Promise(res => { resolveSearch = res; });
  els.get('cmd-palette-input').emit('input', { target: { value: 'acdc' } });
  assert.equal(api.cmdPalette.searching, true);
  assert.match(els.get('cmd-palette-list').innerHTML, /Searching library\.\.\./);
  assert.doesNotMatch(els.get('cmd-palette-list').innerHTML, /No matches/);

  const timerEntry = [...pendingTimers.values()][0];
  pendingTimers.clear();
  const searchTask = timerEntry.fn();
  resolveSearch({
    songs: [{ id: 's-acdc', title: 'T.N.T.', artist: 'AC/DC', album: 'High Voltage', coverArt: 'cov-acdc' }],
    albums: [{ id: 'al-acdc', name: 'High Voltage', artist: 'AC/DC', coverArt: 'cov-al' }],
    artists: [{ id: 'ar-acdc', name: 'AC/DC', albumCount: 16 }],
  });
  await searchTask;
  assert.equal(api.cmdPalette.searching, false);
  assert.equal(api.cmdPalette.items.some(i => i.title === 'T.N.T.'), true);
  assert.equal(api.cmdPalette.items.some(i => i.title === 'High Voltage'), true);
  assert.equal(api.cmdPalette.items.some(i => i.title === 'AC/DC'), true);
  assert.match(els.get('cmd-palette-list').innerHTML, /data-fallback-icon="pi-disc"/);

  const iconBox = { innerHTML: '<img src="/bad" />' };
  els.get('cmd-palette-list').emit('error', {
    target: { tagName: 'IMG', dataset: { fallbackIcon: 'pi-disc' }, parentElement: iconBox },
  }, true);
  assert.equal(iconBox.innerHTML, '<svg class="ic" aria-hidden="true"><use href="#pi-disc"/></svg>');

  searchImpl = async () => { throw new Error('Server offline'); };
  els.get('cmd-palette-input').emit('input', { target: { value: 'zzzmissing' } });
  assert.match(els.get('cmd-palette-list').innerHTML, /Searching library\.\.\./);
  const errTimer = [...pendingTimers.values()][0];
  pendingTimers.clear();
  await errTimer.fn();
  assert.equal(api.cmdPalette.searching, false);
  assert.match(els.get('cmd-palette-list').innerHTML, /Could not search library: Server offline/);
  assert.doesNotMatch(els.get('cmd-palette-list').innerHTML, /No matches/);

  els.get('cmd-palette-input').emit('input', { target: { value: '' } });
  assert.equal(api.cmdPalette.searching, false);
  assert.equal(api.cmdPalette.searchError, '');

  const diacriticRes = api.buildCommandPaletteItems('bjork', {
    artists: [
      { id: 'ar-1', name: 'Björk', albumCount: 9 },
      { id: 'ar-2', name: 'Coldplay', albumCount: 8 },
    ],
  });
  assert.equal(diacriticRes.groups.find(g => g.id === 'artists')?.items.length, 1);
  assert.equal(diacriticRes.groups.find(g => g.id === 'artists')?.items[0].title, 'Björk');

  const serverPreserveRes = api.buildCommandPaletteItems('acdc', {
    artists: [{ id: 'ar-2', name: 'Coldplay' }],
    remote: {
      songs: [{ id: 's-1', title: 'Back in Black', artist: 'AC/DC' }],
      albums: [{ id: 'al-1', name: 'Highway to Hell', artist: 'AC/DC' }],
      artists: [{ id: 'ar-1', name: 'AC/DC' }],
    },
  });
  assert.equal(serverPreserveRes.groups.find(g => g.id === 'songs')?.items[0].title, 'Back in Black');
  assert.equal(serverPreserveRes.groups.find(g => g.id === 'albums')?.items[0].title, 'Highway to Hell');
  assert.equal(serverPreserveRes.groups.find(g => g.id === 'artists')?.items.length, 1);
  assert.equal(serverPreserveRes.groups.find(g => g.id === 'artists')?.items[0].title, 'AC/DC');
});

test('OctoWash renders crisp 1:1 repeating 256px grain tile, Daylight --ink-3 meets WCAG AA >= 4.5:1, and player.css uses LF endings', () => {
  assert.equal(playerCss.includes('\r'), false);
  assert.match(playerCss, /\.ambient-wash\s*\{[^}]*background-repeat:\s*repeat;[^}]*background-size:\s*256px 256px;/);

  const daylightBlock = sliceBlock(playerCss, 'html[data-theme="daylight"] {', 'html[data-glow="off"]');
  assert.match(daylightBlock, /--ink-3:\s*#4b5d66;/);

  const srgbToLin = c => {
    const v = c / 255;
    return v <= 0.04045 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4;
  };
  const relLum = (r, g, b) => 0.2126 * srgbToLin(r) + 0.7152 * srgbToLin(g) + 0.0722 * srgbToLin(b);
  const contrast = (a, b) => {
    const l1 = relLum(a[0], a[1], a[2]);
    const l2 = relLum(b[0], b[1], b[2]);
    return (Math.max(l1, l2) + 0.05) / (Math.min(l1, l2) + 0.05);
  };
  const blend = (top, bottom, alpha) => top.map((v, i) => v * alpha + bottom[i] * (1 - alpha));
  const daylightBase = [239, 238, 234];
  const afterglowTop = blend(daylightBase, blend([186, 206, 218], daylightBase, 0.44), 0.26);
  const ink3 = [0x4b, 0x5d, 0x66];
  assert.ok(contrast(ink3, afterglowTop) >= 4.5);
  assert.ok(contrast(ink3, daylightBase) >= 4.5);

  let putCalls = 0;
  let clearCalls = [];
  let dataUrlCalls = 0;
  const mock2d = {
    createImageData: (w, h) => ({ width: w, height: h, data: new Uint8ClampedArray(w * h * 4) }),
    putImageData() { putCalls += 1; },
    clearRect(x, y, w, h) { clearCalls.push([x, y, w, h]); },
  };
  const canvasStyle = {
    backgroundImage: '',
    backgroundRepeat: '',
    backgroundSize: '',
    removeProperty(k) {
      if (k === 'background-image') this.backgroundImage = '';
      if (k === 'background-repeat') this.backgroundRepeat = '';
      if (k === 'background-size') this.backgroundSize = '';
    },
  };
  const fakeCanvas = {
    width: 960,
    height: 540,
    style: canvasStyle,
    classList: { toggle() {} },
    getContext: type => (type === '2d' ? mock2d : null),
    toDataURL(mime) {
      dataUrlCalls += 1;
      assert.equal(mime, 'image/png');
      return 'data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==';
    },
  };
  const fakeDoc = {
    hidden: false,
    hasFocus: () => true,
    documentElement: { style: { setProperty() {}, removeProperty() {} }, setAttribute() {}, removeAttribute() {} },
    body: { classList: { toggle() {} } },
    addEventListener() {},
    removeEventListener() {},
  };
  const fakeWin = { addEventListener() {}, removeEventListener() {} };

  const ctl = Wash.createWashController({ canvas: fakeCanvas, doc: fakeDoc, win: fakeWin });
  assert.equal(fakeCanvas.width, 256);
  assert.equal(fakeCanvas.height, 256);
  assert.equal(putCalls, 1);
  assert.equal(dataUrlCalls, 1);
  assert.deepEqual(clearCalls, [[0, 0, 256, 256]]);
  assert.equal(canvasStyle.backgroundImage, 'url("data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==")');
  assert.equal(canvasStyle.backgroundRepeat, 'repeat');
  assert.equal(canvasStyle.backgroundSize, '256px 256px');
  assert.equal(ctl.getTargetFps(), 0);
  assert.equal(ctl.isRunning(), false);

  ctl.destroy();
  assert.equal(canvasStyle.backgroundImage, '');
  assert.equal(canvasStyle.backgroundRepeat, '');
  assert.equal(canvasStyle.backgroundSize, '');
});

test('OctoRadioMix enforces SHARE_SLACK=1.5 inclusive 50% caps, filler/1-star filtering, artist spacing, 20-bucket copy, and locked notices', () => {
  assert.equal(RadioMix.DEFAULT_RADIO_DISCOVERY_PERCENT, 50);
  assert.equal(RadioMix.SHARE_SLACK, 1.5);
  assert.doesNotMatch(radioMixSrc, /\/\/|\/\*/);
  assert.doesNotMatch(radioMixSrc, /[\u2013\u2014]/);
  assert.equal(RadioMix.clampDiscoveryPercent(null), 50);
  assert.equal(RadioMix.clampDiscoveryPercent(undefined), 50);
  assert.equal(RadioMix.clampDiscoveryPercent(''), 50);
  assert.equal(RadioMix.clampDiscoveryPercent(false), 50);
  assert.equal(RadioMix.discoveryQuickStartPercent(0), 75);
  assert.equal(RadioMix.discoveryQuickStartPercent(50), 75);
  assert.equal(RadioMix.discoveryQuickStartPercent(75), 100);
  assert.equal(RadioMix.discoveryQuickStartPercent(100), 100);

  const rng = RadioMix.createRng(42);
  assert.equal(RadioMix.outsideDue(0.5, 4, 2, 2, rng), false);
  assert.equal(RadioMix.outsideDue(0.5, 4, 2, -2, rng), true);
  assert.equal(RadioMix.outsideDue(0.0, 4, 0, -4, rng), false);
  assert.equal(RadioMix.outsideDue(1.0, 4, 4, 4, rng), true);

  for (let p = 0; p <= 100; p += 5) {
    const text = RadioMix.discoveryRatioCopy(p);
    assert.ok(text.length > 0 && !text.includes('\u2014') && !text.includes('\u2013'), `unexpected copy at ${p}: ${text}`);
  }
  assert.equal(RadioMix.discoveryRatioCopy(0), 'Only songs already in your library');
  assert.equal(RadioMix.discoveryRatioCopy(50), 'About 1 of every 2 songs will be new to you');
  assert.equal(RadioMix.discoveryRatioCopy(75), 'About 3 of every 4 songs will be new to you');
  assert.equal(RadioMix.discoveryRatioCopy(100), 'Only songs you do not own yet');

  assert.equal(RadioMix.radioShortfallNotice(100, 0, 30, 0), "Couldn't find new songs outside your library for this seed");
  assert.equal(RadioMix.radioShortfallNotice(100, 4, 30, 4), 'Found 4 new songs outside your library (no more matches from providers)');
  assert.equal(RadioMix.radioShortfallNotice(80, 20, 20, 6), 'Fewer new matches were available for this seed, so your mix includes more library songs');

  const lib = [
    { id: 'skit', title: 'Album Intro', artist: 'A', duration: 60, isExternal: false },
    { id: 'bad', title: 'Skip Me', artist: 'B', duration: 200, userRating: 1, isExternal: false },
    { id: 'a1', title: 'Song A1', artist: 'SameArtist', duration: 200, isExternal: false },
    { id: 'a2', title: 'Song A2', artist: 'SameArtist', duration: 200, isExternal: false },
    { id: 'b1', title: 'Song B1', artist: 'OtherArtist', duration: 200, isExternal: false },
  ];
  const spaced = RadioMix.mixRadio({ libraryPool: lib, outsidePool: [], discoveryPercent: 0, count: 5, rng: RadioMix.createRng(1) });
  assert.deepEqual([...spaced.map(t => t.id)], ['a1', 'b1', 'a2']);

  const libMany = Array.from({ length: 20 }, (_, i) => ({ id: `lib-${i}`, title: `Lib ${i}`, artist: `LA-${i}`, duration: 200, isExternal: false }));
  const extMany = Array.from({ length: 20 }, (_, i) => ({ id: `ext-${i}`, title: `Ext ${i}`, artist: `EA-${i}`, duration: 200, isExternal: true }));
  assert.ok(RadioMix.mixRadio({ libraryPool: libMany, outsidePool: extMany, discoveryPercent: 0, count: 10, rng: RadioMix.createRng(7) }).every(t => !t.isExternal));
  assert.ok(RadioMix.mixRadio({ libraryPool: libMany, outsidePool: extMany, discoveryPercent: 100, count: 10, rng: RadioMix.createRng(7) }).every(t => t.isExternal));
  assert.deepEqual([...RadioMix.mixRadio({ libraryPool: libMany, outsidePool: [], discoveryPercent: 100, count: 10, rng: RadioMix.createRng(7) })], []);
  for (let seed = 1; seed <= 100; seed += 1) {
    const picked = RadioMix.mixRadio({ libraryPool: libMany, outsidePool: extMany, discoveryPercent: 50, count: 20, rng: RadioMix.createRng(seed) });
    const pattern = picked.map(t => (t.isExternal ? 'O' : 'L')).join('');
    assert.ok(!pattern.includes('OOO') && !pattern.includes('LLL'), `streak violation at seed ${seed}: ${pattern}`);
  }
});

test('prefs edge sanitization, subsonic getSimilarSongs2 params, Navidrome gating, and body-portaled popover wiring hold', async () => {
  assert.equal(Prefs.sanitizeUser({ radioDiscoveryPercent: null }).radioDiscoveryPercent, 50);
  assert.equal(Prefs.sanitizeUser({ radioDiscoveryPercent: undefined }).radioDiscoveryPercent, 50);
  assert.equal(Prefs.sanitizeUser({ radioDiscoveryPercent: '' }).radioDiscoveryPercent, 50);
  assert.equal(Prefs.sanitizeUser({ radioDiscoveryPercent: false }).radioDiscoveryPercent, 50);
  const store = Prefs.createPrefsStore();
  assert.equal(store.getUser().radioDiscoveryPercent, 50);
  store.setUser({ radioDiscoveryPercent: 140 });
  assert.equal(store.getUser().radioDiscoveryPercent, 100);
  store.setUser({ radioDiscoveryPercent: -5 });
  assert.equal(store.getUser().radioDiscoveryPercent, 0);

  assert.equal(App.hasRadioDiscoveryExtension([{ name: 'octoRadioDiscovery', versions: [1] }]), true);
  assert.equal(App.hasRadioDiscoveryExtension([{ name: 'octoRadioSources', versions: [1] }]), true);
  assert.equal(App.hasRadioDiscoveryExtension([{ name: 'songLyrics', versions: [1] }]), false);
  assert.equal(App.hasRadioDiscoveryExtension(null), false);

  const urls = [];
  const client = Sub.createClient({
    fetchImpl: async url => {
      urls.push(String(url));
      if (String(url).includes('/rest/tokenInfo?')) {
        return { ok: true, status: 200, async json() { return { 'subsonic-response': { status: 'ok', tokenInfo: { username: 'listener1' } } }; } };
      }
      return { ok: true, status: 200, async json() { return { 'subsonic-response': { status: 'ok', similarSongs2: { song: [] } } }; } };
    },
  });
  await client.signIn({ mode: 'apiKey', apiKey: 'octo_secret_key' });
  await client.getSimilarSongs2('s1', 50, { discoveryPercent: 75 });
  await client.getSimilarSongs2('s1', 100, { discoveryPercent: 100 });
  assert.match(urls[urls.length - 2], /octoMix=client/);
  assert.match(urls[urls.length - 2], /octoDiscovery=75/);
  assert.doesNotMatch(urls[urls.length - 2], /octoOutsideOnly/);
  assert.match(urls[urls.length - 1], /octoDiscovery=100/);
  assert.match(urls[urls.length - 1], /octoOutsideOnly=true/);

  assert.match(indexHtml, /src="\/player\/radio_mix\.js"/);
  assert.match(swSrc, /const CACHE_NAME = 'octo-afterglow-shell-v14'/);
  assert.match(swSrc, /\/player\/radio_mix\.js/);
  assert.match(indexHtml, /id="radio-mix-popover"/);
  assert.match(indexHtml, /id="track-action-menu"/);
  assert.match(indexHtml, /id="queue-radio-mix-bar"/);
  assert.doesNotMatch(indexHtml.slice(indexHtml.indexOf('class="imm-top"'), indexHtml.indexOf('class="imm-grid"')), /imm-radio-mix-pill/);
  assert.match(playerCss, /\.radio-mix-popover\s*\{[^}]*position:\s*fixed;[^}]*z-index:\s*var\(--z-menu\)/s);
  assert.match(playerCss, /\.radio-mode-pill\.active\s*\{[^}]*color:\s*#ffffff/s);
  assert.equal((appSrc.match(/renderQueueList\((?:\$\('imm-queue-panel'\)|queuePanel),\s*engine\.getSnapshot\(\),\s*true\)/g) || []).length, 2);
  const popPos = indexHtml.indexOf('id="radio-mix-popover"');
  const trackMenuPos = indexHtml.indexOf('id="track-action-menu"');
  const drawerPos = indexHtml.indexOf('id="queue-drawer-backdrop"');
  const immPos = indexHtml.indexOf('id="immersive-view"');
  assert.ok(popPos > 0 && popPos < drawerPos && popPos < immPos);
  assert.ok(trackMenuPos > 0 && trackMenuPos < drawerPos && trackMenuPos < immPos);

  const openCmdBlock = sliceBlock(appSrc, 'function openCommandPalette()', 'function toggleCommandPalette()');
  assert.match(openCmdBlock, /setRadioMixPopoverOpen\(false\)/);
  assert.match(openCmdBlock, /setTrackMenuOpen\(false\)/);
  const openRouteBlock = sliceBlock(appSrc, 'function openRoute(', 'function artImgTag(');
  assert.match(openRouteBlock, /setRadioMixPopoverOpen\(false\)/);
  assert.match(openRouteBlock, /setTrackMenuOpen\(false\)/);
  const escBlock = sliceBlock(appSrc, "if (ev.key === 'Escape') {\n        if (isCommandPaletteOpen()) {", 'if (typing) return;');
  assert.ok(escBlock.indexOf('isCommandPaletteOpen()') >= 0);
  assert.ok(escBlock.indexOf("$('radio-mix-popover')") > escBlock.indexOf('isCommandPaletteOpen()'));
  assert.ok(escBlock.indexOf("$('radio-mix-popover')") < escBlock.indexOf("$('account-menu')"));
  assert.ok(escBlock.indexOf("$('track-action-menu')") > escBlock.indexOf("$('radio-mix-popover')"));
  assert.ok(escBlock.indexOf("$('track-action-menu')") < escBlock.indexOf("$('account-menu')"));
});

test('engine handles single-fetch startSongRadio, 100%->0%/50% dial-down, mid-crossfade deferral, stale retune cancellation, originalQueue sync, and 100% Auto-Radio non-fallback', async () => {
  const makeAudio = () => {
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
  };

  const deckA = makeAudio();
  const deckB = makeAudio();
  const prefs = Prefs.createPrefsStore();
  let similarCalls = 0;
  let randomCalls = 0;
  const similarLog = [];

  const client = {
    isSignedIn: () => true,
    getQuality: () => ({ key: 'original', shortLabel: 'Original', format: 'raw', maxBitRate: 0 }),
    streamUrl: id => `/rest/stream?id=${id}`,
    coverArtUrl: id => `/rest/getCoverArt?id=${id}`,
    getSimilarSongs2: async (id, _count, opts = {}) => {
      similarCalls += 1;
      similarLog.push({ id, pct: opts.discoveryPercent });
      if (id === 'empty-seed' && opts.discoveryPercent === 100) return [];
      if (opts.discoveryPercent === 100) {
        return [
          { id: 'ext-1', title: 'Ext 1', artist: 'EA1', duration: 180, isExternal: true },
          { id: 'ext-2', title: 'Ext 2', artist: 'EA2', duration: 180, isExternal: true },
        ];
      }
      return [
        { id: 'lib-1', title: 'Lib 1', artist: 'LA1', duration: 180, isExternal: false },
        { id: 'lib-2', title: 'Lib 2', artist: 'LA2', duration: 180, isExternal: false },
        { id: 'ext-1', title: 'Ext 1', artist: 'EA1', duration: 180, isExternal: true },
        { id: 'ext-2', title: 'Ext 2', artist: 'EA2', duration: 180, isExternal: true },
      ];
    },
    getRandomSongs: async () => {
      randomCalls += 1;
      return [{ id: 'rand-lib', title: 'Random Owned', artist: 'RL', duration: 180, isExternal: false }];
    },
    savePlayQueueByIndex: () => Promise.resolve(),
    scrobble: () => Promise.resolve(),
  };

  const eng = Eng.createEngine({ audio: deckA, audioB: deckB, client, prefs });

  await eng.startSongRadio({ seed: { id: 'seed-1', title: 'Seed', artist: 'SA', duration: 200 }, overridePercent: 100 });
  assert.equal(similarCalls, 1);
  assert.ok(eng.getSnapshot().queue.slice(1).every(t => t.isExternal));

  await eng.retuneRadioSession(0);
  assert.ok(similarLog.some(e => e.pct === 0));
  assert.ok(eng.getSnapshot().queue.slice(1).some(t => t.id === 'lib-1'));
  assert.ok(eng.getSnapshot().queue.slice(1).every(t => !t.isExternal));

  await eng.retuneRadioSession(50);
  assert.equal(eng.getSnapshot().radioSession.overridePercent, null);
  assert.ok(eng.getSnapshot().queue.slice(1).some(t => t.isExternal));
  assert.ok(eng.getSnapshot().queue.slice(1).some(t => !t.isExternal));

  eng.playNext({ id: 'pin-next', title: 'Pinned Next', artist: 'PN', duration: 180 });
  eng.enqueue([{ id: 'pin-tail', title: 'Pinned Tail', artist: 'PT', duration: 180 }]);
  deckB.src = '/rest/stream?id=outgoing-fade';
  eng._setCrossfadingForTest(true);
  const stale = eng.retuneRadioSession(0);
  const latest = eng.retuneRadioSession(100);
  await Promise.all([stale, latest]);
  assert.equal(deckB.src, '/rest/stream?id=outgoing-fade');
  eng._setCrossfadingForTest(false);
  const idsAfter = eng.getSnapshot().queue.map(t => t.id);
  assert.equal(idsAfter[0], 'seed-1');
  assert.equal(idsAfter[1], 'pin-next');
  assert.equal(idsAfter[idsAfter.length - 1], 'pin-tail');
  assert.ok(idsAfter.includes('ext-1') && !idsAfter.includes('lib-1'));

  prefs.setUser({ autoRadio: true, radioDiscoveryPercent: 100 });
  eng.playTracks([{ id: 'empty-seed', title: 'Empty', artist: 'EM', duration: 180 }], 0);
  await new Promise(r => setTimeout(r, 15));
  assert.equal(randomCalls, 0);
  assert.equal(eng.getSnapshot().queue.length, 1);
  assert.equal(eng.getSnapshot().radioSession?.notice, RadioMix.ALL_NEW_EMPTY_NOTICE);
  assert.equal(eng.captureQueueState().originalQueue.length, 1);
});

test('radio mix popover patches in place without losing focus, guards drag and keyboard debounce, re-clamps on height change, and CSS uses 2x2 pills', async () => {
  assert.match(playerCss, /\.radio-mix-popover\s+\.radio-mode-pills\s*\{[^}]*grid-template-columns:\s*repeat\(2,\s*minmax\(0,\s*1fr\)\)/s);
  assert.match(playerCss, /@media\s*\(max-width:\s*520px\)\s*\{[^}]*\.radio-mode-pills\s*\{[^}]*grid-template-columns:\s*repeat\(2,\s*minmax\(0,\s*1fr\)\)/s);

  const makeStyle = () => {
    const props = new Map();
    return {
      width: '',
      left: '',
      top: '',
      setProperty(k, v) { props.set(k, String(v)); },
      getPropertyValue(k) { return props.get(k) || ''; },
    };
  };

  const makeNode = (tagName, attrsObj = {}) => {
    const classes = new Set((attrsObj.className || '').split(/\s+/).filter(Boolean));
    const attrs = new Map();
    const dataset = { ...(attrsObj.dataset || {}) };
    const listeners = new Map();
    const node = {
      tagName,
      hidden: Boolean(attrsObj.hidden),
      value: attrsObj.value !== undefined ? String(attrsObj.value) : '',
      textContent: attrsObj.textContent || '',
      dataset,
      style: makeStyle(),
      offsetHeight: 220,
      classList: {
        add(...cs) { for (const c of cs) classes.add(c); },
        remove(...cs) { for (const c of cs) classes.delete(c); },
        contains(c) { return classes.has(c); },
        toggle(c, on) { if (on) classes.add(c); else classes.delete(c); },
      },
      setAttribute(k, v) { attrs.set(k, String(v)); },
      getAttribute(k) { return attrs.has(k) ? attrs.get(k) : null; },
      matches(sel) {
        if (sel === '[data-rmp-slider]') return Boolean(attrsObj.isSlider);
        if (sel === '[data-rmp-mode]') return attrsObj.mode !== undefined;
        if (sel === '[data-rmp-close]') return Boolean(attrsObj.isClose);
        if (sel === '[data-rmp-save-default]') return Boolean(attrsObj.isSave);
        return false;
      },
      closest(sel) { return node.matches(sel) ? node : null; },
      focus() { doc.activeElement = node; },
      addEventListener(type, fn) {
        if (!listeners.has(type)) listeners.set(type, []);
        listeners.get(type).push(fn);
      },
      emit(type, ev = {}) {
        for (const fn of listeners.get(type) || []) fn(ev);
      },
    };
    return node;
  };

  const doc = { activeElement: null };
  const winListeners = new Map();
  const winObj = {
    innerWidth: 1024,
    innerHeight: 600,
    addEventListener(type, fn) {
      if (!winListeners.has(type)) winListeners.set(type, []);
      winListeners.get(type).push(fn);
    },
    emit(type, ev = {}) {
      for (const fn of winListeners.get(type) || []) fn(ev);
    },
  };

  let innerHtmlWrites = 0;
  let clampRectCalls = 0;
  let shellNodes = null;
  const popListeners = new Map();
  const pop = {
    hidden: true,
    dataset: {},
    style: makeStyle(),
    get offsetHeight() {
      let h = 220;
      if (shellNodes?.notice && !shellNodes.notice.hidden) h += 56;
      if (shellNodes?.save && !shellNodes.save.hidden) h += 44;
      return h;
    },
    get innerHTML() { return this._html || ''; },
    set innerHTML(val) {
      innerHtmlWrites += 1;
      this._html = String(val);
      const valMatch = this._html.match(/data-rmp-slider="1"[^>]*|value="(\d+)"/);
      const initPct = (this._html.match(/data-rmp-val="1">(\d+)%/) || [, '50'])[1];
      const noticeHidden = /data-rmp-notice="1"[^>]*hidden/.test(this._html);
      const saveHidden = /data-rmp-save-default="1"[^>]*hidden/.test(this._html);
      const titleMatch = this._html.match(/data-rmp-title="1">([^<]*)</);
      const ratioMatch = this._html.match(/data-rmp-ratio="1">([^<]*)</);
      const noticeMatch = this._html.match(/data-rmp-notice="1"[^>]*>([^<]*)</);
      const saveMatch = this._html.match(/data-rmp-save-default="1"[^>]*>([^<]*)</);
      shellNodes = {
        title: makeNode('DIV', { textContent: titleMatch ? titleMatch[1] : '' }),
        val: makeNode('STRONG', { textContent: `${initPct}%` }),
        slider: makeNode('INPUT', { isSlider: true, value: initPct }),
        ratio: makeNode('DIV', { textContent: ratioMatch ? ratioMatch[1] : '' }),
        notice: makeNode('DIV', { hidden: noticeHidden, textContent: noticeMatch ? noticeMatch[1] : '' }),
        save: makeNode('BUTTON', { isSave: true, hidden: saveHidden, textContent: saveMatch ? saveMatch[1] : '' }),
        modes: RadioMix.RADIO_DISCOVERY_MODES.map(m => makeNode('BUTTON', {
          mode: m.percent,
          dataset: { rmpMode: String(m.percent) },
          className: m.percent === Number(initPct) ? 'radio-mode-pill active' : 'radio-mode-pill',
        })),
      };
      shellNodes.slider.style.setProperty('--range-pct', `${initPct}%`);
      if (valMatch) shellNodes.slider.value = String(initPct);
    },
    querySelector(sel) {
      if (!shellNodes) return null;
      if (sel === '[data-rmp-title]') return shellNodes.title;
      if (sel === '[data-rmp-val]') return shellNodes.val;
      if (sel === '[data-rmp-slider]') return shellNodes.slider;
      if (sel === '[data-rmp-ratio]') return shellNodes.ratio;
      if (sel === '[data-rmp-notice]') return shellNodes.notice;
      if (sel === '[data-rmp-save-default]') return shellNodes.save;
      return null;
    },
    querySelectorAll(sel) {
      if (!shellNodes) return [];
      if (sel === '[data-rmp-mode]') return shellNodes.modes;
      return [];
    },
    addEventListener(type, fn) {
      if (!popListeners.has(type)) popListeners.set(type, []);
      popListeners.get(type).push(fn);
    },
    emit(type, ev = {}) {
      for (const fn of popListeners.get(type) || []) fn(ev);
    },
  };

  const triggerBtn = makeNode('BUTTON');
  triggerBtn.getBoundingClientRect = () => {
    clampRectCalls += 1;
    return { left: 700, right: 860, top: 260, bottom: 292, width: 160, height: 32 };
  };

  const makeAudio = () => ({
    src: '', paused: true, volume: 1, muted: false, currentTime: 0, duration: 200, playbackRate: 1,
    addEventListener() {}, removeEventListener() {}, removeAttribute() {}, load() {},
    play() { this.paused = false; return Promise.resolve(); },
    pause() { this.paused = true; },
  });
  const prefs = Prefs.createPrefsStore();
  const client = {
    isSignedIn: () => true,
    getQuality: () => ({ key: 'original', shortLabel: 'Original', format: 'raw', maxBitRate: 0 }),
    streamUrl: id => `/rest/stream?id=${id}`,
    coverArtUrl: id => `/rest/getCoverArt?id=${id}`,
    getSimilarSongs2: async (id, _count, opts = {}) => {
      if (id === 'seed-empty' && opts.discoveryPercent === 100) return [];
      return [
        { id: 'l1', title: 'Lib 1', artist: 'LA1', duration: 180, isExternal: false },
        { id: 'e1', title: 'Ext 1', artist: 'EA1', duration: 180, isExternal: true },
      ];
    },
    savePlayQueueByIndex: () => Promise.resolve(),
    scrobble: () => Promise.resolve(),
  };
  let onEngineChange = null;
  const eng = Eng.createEngine({
    audio: makeAudio(),
    audioB: makeAudio(),
    client,
    prefs,
    onChange: snap => { if (onEngineChange) onEngineChange(snap); },
  });

  let retuneSpies = [];
  const origRetune = eng.retuneRadioSession;
  eng.retuneRadioSession = (...args) => {
    retuneSpies.push(args[0]);
    return origRetune(...args);
  };

  const pendingTimers = new Map();
  let timerSeq = 0;
  const toasts = [];
  const popBlock = sliceBlock(appSrc, 'let radioMixTriggerEl = null;', "$('track-action-menu')?.addEventListener('click', ev => {");
  const ctx = {
    root: { OctoRadioMix: RadioMix },
    window: winObj,
    doc,
    $: id => {
      if (id === 'radio-mix-popover') return pop;
      if (id === 'queue-radio-mix-pill') return triggerBtn;
      return null;
    },
    esc: s => String(s ?? ''),
    prefs,
    engine: eng,
    ui: { detailSongs: [], supportsRadioDiscovery: true },
    toast: msg => toasts.push(msg),
    isOverlayActive: () => false,
    setTimeout: (fn, ms) => {
      timerSeq += 1;
      pendingTimers.set(timerSeq, { fn, ms });
      return timerSeq;
    },
    clearTimeout: id => { pendingTimers.delete(id); },
  };
  vm.createContext(ctx);
  vm.runInContext(
    `${popBlock}\nthis.api = { setRadioMixPopoverOpen, renderRadioMixPopoverContent };`,
    ctx,
  );
  const { api } = ctx;

  onEngineChange = snap => {
    if (!pop.hidden && snap.radioSession) api.renderRadioMixPopoverContent(snap);
  };

  await eng.startSongRadio({ seed: { id: 'seed-empty', title: 'Seed', artist: 'SA', duration: 200 } });
  api.setRadioMixPopoverOpen(true, triggerBtn, 'queue');
  assert.equal(innerHtmlWrites, 1);
  assert.equal(pop.hidden, false);
  const sliderBefore = pop.querySelector('[data-rmp-slider]');
  const pillBefore = pop.querySelectorAll('[data-rmp-mode]')[2];
  assert.equal(doc.activeElement, sliderBefore);
  assert.equal(pop.querySelector('[data-rmp-save-default]').hidden, true);
  const clampsAfterOpen = clampRectCalls;

  await eng.retuneRadioSession(75);
  assert.equal(innerHtmlWrites, 1);
  assert.equal(pop.querySelector('[data-rmp-slider]'), sliderBefore);
  assert.equal(pop.querySelectorAll('[data-rmp-mode]')[2], pillBefore);
  assert.equal(doc.activeElement, sliderBefore);
  assert.equal(sliderBefore.value, '75');
  assert.equal(sliderBefore.style.getPropertyValue('--range-pct'), '75%');
  assert.equal(pop.querySelector('[data-rmp-val]').textContent, '75%');
  assert.equal(pop.querySelector('[data-rmp-save-default]').hidden, false);
  assert.equal(pop.querySelector('[data-rmp-save-default]').textContent, 'Save as default (75%)');
  assert.ok(clampRectCalls > clampsAfterOpen);

  const clampsBeforeNotice = clampRectCalls;
  await eng.retuneRadioSession(100);
  assert.equal(innerHtmlWrites, 1);
  assert.equal(pop.querySelector('[data-rmp-slider]'), sliderBefore);
  assert.equal(pop.querySelector('[data-rmp-notice]').hidden, false);
  assert.equal(pop.querySelector('[data-rmp-notice]').textContent, 'Found 1 new song outside your library (no more matches from providers)');
  assert.ok(clampRectCalls > clampsBeforeNotice);

  pop.emit('pointerdown', { target: sliderBefore });
  sliderBefore.value = '30';
  pop.emit('input', { target: sliderBefore });
  api.renderRadioMixPopoverContent(eng.getSnapshot());
  assert.equal(sliderBefore.value, '30');
  assert.equal(pop.querySelector('[data-rmp-val]').textContent, '30%');
  winObj.emit('pointerup', {});
  api.renderRadioMixPopoverContent(eng.getSnapshot());
  assert.equal(sliderBefore.value, '100');
  assert.equal(pop.querySelector('[data-rmp-val]').textContent, '100%');

  retuneSpies = [];
  for (const nextVal of ['95', '90', '85', '80', '75']) {
    pop.emit('keydown', { key: 'ArrowLeft', target: sliderBefore });
    sliderBefore.value = nextVal;
    pop.emit('input', { target: sliderBefore });
    pop.emit('change', { target: sliderBefore });
  }
  assert.equal(retuneSpies.length, 0);
  api.renderRadioMixPopoverContent(eng.getSnapshot());
  assert.equal(sliderBefore.value, '75');
  assert.equal(pendingTimers.size, 1);
  const [rmpTimer] = [...pendingTimers.values()];
  assert.equal(rmpTimer.ms, 250);
  pendingTimers.clear();
  rmpTimer.fn();
  await new Promise(r => setTimeout(r, 10));
  assert.deepEqual(retuneSpies, [75]);
  assert.equal(innerHtmlWrites, 1);
  assert.equal(pop.querySelector('[data-rmp-slider]'), sliderBefore);
  assert.equal(doc.activeElement, sliderBefore);

  await eng.startSongRadio({ seed: { id: 'seed-2', title: 'Second', artist: 'SB', duration: 200 } });
  assert.equal(innerHtmlWrites, 2);
  assert.equal(pop.dataset.sessionId, String(eng.getSnapshot().radioSession.id));
});

test('Settings Apply now guards stale async repaint and Settings discovery slider debounces keyboard steps cleanly', async () => {
  const settingsHandlersBlock = sliceBlock(appSrc, 'let discoveryKeyTimer = null;', 'function openMobileMoreModal()');
  const trimmedBlock = settingsHandlersBlock.replace(/\n\s*\}\s*$/, '');

  const listeners = new Map();
  const rootEl = {
    querySelector: () => null,
    querySelectorAll: () => [],
    addEventListener(type, fn) {
      if (!listeners.has(type)) listeners.set(type, []);
      listeners.get(type).push(fn);
    },
    emit(type, ev = {}) {
      for (const fn of listeners.get(type) || []) fn(ev);
    },
  };
  const pane = { innerHTML: 'initial', isConnected: true };
  let activeTab = 'playback';
  let hydrateCalls = 0;
  let applyResolvers = [];
  const setUserCalls = [];
  const toasts = [];
  const pendingTimers = new Map();
  let timerSeq = 0;

  const ctx = {
    root: { OctoRadioMix: RadioMix },
    rootEl,
    pane,
    SETTINGS_TABS: ['playback', 'eq', 'appearance', 'shortcuts', 'apps'],
    OCTO_APP_URLS: App.OCTO_APP_URLS,
    get activeTab() { return activeTab; },
    set activeTab(v) { activeTab = v; },
    renderTabContent: tab => `rendered:${tab}`,
    hydrateOutputDevices: () => { hydrateCalls += 1; },
    animatePanelIn() {},
    pushHash() {},
    toast: msg => toasts.push(msg),
    announce() {},
    openShortcutsModal() {},
    recordUndo() {},
    runUndo() {},
    prefs: {
      setUser: patch => setUserCalls.push(patch),
      setDevice() {},
      getUser: () => ({ eqBands: [0, 0, 0, 0, 0, 0, 0, 0, 0, 0] }),
      resetDevice: () => ({}),
      restoreDevice() {},
    },
    client: { getQuality: () => ({ shortLabel: 'Original' }) },
    engine: {
      getSnapshot: () => ({ radioSession: { id: 1, overridePercent: 75, effectivePercent: 75 } }),
      applyGlobalRadioDefaultNow: () => new Promise(resolve => applyResolvers.push(resolve)),
    },
    setTimeout: (fn, ms) => {
      timerSeq += 1;
      pendingTimers.set(timerSeq, { fn, ms });
      return timerSeq;
    },
    clearTimeout: id => { pendingTimers.delete(id); },
  };
  vm.createContext(ctx);
  vm.runInContext(trimmedBlock, ctx);

  const applyBtnTarget = { closest: sel => (sel === '[data-apply-radio-default]' ? {} : null) };
  rootEl.emit('click', { target: applyBtnTarget });
  activeTab = 'eq';
  applyResolvers.shift()({ notice: 'Applied' });
  await Promise.resolve();
  assert.equal(pane.innerHTML, 'initial');
  assert.equal(hydrateCalls, 0);
  assert.equal(toasts[toasts.length - 1], 'Applied');

  activeTab = 'playback';
  rootEl.emit('click', { target: applyBtnTarget });
  pane.isConnected = false;
  applyResolvers.shift()({ notice: null });
  await Promise.resolve();
  assert.equal(pane.innerHTML, 'initial');
  assert.equal(hydrateCalls, 0);

  pane.isConnected = true;
  rootEl.emit('click', { target: applyBtnTarget });
  applyResolvers.shift()({ notice: null });
  await Promise.resolve();
  assert.equal(pane.innerHTML, 'rendered:playback');
  assert.equal(hydrateCalls, 1);

  const rangeEl = {
    value: '50',
    matches: sel => sel === '[data-discovery-range]',
    closest: sel => (sel === '[data-discovery-range]' ? rangeEl : null),
    style: { setProperty() {} },
  };
  for (const val of ['55', '60', '65', '70', '75']) {
    rootEl.emit('keydown', { key: 'ArrowRight', target: rangeEl });
    rangeEl.value = val;
    rootEl.emit('change', { target: rangeEl });
  }
  assert.equal(setUserCalls.length, 0);
  assert.equal(pendingTimers.size, 1);
  const [settingsTimer] = [...pendingTimers.values()];
  assert.equal(settingsTimer.ms, 250);
  pendingTimers.clear();
  settingsTimer.fn();
  assert.equal(setUserCalls.length, 1);
  assert.equal(setUserCalls[0].radioDiscoveryPercent, 75);

  rootEl.emit('keydown', { key: 'ArrowLeft', target: rangeEl });
  rootEl.emit('pointerdown', { target: rangeEl });
  rangeEl.value = '25';
  rootEl.emit('change', { target: rangeEl });
  assert.equal(setUserCalls.length, 2);
  assert.equal(setUserCalls[1].radioDiscoveryPercent, 25);
});

test('engine removeAt clears radioSession when emptying queue and retuneRadioSession(0) works without OctoRadioMix', async () => {
  const makeAudio = () => ({
    src: '', paused: true, volume: 1, muted: false, currentTime: 0, duration: 200, playbackRate: 1,
    addEventListener() {}, removeEventListener() {}, removeAttribute() {}, load() {},
    play() { this.paused = false; return Promise.resolve(); },
    pause() { this.paused = true; },
  });
  const prefs = Prefs.createPrefsStore();
  const client = {
    isSignedIn: () => true,
    getQuality: () => ({ key: 'original', shortLabel: 'Original', format: 'raw', maxBitRate: 0 }),
    streamUrl: id => `/rest/stream?id=${id}`,
    coverArtUrl: id => `/rest/getCoverArt?id=${id}`,
    getSimilarSongs2: async () => [],
    savePlayQueueByIndex: () => Promise.resolve(),
    scrobble: () => Promise.resolve(),
  };
  const eng = Eng.createEngine({ audio: makeAudio(), audioB: makeAudio(), client, prefs });

  await eng.startSongRadio({ seed: { id: 'solo-seed', title: 'Solo', artist: 'S', duration: 200 }, overridePercent: 100 });
  assert.equal(eng.getSnapshot().queue.length, 1);
  assert.ok(eng.getSnapshot().radioSession !== null);

  eng.removeAt(0);
  assert.equal(eng.getSnapshot().queue.length, 0);
  assert.equal(eng.getSnapshot().radioSession, null);

  await eng.startSongRadio({ seed: { id: 'zero-seed', title: 'Zero', artist: 'Z', duration: 200 } });
  const savedMix = sandbox.window.OctoRadioMix;
  try {
    sandbox.window.OctoRadioMix = undefined;
    const res = await eng.retuneRadioSession(0);
    assert.equal(res.effectivePercent, 0);
    assert.equal(eng.getSnapshot().radioSession.overridePercent, 0);
  } finally {
    sandbox.window.OctoRadioMix = savedMix;
  }
});

function makeFixMemStorage() {
  const map = new Map();
  return {
    getItem: k => (map.has(k) ? map.get(k) : null),
    setItem: (k, v) => map.set(k, String(v)),
    removeItem: k => map.delete(k),
  };
}

test('T-W1a: subsonic postForm, octoSongFix APIs, streamRevisions, multi-key coverRevisions, and signOut clear', async () => {
  const calls = [];
  const originBase = 'http:' + '/' + '/localhost';
  const fetchImpl = async (url, init = {}) => {
    calls.push({ url, init });
    const endpoint = String(url).split('/rest/')[1].split('?')[0];
    const payloads = {
      ping: {},
      getSongFixOptions: { songFixOptions: { id: 's1', origin: 'library', canReplace: true } },
      fixSong: { songFix: { fixId: 'fx-1', id: 's1', state: 'searching' } },
      getSongFixStatus: { songFix: { fixId: 'fx-1', id: 's1', state: 'done', reloadMode: 'restart', revision: 7 } },
      getStreamVersions: { streamVersions: { id: 'ext-1', version: [{ videoId: 'v1', title: 'Official' }] } },
      setStreamVersion: { streamVersions: { id: 'ext-1', playing: { videoId: 'v1' }, ids: ['ext-1'] } },
      findSongs: { foundSongs: { id: 'srch-1', state: 'searching', candidate: [] } },
      getFoundSongs: { foundSongs: { id: 'srch-1', state: 'done', candidate: [{ id: 'c1', quality: 'FLAC' }] } },
      pickFoundSong: { pick: { state: 'queued', detail: 'Started' } },
      getLyricsCandidates: { lyricsCandidates: { id: 's1', choice: 'auto', candidate: [{ id: 'lrc:1', kind: 'line' }] } },
      setLyricsChoice: { lyricsChoice: { id: 's1', choice: 'lrc:1' } },
      libraryAction: { libraryAction: { id: 's1', action: 'cover-swap', state: 'applied', detail: 'Updated' } },
    };
    return {
      ok: true,
      status: 200,
      json: async () => ({ 'subsonic-response': { status: 'ok', version: '1.16.1', ...(payloads[endpoint] || {}) } }),
    };
  };

  const client = Sub.createClient({ fetchImpl, storage: makeFixMemStorage(), baseOrigin: '' });
  await client.signIn({ mode: 'token', username: 'brandon', password: 'pw', salt: 's123' });
  calls.length = 0;

  const opts = await client.getSongFixOptions('s1');
  assert.equal(opts.id, 's1');
  assert.equal(calls[0].init.method, undefined);
  assert.match(calls[0].url, /\/rest\/getSongFixOptions\?/);

  const started = await client.fixSong({ id: 's1', action: 'replace', issue: 'instrumental', manualPick: false });
  assert.equal(started.fixId, 'fx-1');
  assert.equal(calls[1].url, '/rest/fixSong');
  assert.equal(calls[1].init.method, 'POST');
  assert.equal(calls[1].init.headers['Content-Type'], 'application/x-www-form-urlencoded');
  const fixBody = new URLSearchParams(calls[1].init.body);
  assert.equal(fixBody.get('u'), 'brandon');
  assert.equal(fixBody.get('s'), 's123');
  assert.ok(fixBody.get('t'));
  assert.equal(fixBody.get('f'), 'json');
  assert.equal(fixBody.get('id'), 's1');
  assert.equal(fixBody.get('action'), 'replace');
  assert.equal(fixBody.get('issue'), 'instrumental');
  assert.equal(fixBody.get('manualPick'), 'false');

  const st = await client.getSongFixStatus({ fixId: 'fx-1', id: 's1' });
  assert.equal(st.state, 'done');
  assert.equal(new URL(calls[2].url, originBase).searchParams.get('fixId'), 'fx-1');

  const sv = await client.getStreamVersions('ext-1');
  assert.equal(sv.version.length, 1);
  const svSet = await client.setStreamVersion({ id: 'ext-1', choice: 'v1' });
  assert.equal(svSet.playing.videoId, 'v1');
  assert.equal(calls[4].url, '/rest/setStreamVersion');
  assert.equal(calls[4].init.method, 'POST');
  assert.equal(new URLSearchParams(calls[4].init.body).get('video'), 'v1');
  assert.equal(new URLSearchParams(calls[4].init.body).get('u'), 'brandon');

  const f1 = await client.findSongs('s1');
  assert.equal(f1.id, 'srch-1');
  const f2 = await client.getFoundSongs('srch-1');
  assert.equal(f2.candidate.length, 1);
  const p1 = await client.pickFoundSong({ searchId: 'srch-1', index: 0 });
  assert.equal(p1.state, 'queued');
  assert.equal(calls[7].url, '/rest/pickFoundSong');
  assert.equal(new URLSearchParams(calls[7].init.body).get('search'), 'srch-1');
  assert.equal(new URLSearchParams(calls[7].init.body).get('candidate'), '0');

  const lc = await client.getLyricsCandidates('s1');
  assert.equal(lc.candidate.length, 1);
  const ls = await client.setLyricsChoice({ id: 's1', choice: 'lrc:1' });
  assert.equal(ls.choice, 'lrc:1');
  assert.equal(calls[9].url, '/rest/setLyricsChoice');
  assert.equal(new URLSearchParams(calls[9].init.body).get('candidate'), 'lrc:1');

  const la = await client.libraryAction({ id: 's1', action: 'cover-swap' });
  assert.equal(la.state, 'applied');
  assert.equal(calls[10].url, '/rest/libraryAction');
  assert.equal(new URLSearchParams(calls[10].init.body).get('action'), 'cover-swap');

  assert.equal(new URL(client.streamUrl('s1'), originBase).searchParams.get('octoPlay'), null);
  client.setStreamRevision('s1', 99);
  assert.equal(new URL(client.streamUrl('s1'), originBase).searchParams.get('octoPlay'), '99');
  assert.equal(new URL(client.streamUrl('s1', { timeOffset: 15 }), originBase).searchParams.get('octoPlay'), '99');
  assert.equal(new URL(client.streamUrl('s2'), originBase).searchParams.get('octoPlay'), null);

  const coverAliases = [...App.collectCoverAliasIds({ id: 's1', coverArt: 'mf-s1', albumId: 'a1' })].sort();
  assert.deepEqual(coverAliases, ['a1', 'al-a1', 'mf-s1', 's1']);
  client.setCoverRevision(coverAliases, 777);
  for (const key of ['s1', 'mf-s1', 'a1', 'al-a1']) {
    assert.equal(new URL(client.coverArtUrl(key, 400), originBase).searchParams.get('_cb'), '777');
  }
  assert.equal(new URL(client.coverArtUrl('other', 400), originBase).searchParams.get('_cb'), null);

  client.signOut();
  await client.signIn({ mode: 'apiKey', apiKey: 'key-xyz', username: 'brandon' });
  assert.equal(new URL(client.streamUrl('s1'), originBase).searchParams.get('octoPlay'), null);
  for (const key of ['s1', 'mf-s1', 'a1', 'al-a1']) {
    assert.equal(new URL(client.coverArtUrl(key, 400), originBase).searchParams.get('_cb'), null);
  }
  await client.postForm('fixSong', { id: 's1', action: 'putBack' });
  const keyBody = new URLSearchParams(calls[calls.length - 1].init.body);
  assert.equal(keyBody.get('apiKey'), 'key-xyz');
  assert.equal(keyBody.get('action'), 'putBack');
});

test('T-W1b: engine clearStagedIfSong evicts deck B, updateTrackMetadata patches queue+originalQueue+history, and reloadCurrent preserves wasPlaying', () => {
  const makeAudio = () => {
    const map = new Map();
    return {
      src: '', paused: true, volume: 1, muted: false, currentTime: 0, duration: 200, playbackRate: 1,
      playCalls: 0, loadCalls: 0,
      addEventListener(type, fn) { if (!map.has(type)) map.set(type, []); map.get(type).push(fn); },
      removeEventListener(type, fn) {
        const arr = map.get(type);
        if (!arr) return;
        const idx = arr.indexOf(fn);
        if (idx >= 0) arr.splice(idx, 1);
      },
      removeAttribute(a) { if (a === 'src') this.src = ''; },
      emit(type) { for (const fn of [...(map.get(type) || [])]) fn(); },
      load() { this.loadCalls += 1; },
      play() { this.playCalls += 1; this.paused = false; this.emit('play'); return Promise.resolve(); },
      pause() { this.paused = true; this.emit('pause'); },
    };
  };

  const deckA = makeAudio();
  const deckB = makeAudio();
  const prefs = Prefs.createPrefsStore();
  prefs.setUser({ gapless: true, crossfadeSec: 0 });
  const storage = makeFixMemStorage();
  storage.setItem('octo.webplayer.session.v1', JSON.stringify({ mode: 'token', username: 'u', token: 't', salt: 's' }));
  const authedClient = Sub.createClient({
    fetchImpl: async () => ({ ok: true, status: 200, json: async () => ({ 'subsonic-response': { status: 'ok' } }) }),
    storage,
    baseOrigin: '',
  });
  const eng = Eng.createEngine({ audio: deckA, audioB: deckB, client: authedClient, prefs });
  const s1 = { id: 's1', title: 'Wick Man', artist: 'Drake', album: 'For All The Dogs', duration: 200, suffix: 'mp3', bitRate: 128 };
  const s2 = { id: 's2', title: 'Track Two', artist: 'Drake', album: 'For All The Dogs', duration: 180, suffix: 'flac', bitRate: 900 };
  eng.playTracks([s1, s2], 0);

  deckA.currentTime = 194;
  deckA.emit('timeupdate');
  assert.match(deckB.src, /id=s2/);
  assert.equal(eng.clearStagedIfSong('other'), false);
  assert.match(deckB.src, /id=s2/);
  assert.equal(eng.clearStagedIfSong('s2'), true);
  assert.equal(deckB.src, '');

  eng.next(false);
  assert.equal(eng.getSnapshot().track.id, 's2');
  assert.equal(eng.getSnapshot().history[0].id, 's1');
  eng.updateTrackMetadata('s1', { title: 'Wick Man (Vocal)', suffix: 'flac', bitRate: 1024 });
  assert.equal(eng.getSnapshot().queue.find(t => t.id === 's1').title, 'Wick Man (Vocal)');
  assert.equal(eng.captureQueueState().originalQueue.find(t => t.id === 's1').suffix, 'flac');
  assert.equal(eng.getSnapshot().history.find(t => t.id === 's1').bitRate, 1024);

  eng.jumpTo(0);
  eng.pause();
  assert.equal(deckA.paused, true);
  const pausedPlayCallsBefore = deckA.playCalls;
  authedClient.setStreamRevision('s1', 42);
  deckA.currentTime = 48;
  assert.equal(eng.reloadCurrent({ preservePosition: false }), true);
  assert.match(deckA.src, /octoPlay=42/);
  assert.equal(deckA.playCalls, pausedPlayCallsBefore);
  assert.equal(eng.getSnapshot().playing, false);
  assert.equal(eng.getSnapshot().currentTime, 0);

  eng.play();
  assert.equal(deckA.paused, false);
  deckA.currentTime = 53;
  const playingCallsBefore = deckA.playCalls;
  authedClient.setStreamRevision('s1', 43);
  assert.equal(eng.reloadCurrent({ preservePosition: true }), true);
  assert.match(deckA.src, /octoPlay=43/);
  assert.equal(deckA.playCalls, playingCallsBefore + 1);
  deckA.emit('loadedmetadata');
  assert.equal(deckA.currentTime, 53);

  authedClient.setStreamRevision('s1', 44);
  assert.equal(eng.reloadCurrent({ preservePosition: false }), true);
  assert.match(deckA.src, /octoPlay=44/);
  assert.equal(eng.getSnapshot().currentTime, 0);
});

test('T-W1c: sw.js v9 bump, Lens markup and layering, mobile imm-actions-bar preservation, and zero-allowlist SONG_FIX_WORDS sweep', () => {
  assert.match(swSrc, /const CACHE_NAME = 'octo-afterglow-shell-v14';/);

  const immBarStart = indexHtml.indexOf('<div class="imm-actions-bar');
  const immBarEnd = indexHtml.indexOf('</div>', indexHtml.indexOf('id="imm-more"'));
  const immBarHtml = indexHtml.slice(immBarStart, immBarEnd + 6);
  assert.match(immBarHtml, /id="imm-more"/);
  assert.match(immBarHtml, /id="imm-share"/);
  assert.match(immBarHtml, /id="imm-add-pl"/);
  const mobileBlock = playerCss.slice(playerCss.indexOf('@media (max-width: 768px)'));
  assert.match(mobileBlock, /\.imm-actions-bar #imm-share,\s*\.imm-actions-bar #imm-add-pl\s*\{\s*display:\s*none;\s*\}/);

  assert.match(indexHtml, /<div class="menu track-menu" id="track-menu" role="menu" aria-label="Track options" hidden><\/div>/);
  const trackMenuPos = indexHtml.indexOf('id="track-menu"');
  const immPos = indexHtml.indexOf('id="immersive-view"');
  assert.ok(trackMenuPos > 0 && trackMenuPos < immPos);
  assert.match(playerCss, /--z-immersive:\s*50;/);
  assert.match(playerCss, /--z-modal:\s*60;/);
  assert.match(playerCss, /--z-menu:\s*65;/);
  assert.match(playerCss, /\.modal-card\.modal-fix\s*\{[^}]*display:\s*flex;[^}]*flex-direction:\s*column;[^}]*background:\s*var\(--modal-bg\);/s);
  assert.match(playerCss, /\.fix-footer\s*\{[^}]*position:\s*sticky;[^}]*bottom:\s*0;/s);
  assert.match(playerCss, /\.fix-version-main\s*\{[^}]*flex:\s*1\s+1\s+auto;/s);
  const fixBlock = sliceBlock(appSrc, '    let trackMenuState = null;', '    function openSettingsModal(');
  assert.doesNotMatch(fixBlock, /glaze\s+frosted|frosted/);

  assert.strictEqual(sandbox.window.OctoSongFixWords, App.SONG_FIX_WORDS);
  const wordsEntries = Object.entries(App.SONG_FIX_WORDS);
  assert.ok(wordsEntries.length >= 60);
  const bannedPatterns = [
    /\u2014|\u2013/,
    /\bpreview\b/i,
    /\bdry run\b/i,
    /HTTP\s*\{/i,
    /\bquarantine\b/i,
    /\bslskd\b/i,
    /\blossless\b/i,
    /\b(favourite|colour|catalogue)\b/i,
  ];
  for (const [key, val] of wordsEntries) {
    assert.equal(typeof val, 'string', `SONG_FIX_WORDS.${key} must be a string`);
    assert.ok(val.trim().length > 0, `SONG_FIX_WORDS.${key} must be non-empty`);
    for (const pat of bannedPatterns) {
      assert.doesNotMatch(val, pat, `SONG_FIX_WORDS.${key} matched forbidden pattern ${pat}`);
    }
  }
  assert.doesNotMatch(fixBlock, /\u2014|\u2013/);
  for (const pat of [/\bpreview\b/i, /\bdry run\b/i, /HTTP\s*\{/i, /\bquarantine\b/i, /\bslskd\b/i, /\blossless\b/i]) {
    assert.doesNotMatch(fixBlock, pat, `Fix flow code matched forbidden pattern ${pat}`);
  }
});

test('T-W1d: extension hydration, #track-menu shareRole/fix gating, upward flip, returnFocusTo, Escape order, and modal shortcut suppression', async () => {
  const helpersBlock = sliceBlock(appSrc, '  function esc(value)', '  function greetingForHour(');
  const pureFixBlock = sliceBlock(appSrc, '  const SONG_FIX_POLL_MS = 1200;', '  const MAX_ACQ_ENTRIES = 500;');
  const modalBlock = sliceBlock(appSrc, '    function openModal(', '    function syncHistoryButtons()');
  const fixUiBlock = sliceBlock(appSrc, '    let trackMenuState = null;', '    function openSettingsModal(');
  const hydrateBlock = sliceBlock(appSrc, '    async function hydrateUserProfile()', '    async function enterApp()');
  const signOutBlock = sliceBlock(appSrc, '    function signOutUser()', '    function showAuthScreen(');
  const keyBlock = sliceBlock(appSrc, "    doc.addEventListener('keydown', ev => {", '    async function bootSession() {');

  const makeEl = (id = '') => {
    const classes = new Set();
    const attrs = new Map();
    const listeners = new Map();
    let focusedCount = 0;
    const el = {
      id,
      innerHTML: '',
      textContent: '',
      hidden: true,
      dataset: {},
      style: {},
      offsetWidth: 256,
      offsetHeight: 280,
      onclick: null,
      classList: {
        add(...cs) { for (const c of cs) classes.add(c); },
        remove(...cs) { for (const c of cs) classes.delete(c); },
        contains(c) { return classes.has(c); },
        toggle(c, on) { if (on) classes.add(c); else classes.delete(c); },
      },
      setAttribute(k, v) { attrs.set(k, String(v)); },
      getAttribute(k) { return attrs.has(k) ? attrs.get(k) : null; },
      contains() { return false; },
      querySelector() { return null; },
      querySelectorAll() { return []; },
      focus() { focusedCount += 1; },
      get focusedCount() { return focusedCount; },
      addEventListener(t, fn) {
        if (!listeners.has(t)) listeners.set(t, []);
        listeners.get(t).push(fn);
      },
      emit(t, ev) { for (const fn of [...(listeners.get(t) || [])]) fn(ev); },
    };
    return el;
  };

  const docListeners = new Map();
  const trackMenu = makeEl('track-menu');
  const trackActionMenu = makeEl('track-action-menu');
  const radioMixPop = makeEl('radio-mix-popover');
  const accountMenu = makeEl('account-menu');
  const modalBackdrop = makeEl('modal-backdrop');
  const modalCard = makeEl('modal-card');
  const modalTitle = makeEl('modal-title');
  const modalBody = makeEl('modal-body');
  const immView = makeEl('immersive-view');
  const queueBackdrop = makeEl('queue-drawer-backdrop');
  const immShare = makeEl('imm-share');
  const els = new Map([
    ['track-menu', trackMenu],
    ['track-action-menu', trackActionMenu],
    ['radio-mix-popover', radioMixPop],
    ['account-menu', accountMenu],
    ['modal-backdrop', modalBackdrop],
    ['modal-card', modalCard],
    ['modal-title', modalTitle],
    ['modal-body', modalBody],
    ['immersive-view', immView],
    ['queue-drawer-backdrop', queueBackdrop],
    ['imm-share', immShare],
  ]);

  let shortcutHits = 0;
  let immClosed = 0;
  let queueClosed = 0;
  const ui = {
    userProfile: null,
    extensions: [],
    supportsRadioDiscovery: false,
    supportsSongFix: false,
    supportsStreamVersions: false,
    supportsManage: false,
    supportsLyricsChoice: false,
    lastModalTrigger: null,
    modalOnClose: null,
    modalSessionId: 0,
    modalCardClass: '',
    lastArtId: '',
    stageTracks: new Map(),
    detailSongs: [],
  };
  const doc = {
    activeElement: null,
    body: { classList: { toggle() {} } },
    addEventListener(t, fn) {
      if (!docListeners.has(t)) docListeners.set(t, []);
      docListeners.get(t).push(fn);
    },
    emit(t, ev) { for (const fn of [...(docListeners.get(t) || [])]) fn(ev); },
  };
  let returnedExts = [
    { name: 'octoSongFix', versions: [1] },
    { name: 'octoStreamVersions', versions: [1] },
    { name: 'octoManage', versions: [1] },
  ];
  let returnedUser = { username: 'brandon', adminRole: true, shareRole: true };

  const ctx = {
    window: { innerWidth: 1280, innerHeight: 720, localStorage: makeFixMemStorage() },
    doc,
    ui,
    prefs: { setActiveUser() {}, getDevice: () => ({ singleKeyShortcuts: true }) },
    manage: null,
    capabilities: null,
    liveChannel: null,
    faviconState: { lastUrl: null, seq: 0 },
    lastLiveSig: '',
    publishLiveState() {},
    updateDynamicFavicon() {},
    syncBufferingVisual() {},
    showAuthScreen() {},
    isExternalItem: App.isExternalItem,
    isExternalLive: item => App.isExternalItem(item),
    hasRadioDiscoveryExtension: App.hasRadioDiscoveryExtension,
    formatCodecBadge: App.formatCodecBadge,
    buildArtHtml: url => `<img src="${url}" />`,
    DEFAULT_ART_FALLBACK: '',
    $: id => els.get(id) || null,
    isOverlayActive: el => Boolean(el && !el.hidden && !el.classList.contains('is-closing')),
    openOverlay: el => { el.hidden = false; el.classList.remove('is-closing'); },
    closeOverlay: (el, _ms, cb) => { el.hidden = true; if (typeof cb === 'function') cb(); },
    syncOverlayScrollLock() {},
    getFocusable: () => [],
    isCommandPaletteOpen: () => false,
    canOpenCommandPalette: () => false,
    closeCommandPalette() {},
    isItemContextMenuOpen: () => false,
    closeItemContextMenu() {},
    setAccountMenuOpen: open => { accountMenu.hidden = !open; },
    setImmersiveOpen: open => { immView.hidden = !open; if (!open) immClosed += 1; },
    toggleQueueDrawer: open => { queueBackdrop.hidden = !open; if (!open) queueClosed += 1; },
    focusGlobalSearch: () => { shortcutHits += 1; },
    openSettingsModal: () => { shortcutHits += 1; },
    openSignalPathModal: () => { shortcutHits += 1; },
    runUndo: () => { shortcutHits += 1; return true; },
    toast() {},
    engine: {
      getSnapshot: () => ({ track: { id: 's1', title: 'Wick Man' }, currentTime: 10 }),
      togglePlay: () => { shortcutHits += 1; },
      toggleMute: () => { shortcutHits += 1; },
      toggleShuffle: () => { shortcutHits += 1; },
      cycleRepeat: () => { shortcutHits += 1; },
      next: () => { shortcutHits += 1; },
      prev: () => { shortcutHits += 1; },
      seek: () => { shortcutHits += 1; },
      clearQueue() {},
    },
    client: {
      getSession: () => ({ username: 'brandon' }),
      getOpenSubsonicExtensions: async () => returnedExts,
      getUser: async () => returnedUser,
      coverArtUrl: (id, size) => `/rest/getCoverArt?id=${id}&size=${size}`,
      signOut() {},
    },
    setTimeout,
    clearTimeout,
  };
  vm.createContext(ctx);
  vm.runInContext(
    `${helpersBlock}\n${pureFixBlock}\n${modalBlock}\n${fixUiBlock}\n${hydrateBlock}\n${signOutBlock}\n${keyBlock}\nthis.api = { hydrateUserProfile, signOutUser, openTrackMenu, closeTrackMenu, openModal, closeModal, openSongFixModal };`,
    ctx,
  );
  const { api } = ctx;

  await api.hydrateUserProfile();
  assert.equal(ui.supportsSongFix, true);
  assert.equal(ui.supportsStreamVersions, true);
  assert.equal(ui.supportsManage, true);

  const bottomTrigger = makeEl('imm-more');
  bottomTrigger.getBoundingClientRect = () => ({ left: 900, right: 940, top: 650, bottom: 690 });
  api.openTrackMenu({ song: { id: 's1', title: 'Wick Man', artist: 'Drake' }, trigger: bottomTrigger, fromImmersive: true });
  assert.equal(trackMenu.hidden, false);
  assert.equal(trackMenu.dataset.flipped, 'up');
  assert.ok(parseInt(trackMenu.style.top, 10) < 650);
  assert.match(trackMenu.innerHTML, /Fix this song/);
  assert.match(trackMenu.innerHTML, /Song details/);
  assert.match(trackMenu.innerHTML, /Share link/);

  ui.userProfile = { username: 'kid', shareRole: false };
  api.openTrackMenu({ song: { id: 's1', title: 'Wick Man', artist: 'Drake' }, trigger: bottomTrigger });
  assert.doesNotMatch(trackMenu.innerHTML, /Share link/);

  api.openTrackMenu({ song: { id: 'radio:1', name: 'Jazz FM' }, trigger: bottomTrigger, isRadio: true });
  assert.equal(trackMenu.hidden, true);
  assert.doesNotMatch(trackMenu.innerHTML, /Fix this song/);

  api.openTrackMenu({ song: { id: 'local:1', title: 'Disk Track', isLocal: true }, trigger: bottomTrigger });
  assert.doesNotMatch(trackMenu.innerHTML, /Fix this song/);

  ui.supportsSongFix = false;
  ui.supportsStreamVersions = false;
  api.openTrackMenu({ song: { id: 's1', title: 'Wick Man' }, trigger: bottomTrigger });
  assert.doesNotMatch(trackMenu.innerHTML, /Fix this song/);

  ui.supportsStreamVersions = true;
  api.openTrackMenu({ song: { id: 'ext-9', title: 'Outside Hit', isExternal: true }, trigger: bottomTrigger });
  assert.match(trackMenu.innerHTML, /Fix this song/);
  assert.equal(bottomTrigger.getAttribute('aria-expanded'), 'true');

  const otherTrigger = makeEl('row-more-2');
  otherTrigger.getBoundingClientRect = () => ({ left: 400, right: 440, top: 200, bottom: 232 });
  api.openTrackMenu({ song: { id: 'ext-9', title: 'Outside Hit', isExternal: true }, trigger: otherTrigger });
  assert.equal(bottomTrigger.getAttribute('aria-expanded'), 'false');
  assert.equal(otherTrigger.getAttribute('aria-expanded'), 'true');

  api.openTrackMenu({ song: { id: 'ext-9', title: 'Outside Hit', isExternal: true }, trigger: bottomTrigger });
  assert.equal(otherTrigger.getAttribute('aria-expanded'), 'false');
  assert.equal(bottomTrigger.getAttribute('aria-expanded'), 'true');

  api.closeTrackMenu({ restoreFocus: true });
  assert.equal(trackMenu.hidden, true);
  assert.equal(bottomTrigger.getAttribute('aria-expanded'), 'false');
  assert.equal(bottomTrigger.focusedCount, 1);

  api.openModal('Test Modal', '<p>Hi</p>');
  const fireKey = key => doc.emit('keydown', { key, target: { tagName: 'BUTTON' }, preventDefault() {} });
  for (const k of ['k', 'f', 'q', 'm', 's', 'r', 'n', 'p', 'l', 'i', '/', 'ArrowLeft', 'ArrowRight']) {
    fireKey(k);
  }
  assert.equal(shortcutHits, 0);

  queueBackdrop.hidden = false;
  immView.hidden = false;
  modalBackdrop.hidden = false;
  api.openTrackMenu({ song: { id: 'ext-9', title: 'Outside Hit', isExternal: true }, trigger: bottomTrigger });
  assert.equal(trackMenu.hidden, false);
  fireKey('Escape');
  assert.equal(trackMenu.hidden, true);
  assert.equal(modalBackdrop.hidden, false);
  fireKey('Escape');
  assert.equal(modalBackdrop.hidden, true);
  assert.equal(immView.hidden, false);
  fireKey('Escape');
  assert.equal(immView.hidden, true);
  assert.equal(immClosed, 1);
  assert.equal(queueBackdrop.hidden, false);
  fireKey('Escape');
  assert.equal(queueBackdrop.hidden, true);
  assert.equal(queueClosed, 1);

  api.signOutUser();
  assert.equal(ui.supportsSongFix, false);
  assert.equal(ui.supportsStreamVersions, false);
  assert.equal(ui.supportsManage, false);
});

test('T-W1e: Fix modal session/poll teardown, non-interruption on track change, canOpenManage gating, Family flow, outside streams, and cover alias bust', async () => {
  const helpersBlock = sliceBlock(appSrc, '  function esc(value)', '  function greetingForHour(');
  const pureFixBlock = sliceBlock(appSrc, '  const SONG_FIX_POLL_MS = 1200;', '  const MAX_ACQ_ENTRIES = 500;');
  const modalBlock = sliceBlock(appSrc, '    function openModal(', '    function syncHistoryButtons()');
  const fixUiBlock = sliceBlock(appSrc, '    let trackMenuState = null;', '    function openSettingsModal(');

  const makeEl = (id = '') => {
    const classes = new Set();
    const el = {
      id,
      innerHTML: '',
      textContent: '',
      hidden: true,
      dataset: {},
      style: {},
      onclick: null,
      classList: {
        add(...cs) { for (const c of cs) classes.add(c); },
        remove(...cs) { for (const c of cs) classes.delete(c); },
        contains(c) { return classes.has(c); },
        toggle(c, on) { if (on) classes.add(c); else classes.delete(c); },
      },
      setAttribute() {},
      contains() { return false; },
      querySelector() { return null; },
      querySelectorAll() { return []; },
      focus() {},
    };
    return el;
  };

  const modalBackdrop = makeEl('modal-backdrop');
  const modalCard = makeEl('modal-card');
  const modalTitle = makeEl('modal-title');
  const modalBody = makeEl('modal-body');
  const dockArt = makeEl('dock-art');
  const immArt = makeEl('imm-art');
  const els = new Map([
    ['modal-backdrop', modalBackdrop],
    ['modal-card', modalCard],
    ['modal-title', modalTitle],
    ['modal-body', modalBody],
    ['dock-art', dockArt],
    ['imm-art', immArt],
  ]);

  let timerSeq = 0;
  const pendingTimers = new Map();
  const streamRevs = new Map();
  const coverRevs = new Map();
  const stagedClears = [];
  const metaPatches = [];
  const reloads = [];
  const toasts = [];
  const lightCalls = [];
  const fixPosts = [];
  const streamVersionPosts = [];
  let currentPlaying = { id: 's1', title: 'Wick Man', artist: 'Drake', album: 'FATD', coverArt: 'mf-s1', albumId: 'a1' };
  let optionsAnswer = null;
  let statusQueue = [];
  let fixStartAnswer = { fixId: 'fx-99', id: 's1', state: 'searching', stageText: 'Looking for a better copy...' };
  const ui = {
    supportsSongFix: true,
    supportsStreamVersions: true,
    supportsManage: false,
    supportsLyricsChoice: true,
    lastModalTrigger: null,
    modalOnClose: null,
    modalSessionId: 0,
    modalCardClass: '',
    lastArtId: 'mf-s1',
    stageTracks: new Map(),
    detailSongs: [],
  };

  const ctx = {
    window: { innerWidth: 1280, innerHeight: 800 },
    navigator: { onLine: true },
    doc: { activeElement: null, body: { classList: { toggle() {} } } },
    ui,
    manage: null,
    wash: null,
    isExternalItem: App.isExternalItem,
    isExternalLive: item => App.isExternalItem(item),
    formatCodecBadge: App.formatCodecBadge,
    buildArtHtml: url => `<img src="${url}" />`,
    DEFAULT_ART_FALLBACK: '',
    applyNowPlayingLight: (_doc, url) => lightCalls.push(url),
    clearViewCache() {},
    $: id => els.get(id) || null,
    isOverlayActive: el => Boolean(el && !el.hidden),
    openOverlay: el => { el.hidden = false; },
    closeOverlay: (el, _ms, cb) => { el.hidden = true; if (typeof cb === 'function') cb(); },
    syncOverlayScrollLock() {},
    getFocusable: () => [],
    toast: (msg, kind, opts) => toasts.push({ msg, kind, opts }),
    engine: {
      getSnapshot: () => ({ track: currentPlaying }),
      clearStagedIfSong: id => { stagedClears.push(id); return true; },
      updateTrackMetadata: (id, patch) => { metaPatches.push({ id, patch }); return true; },
      reloadCurrent: opts => { reloads.push(opts); return true; },
    },
    client: {
      setStreamRevision: (id, rev) => streamRevs.set(String(id), String(rev)),
      setCoverRevision: (ids, rev) => { for (const k of Array.isArray(ids) ? ids : [ids]) coverRevs.set(String(k), String(rev)); },
      coverArtUrl: (id, size) => `/rest/getCoverArt?id=${id}&size=${size}${coverRevs.has(String(id)) ? `&_cb=${coverRevs.get(String(id))}` : ''}`,
      getSong: async id => ({ id, title: 'Wick Man (Vocal)', suffix: 'flac', bitRate: 980 }),
      getSongFixOptions: async () => optionsAnswer,
      fixSong: async params => { fixPosts.push(params); return fixStartAnswer; },
      getSongFixStatus: async () => {
        const next = statusQueue.shift();
        if (next instanceof Error) throw next;
        return next;
      },
      getStreamVersions: async () => ({
        id: 'ext-7',
        playing: { videoId: 'v-old', title: 'Bad Upload', channel: 'Ch1', duration: 200, picked: 'person' },
        version: [
          { videoId: 'v-good', title: 'Official Audio', channel: 'Artist', duration: 202 },
        ],
      }),
      setStreamVersion: async params => {
        streamVersionPosts.push(params);
        return {
          id: params.id,
          playing: { videoId: params.choice, title: 'Official Audio', channel: 'Artist', duration: 202, picked: 'person' },
          ids: [params.id],
          version: [],
        };
      },
      libraryAction: async params => ({ id: params.id, action: params.action, state: 'applied', detail: 'Cover updated.' }),
      getLyricsCandidates: async id => ({
        id,
        choice: 'auto',
        candidate: [
          { id: 'lrc:word', title: 'Wick Man (Word)', kind: 'word' },
          { id: 'lrc:line', title: 'Wick Man (Line)', kind: 'line' },
          { id: 'lrc:plain', title: 'Wick Man (Plain)', kind: 'plain' },
          { id: 'lrc:inst', title: 'Wick Man (Inst)', kind: 'instrumental' },
          { id: 'lrc:legacy', title: 'Wick Man (Legacy)', kind: 'synced' },
        ],
      }),
      setLyricsChoice: async () => ({ id: 'ext-7', choice: 'lrc:42' }),
    },
    setTimeout: (fn, ms) => {
      timerSeq += 1;
      pendingTimers.set(timerSeq, { fn, ms });
      return timerSeq;
    },
    clearTimeout: id => { pendingTimers.delete(id); },
  };
  vm.createContext(ctx);
  vm.runInContext(
    `${helpersBlock}\n${pureFixBlock}\n${modalBlock}\n${fixUiBlock}\nthis.api = { openModal, closeModal, openSongDetailsModal, openSongFixModal, applyCoverArtFix };`,
    ctx,
  );
  const { api } = ctx;
  const flush = () => new Promise(r => setImmediate(r));

  const clickBody = (attrName, attrVal = '1') => {
    const node = { dataset: {} };
    const camel = attrName.replace(/^data-/, '').replace(/-([a-z])/g, (_, ch) => ch.toUpperCase());
    node.dataset[camel] = attrVal;
    const ev = {
      target: {
        closest: sel => (sel === `[${attrName}]` ? node : null),
      },
    };
    modalBody.onclick(ev);
  };

  api.openSongDetailsModal(currentPlaying);
  assert.match(modalBody.innerHTML, /Wick Man/);
  assert.match(modalBody.innerHTML, /Fix this song/);

  optionsAnswer = {
    id: 's1',
    origin: 'library',
    canReplace: true,
    canRequestFix: false,
    canEditMetadata: true,
    canPickManually: true,
    canOpenManage: true,
    putBack: { available: true, summary: 'FLAC replaced MP3 earlier today' },
    metadataPaths: { canChooseLyrics: true, canLookupTags: true, canSwapCover: true, canOpenManage: true },
  };
  api.openSongFixModal(currentPlaying);
  await flush();
  assert.equal(modalCard.classList.contains('modal-fix'), true);
  assert.match(modalBody.innerHTML, /Put back previous copy/);
  assert.match(modalBody.innerHTML, /Instrumental or no vocals/);
  assert.match(modalBody.innerHTML, /Wrong version/);
  assert.match(modalBody.innerHTML, /Glitchy, cut off, or low quality/);
  assert.match(modalBody.innerHTML, /Wrong tags, cover art, or lyrics/);

  clickBody('data-fix-issue', 'metadata');
  assert.doesNotMatch(modalBody.innerHTML, /Open in Manage/);
  ui.supportsManage = true;
  clickBody('data-fix-issue', 'metadata');
  assert.match(modalBody.innerHTML, /Open in Manage/);

  clickBody('data-fix-meta', 'cover');
  await flush();
  for (const key of ['s1', 'mf-s1', 'a1', 'al-a1']) {
    assert.ok(coverRevs.has(key), `expected cover revision for alias ${key}`);
  }
  assert.match(dockArt.dataset.artUrl, /_cb=/);
  assert.match(immArt.dataset.artUrl, /_cb=/);
  assert.equal(lightCalls.length, 1);
  assert.match(lightCalls[0], /_cb=/);

  clickBody('data-fix-issue', 'wrongVersion');
  assert.match(modalBody.innerHTML, /Clean instead of explicit/);
  clickBody('data-fix-mismatch', 'clean');
  statusQueue = [
    new Error('network down'),
    { fixId: 'fx-99', id: 's1', state: 'done', reloadMode: 'keepPosition', revision: 55, putBackAvailable: true },
  ];
  clickBody('data-fix-submit');
  await flush();
  assert.equal(fixPosts[0].action, 'replace');
  assert.equal(fixPosts[0].issue, 'wrongVersion');
  assert.equal(fixPosts[0].mismatch, 'clean');
  assert.equal(pendingTimers.size, 1);
  const firstTimer = [...pendingTimers.values()][0];
  assert.equal(firstTimer.ms, 1200);
  pendingTimers.clear();
  await firstTimer.fn();
  await flush();
  assert.match(modalBody.innerHTML, /Lost connection to server\. Checking again\.\.\./);
  assert.equal(pendingTimers.size, 1);

  const secondTimer = [...pendingTimers.values()][0];
  pendingTimers.clear();
  await secondTimer.fn();
  await flush();
  assert.equal(streamRevs.get('s1'), '55');
  assert.ok(stagedClears.includes('s1'));
  assert.equal(metaPatches[0].id, 's1');
  assert.equal(reloads.length, 1);
  assert.equal(reloads[0].preservePosition, true);
  assert.equal(toasts[toasts.length - 1].opts.actionLabel, 'Undo');

  currentPlaying = { id: 's2', title: 'Other Track' };
  statusQueue = [
    { fixId: 'fx-99', id: 's1', state: 'done', reloadMode: 'restart', revision: 56, putBackAvailable: true },
  ];
  api.openSongFixModal({ id: 's1', title: 'Wick Man' });
  await flush();
  clickBody('data-fix-issue', 'instrumental');
  clickBody('data-fix-submit');
  await flush();
  const trackSwitchTimer = [...pendingTimers.values()][0];
  pendingTimers.clear();
  await trackSwitchTimer.fn();
  await flush();
  assert.equal(streamRevs.get('s1'), '56');
  assert.equal(reloads.length, 1);

  statusQueue = [{ fixId: 'fx-99', id: 's1', state: 'checking' }];
  api.openSongFixModal({ id: 's1', title: 'Wick Man' });
  await flush();
  clickBody('data-fix-issue', 'instrumental');
  clickBody('data-fix-submit');
  await flush();
  assert.equal(pendingTimers.size, 1);
  api.closeModal();
  assert.equal(pendingTimers.size, 0);

  statusQueue = [{ fixId: 'fx-99', id: 's1', state: 'checking' }];
  const opened = api.openSongFixModal({ id: 's1', title: 'Wick Man' });
  await flush();
  clickBody('data-fix-issue', 'instrumental');
  clickBody('data-fix-submit');
  await flush();
  assert.equal(pendingTimers.size, 1);
  const replacedSid = api.openModal('Replacement Dialog', '<p>Replaced</p>');
  assert.ok(replacedSid > opened.sessionId);
  assert.equal(pendingTimers.size, 0);
  assert.equal(opened.state.closed, true);

  optionsAnswer = { id: 's1', origin: 'library', canReplace: false, canRequestFix: true, canOpenManage: false };
  fixStartAnswer = { id: 's1', state: 'notFound', detail: 'Track was removed from the library.' };
  const reqToastsBefore = toasts.length;
  api.openSongFixModal({ id: 's1', title: 'Wick Man' });
  await flush();
  assert.match(modalBody.innerHTML, /Send fix request/);
  clickBody('data-fix-issue', 'instrumental');
  clickBody('data-fix-request-submit');
  await flush();
  assert.equal(toasts.length, reqToastsBefore);
  assert.match(modalBody.innerHTML, /data-fix-error-banner="1"/);
  assert.match(modalBody.innerHTML, /Track was removed from the library\./);
  assert.doesNotMatch(modalBody.innerHTML, /Fix request sent/);

  fixStartAnswer = { fixId: 'req-1', id: 's1', state: 'requested' };
  clickBody('data-fix-request-submit');
  await flush();
  assert.equal(fixPosts[fixPosts.length - 1].action, 'requestFix');
  assert.match(modalBody.innerHTML, /Fix request sent/);
  assert.equal(toasts.length, reqToastsBefore + 1);

  optionsAnswer = { id: 's1', origin: 'library', canReplace: false, canRequestFix: false, roleReason: 'Library actions are turned off.' };
  api.openSongFixModal({ id: 's1', title: 'Wick Man' });
  await flush();
  assert.match(modalBody.innerHTML, /Library actions are turned off\./);

  optionsAnswer = { id: 'ext-7', origin: 'stream', canReplace: false, canRequestFix: false, canPickStreamVersion: true };
  currentPlaying = { id: 's2', title: 'Different Song' };
  api.openSongFixModal({ id: 'ext-7', title: 'Outside Hit', isExternal: true });
  await flush();
  assert.match(modalBody.innerHTML, /Bad Upload/);
  assert.match(modalBody.innerHTML, /Official Audio/);
  assert.match(modalBody.innerHTML, /Wrong lyrics\?/);
  const firstStreamRow = modalBody.innerHTML.match(/<button[^>]*data-fix-stream-video="([^"]+)"[^>]*>[\s\S]*?<\/button>/);
  assert.ok(firstStreamRow, 'expected first stream version row');
  assert.equal(firstStreamRow[1], 'v-old');
  assert.match(firstStreamRow[0], /class="fix-version-row is-selected"/);
  assert.match(firstStreamRow[0], /Playing now/);
  assert.match(firstStreamRow[0], /#pi-check/);
  assert.ok(modalBody.innerHTML.indexOf('data-fix-stream-video="v-old"') < modalBody.innerHTML.indexOf('data-fix-stream-video="v-good"'));
  clickBody('data-fix-stream-video', 'v-good');
  await flush();
  assert.equal(streamVersionPosts[0].choice, 'v-good');
  assert.ok(streamRevs.has('ext-7'));
  assert.equal(reloads.length, 1);
  const soleActiveRow = modalBody.innerHTML.match(/<button[^>]*data-fix-stream-video="([^"]+)"[^>]*>[\s\S]*?<\/button>/);
  assert.ok(soleActiveRow, 'expected active row to remain rendered when sv.version is empty');
  assert.equal(soleActiveRow[1], 'v-good');
  assert.match(soleActiveRow[0], /class="fix-version-row is-selected"/);
  assert.match(soleActiveRow[0], /Playing now/);

  currentPlaying = { id: 'ext-7', title: 'Outside Hit', isExternal: true };
  clickBody('data-fix-stream-reset');
  await flush();
  assert.equal(streamVersionPosts[1].choice, 'auto');
  assert.equal(reloads.length, 2);

  clickBody('data-fix-meta', 'lyrics');
  await flush();
  const extractLyricsRow = cid => {
    const m = modalBody.innerHTML.match(new RegExp(`<button[^>]*data-fix-lyrics-choice="${cid}"[^>]*>[\\s\\S]*?<\\/button>`));
    assert.ok(m, `expected lyrics row for ${cid}`);
    return m[0];
  };
  assert.match(extractLyricsRow('lrc:word'), /<span class="fix-version-tag">Word-synced<\/span>/);
  assert.match(extractLyricsRow('lrc:line'), /<span class="fix-version-tag">Synced<\/span>/);
  assert.match(extractLyricsRow('lrc:plain'), /<span class="fix-version-tag">Plain<\/span>/);
  assert.match(extractLyricsRow('lrc:inst'), /<span class="fix-version-tag">Instrumental<\/span>/);
  assert.match(extractLyricsRow('lrc:legacy'), /<span class="fix-version-tag">Synced<\/span>/);
});

test('T-W1f: submitManualPick state matrix, metadata cover/lookup/retag/undo flows, and putBack/replace error guards', async () => {
  const helpersBlock = sliceBlock(appSrc, '  function esc(value)', '  function greetingForHour(');
  const pureFixBlock = sliceBlock(appSrc, '  const SONG_FIX_POLL_MS = 1200;', '  const MAX_ACQ_ENTRIES = 500;');
  const modalBlock = sliceBlock(appSrc, '    function openModal(', '    function syncHistoryButtons()');
  const fixUiBlock = sliceBlock(appSrc, '    let trackMenuState = null;', '    function openSettingsModal(');

  const makeEl = (id = '') => {
    const classes = new Set();
    return {
      id,
      innerHTML: '',
      textContent: '',
      hidden: true,
      dataset: {},
      style: {},
      onclick: null,
      classList: {
        add(...cs) { for (const c of cs) classes.add(c); },
        remove(...cs) { for (const c of cs) classes.delete(c); },
        contains(c) { return classes.has(c); },
        toggle(c, on) { if (on) classes.add(c); else classes.delete(c); },
      },
      setAttribute() {},
      contains() { return false; },
      querySelector() { return null; },
      querySelectorAll() { return []; },
      focus() {},
    };
  };

  const modalBackdrop = makeEl('modal-backdrop');
  const modalCard = makeEl('modal-card');
  const modalTitle = makeEl('modal-title');
  const modalBody = makeEl('modal-body');
  const dockArt = makeEl('dock-art');
  const immArt = makeEl('imm-art');
  const els = new Map([
    ['modal-backdrop', modalBackdrop],
    ['modal-card', modalCard],
    ['modal-title', modalTitle],
    ['modal-body', modalBody],
    ['dock-art', dockArt],
    ['imm-art', immArt],
  ]);

  let timerSeq = 0;
  const pendingTimers = new Map();
  const streamRevs = new Map();
  const coverRevs = new Map();
  const metaPatches = [];
  const reloads = [];
  const toasts = [];
  const chromeRenders = [];
  const libraryCalls = [];
  const pickCalls = [];
  const statusQueries = [];
  let resumeAcqCount = 0;
  let currentPlaying = { id: 's1', title: 'Old Title', artist: 'Drake', album: 'FATD', coverArt: 'mf-s1', albumId: 'a1' };
  let pickAnswer = null;
  let statusQueue = [];
  let fixSongAnswer = null;
  let libraryActionHandler = async () => null;

  const ui = {
    supportsSongFix: true,
    supportsStreamVersions: true,
    supportsManage: false,
    supportsLyricsChoice: true,
    lastModalTrigger: null,
    modalOnClose: null,
    modalSessionId: 0,
    modalCardClass: '',
    lastArtId: 'mf-s1',
    stageTracks: new Map([['s1', { ...currentPlaying }]]),
    detailSongs: [{ ...currentPlaying }],
  };

  const ctx = {
    window: { innerWidth: 1280, innerHeight: 800 },
    navigator: { onLine: true },
    doc: { activeElement: null, body: { classList: { toggle() {} } } },
    ui,
    manage: null,
    wash: null,
    isExternalItem: App.isExternalItem,
    isExternalLive: item => App.isExternalItem(item),
    formatCodecBadge: App.formatCodecBadge,
    buildArtHtml: url => `<img src="${url}" />`,
    DEFAULT_ART_FALLBACK: '',
    applyNowPlayingLight() {},
    clearViewCache() {},
    renderPlayerChrome: snap => { chromeRenders.push(snap); },
    resumeAcquisitions: () => { resumeAcqCount += 1; },
    $: id => els.get(id) || null,
    isOverlayActive: el => Boolean(el && !el.hidden),
    openOverlay: el => { el.hidden = false; },
    closeOverlay: (el, _ms, cb) => { el.hidden = true; if (typeof cb === 'function') cb(); },
    syncOverlayScrollLock() {},
    getFocusable: () => [],
    toast: (msg, kind, opts) => toasts.push({ msg, kind, opts }),
    engine: {
      getSnapshot: () => ({ track: currentPlaying }),
      clearStagedIfSong: () => true,
      updateTrackMetadata: (id, patch) => {
        metaPatches.push({ id, patch });
        if (String(currentPlaying.id) === String(id)) Object.assign(currentPlaying, patch);
        return true;
      },
      reloadCurrent: opts => { reloads.push(opts); return true; },
    },
    client: {
      setStreamRevision: (id, rev) => streamRevs.set(String(id), String(rev)),
      setCoverRevision: (ids, rev) => { for (const k of Array.isArray(ids) ? ids : [ids]) coverRevs.set(String(k), String(rev)); },
      coverArtUrl: (id, size) => `/rest/getCoverArt?id=${id}&size=${size}`,
      getSong: async id => ({ id, title: 'Wick Man', artist: 'Drake', album: 'For All The Dogs' }),
      getSongFixOptions: async () => ({
        id: 's1',
        origin: 'library',
        canReplace: true,
        canRequestFix: false,
        canEditMetadata: true,
        canPickManually: true,
        canOpenManage: false,
        putBack: { available: true, summary: 'FLAC replaced MP3' },
        metadataPaths: { canChooseLyrics: true, canLookupTags: true, canSwapCover: true, canOpenManage: false },
      }),
      fixSong: async () => fixSongAnswer,
      getSongFixStatus: async query => {
        statusQueries.push(query);
        return statusQueue.shift() || null;
      },
      findSongs: async () => ({
        id: 'srch-1',
        state: 'done',
        candidate: [{ id: 'copy-a', title: 'Wick Man FLAC', format: 'flac', length: 181 }],
      }),
      getFoundSongs: async () => ({
        id: 'srch-1',
        state: 'done',
        candidate: [{ id: 'copy-a', title: 'Wick Man FLAC', format: 'flac', length: 181 }],
      }),
      pickFoundSong: async params => {
        pickCalls.push(params);
        return pickAnswer;
      },
      libraryAction: async params => {
        libraryCalls.push(params);
        return libraryActionHandler(params);
      },
    },
    setTimeout: (fn, ms) => {
      timerSeq += 1;
      pendingTimers.set(timerSeq, { fn, ms });
      return timerSeq;
    },
    clearTimeout: id => { pendingTimers.delete(id); },
  };
  vm.createContext(ctx);
  vm.runInContext(
    `${helpersBlock}\n${pureFixBlock}\n${modalBlock}\n${fixUiBlock}\nthis.api = { openModal, closeModal, openSongFixModal, triggerPutBackFromToast };`,
    ctx,
  );
  const { api } = ctx;
  const flush = () => new Promise(r => setImmediate(r));
  const clickBody = (attrName, attrVal = '1', extraDataset = {}) => {
    const node = { dataset: { ...extraDataset } };
    const camel = attrName.replace(/^data-/, '').replace(/-([a-z])/g, (_, ch) => ch.toUpperCase());
    node.dataset[camel] = attrVal;
    modalBody.onclick({ target: { closest: sel => (sel === `[${attrName}]` ? node : null) } });
  };

  api.openSongFixModal(currentPlaying);
  await flush();
  clickBody('data-fix-issue', 'instrumental');
  fixSongAnswer = { searchId: 'srch-1' };
  clickBody('data-fix-manual');
  await flush();
  assert.match(modalBody.innerHTML, /Wick Man FLAC/);

  for (const badState of ['skipped', 'failed', 'error', 'notFound', 'cancelled']) {
    const toastCountBefore = toasts.length;
    pickAnswer = { state: badState, detail: `Pick ${badState} reason.` };
    clickBody('data-fix-manual-pick', '0', { fixManualCopy: 'copy-a' });
    await flush();
    assert.equal(toasts.length, toastCountBefore, `state ${badState} must not toast`);
    assert.match(modalBody.innerHTML, new RegExp(`Pick ${badState} reason\\.`));
    assert.doesNotMatch(modalBody.innerHTML, /Song updated/);
    assert.doesNotMatch(modalBody.innerHTML, /data-fix-outcome="done"/);
  }

  pickAnswer = { state: 'ready', detail: 'Higher quality copy fits your library.' };
  clickBody('data-fix-manual-pick', '0', { fixManualCopy: 'copy-a' });
  await flush();
  assert.match(modalBody.innerHTML, /Higher quality copy fits your library\./);
  assert.match(modalBody.innerHTML, /<button[^>]*data-fix-manual-confirm="1"[^>]*>Replace copy<\/button>/);
  assert.doesNotMatch(modalBody.innerHTML, /Replace anyway/);
  assert.doesNotMatch(modalBody.innerHTML, /fix-banner is-error/);

  pickAnswer = { state: 'queued', detail: 'Queued ready replacement.', key: 'soulseek:copy-ready' };
  statusQueue = [{ id: 's1', state: 'done', revision: 76, reloadMode: 'restart', putBackAvailable: true }];
  clickBody('data-fix-manual-confirm');
  await flush();
  assert.equal(pickCalls[pickCalls.length - 1].anyway, true);
  assert.match(modalBody.innerHTML, /data-fix-progress="1"/);
  assert.match(modalBody.innerHTML, /Queued ready replacement\./);
  const readyPoll = [...pendingTimers.values()][0];
  pendingTimers.clear();
  await readyPoll.fn();
  await flush();
  assert.match(modalBody.innerHTML, /data-fix-outcome="done"/);
  assert.equal(streamRevs.get('s1'), '76');
  assert.equal(reloads.length, 1);

  api.openSongFixModal(currentPlaying);
  await flush();
  clickBody('data-fix-issue', 'instrumental');
  fixSongAnswer = { searchId: 'srch-1' };
  clickBody('data-fix-manual');
  await flush();

  pickAnswer = { state: 'confirm', detail: 'Same quality copy. Replace anyway?' };
  clickBody('data-fix-manual-pick', '0', { fixManualCopy: 'copy-a' });
  await flush();
  assert.match(modalBody.innerHTML, /Same quality copy\. Replace anyway\?/);
  assert.match(modalBody.innerHTML, /<button[^>]*data-fix-manual-confirm="1"[^>]*>Replace anyway<\/button>/);

  pickAnswer = { state: 'queued', detail: 'Queued on Soulseek.', key: 'soulseek:copy-a' };
  statusQueue = [{ id: 's1', state: 'done', revision: 77, reloadMode: 'restart', putBackAvailable: true }];
  clickBody('data-fix-manual-confirm');
  await flush();
  assert.equal(pickCalls[pickCalls.length - 1].anyway, true);
  assert.match(modalBody.innerHTML, /data-fix-progress="1"/);
  assert.match(modalBody.innerHTML, /Queued on Soulseek\./);
  assert.doesNotMatch(modalBody.innerHTML, /Song updated/);
  assert.equal(resumeAcqCount, 2);
  assert.equal(pendingTimers.size, 1);
  const queuedPoll = [...pendingTimers.values()][0];
  pendingTimers.clear();
  await queuedPoll.fn();
  await flush();
  assert.equal(statusQueries[1].id, 's1');
  assert.equal(statusQueries[1].fixId, undefined);
  assert.match(modalBody.innerHTML, /data-fix-outcome="done"/);
  assert.equal(streamRevs.get('s1'), '77');
  assert.equal(reloads.length, 2);

  api.openSongFixModal(currentPlaying);
  await flush();
  clickBody('data-fix-issue', 'instrumental');
  fixSongAnswer = { searchId: 'srch-1' };
  clickBody('data-fix-manual');
  await flush();
  pickAnswer = { state: 'done', detail: 'Replaced right away.', revision: 78, reloadMode: 'keepPosition', putBackAvailable: true };
  clickBody('data-fix-manual-pick', '0', { fixManualCopy: 'copy-a' });
  await flush();
  assert.match(modalBody.innerHTML, /data-fix-outcome="done"/);
  assert.equal(streamRevs.get('s1'), '78');
  assert.equal(reloads.length, 3);

  api.openSongFixModal(currentPlaying);
  await flush();
  clickBody('data-fix-issue', 'metadata');

  libraryActionHandler = async () => ({ id: 's1', action: 'cover-swap', state: 'skipped', detail: 'No alternate cover available.' });
  const coverToastBefore = toasts.length;
  coverRevs.clear();
  clickBody('data-fix-meta', 'cover');
  await flush();
  assert.equal(coverRevs.size, 0);
  assert.equal(toasts.length, coverToastBefore);
  assert.match(modalBody.innerHTML, /data-fix-error-banner="1"/);
  assert.match(modalBody.innerHTML, /No alternate cover available\./);

  libraryActionHandler = async () => ({ id: 's1', action: 'cover-swap', state: 'queued', detail: 'Queued cover download.' });
  clickBody('data-fix-meta', 'cover');
  await flush();
  assert.equal(coverRevs.size, 0);
  assert.equal(toasts.length, coverToastBefore);
  assert.match(modalBody.innerHTML, /class="fix-banner" data-fix-meta-notice="1"/);
  assert.match(modalBody.innerHTML, /Queued cover download\./);

  libraryActionHandler = async () => ({ id: 's1', action: 'cover-swap', state: 'rehearsed', detail: 'Cover swap checked without writing.' });
  clickBody('data-fix-meta', 'cover');
  await flush();
  assert.equal(coverRevs.size, 0);
  assert.equal(toasts.length, coverToastBefore);
  assert.match(modalBody.innerHTML, /class="fix-banner" data-fix-meta-notice="1"/);
  assert.match(modalBody.innerHTML, /Cover swap checked without writing\./);
  assert.doesNotMatch(modalBody.innerHTML, /data-fix-error-banner="1"/);

  libraryActionHandler = async () => ({ id: 's1', action: 'cover-swap', state: 'applied', detail: 'Cover replaced.' });
  clickBody('data-fix-meta', 'cover');
  await flush();
  assert.ok(coverRevs.has('s1'));
  assert.match(modalBody.innerHTML, /class="fix-banner is-ok" data-fix-meta-notice="1"/);
  assert.equal(toasts[toasts.length - 1].msg, 'Cover art updated.');

  libraryActionHandler = async () => ({ id: 's1', action: 'lookup', state: 'rehearsed', detail: 'Lookup checked without writing.' });
  clickBody('data-fix-meta', 'lookup');
  await flush();
  assert.match(modalBody.innerHTML, /class="fix-banner" data-fix-meta-notice="1"/);
  assert.match(modalBody.innerHTML, /Lookup checked without writing\./);
  assert.doesNotMatch(modalBody.innerHTML, /data-fix-error-banner="1"/);

  libraryActionHandler = async () => ({ id: 's1', action: 'lookup', state: 'unresolved', detail: 'File not found on disk.' });
  clickBody('data-fix-meta', 'lookup');
  await flush();
  assert.match(modalBody.innerHTML, /data-fix-error-banner="1"/);
  assert.match(modalBody.innerHTML, /File not found on disk\./);
  assert.doesNotMatch(modalBody.innerHTML, /data-fix-tag-suggestions/);

  libraryActionHandler = async () => ({
    id: 's1',
    action: 'lookup',
    state: 'found',
    current: { title: 'Old Title', artist: 'Drake', album: 'FATD', year: '2023' },
    suggested: { title: 'Old Title', artist: 'Drake', album: 'FATD', year: '2023' },
  });
  clickBody('data-fix-meta', 'lookup');
  await flush();
  assert.match(modalBody.innerHTML, /No tag changes suggested\./);
  assert.doesNotMatch(modalBody.innerHTML, /data-fix-tag-suggestions/);

  libraryActionHandler = async params => {
    if (params.action === 'lookup') {
      return {
        id: 's1',
        action: 'lookup',
        state: 'found',
        source: 'MusicBrainz',
        current: { title: 'Old Title', artist: 'Drake', album: 'FATD', albumArtist: 'Drake', year: null, track: '1', disc: '1', genre: '' },
        suggested: { title: 'Wick Man', artist: 'Drake', album: 'For All The Dogs', albumArtist: 'Drake', year: '2023', track: '2', disc: '1', genre: 'Hip-Hop' },
      };
    }
    if (params.action === 'retag') {
      return {
        id: 's1',
        action: 'retag',
        state: 'applied',
        detail: 'Tags saved.',
        before: { title: 'Old Title', album: 'FATD', year: null, track: '1', genre: '' },
        after: { title: 'Wick Man', album: 'For All The Dogs', year: '2023', track: '2', genre: 'Hip-Hop' },
      };
    }
    if (params.action === 'undo') {
      return {
        id: 's1',
        action: 'undo',
        state: 'applied',
        detail: 'Tags restored.',
        after: { title: 'Old Title', album: 'FATD', year: null, track: '1', genre: '' },
      };
    }
    return null;
  };
  clickBody('data-fix-meta', 'lookup');
  await flush();
  assert.match(modalBody.innerHTML, /data-fix-tag-suggestions="1"/);
  assert.match(modalBody.innerHTML, /data-fix-tag-field="title"/);
  assert.match(modalBody.innerHTML, /data-fix-tag-field="album"/);
  assert.match(modalBody.innerHTML, /data-fix-tag-field="year"/);
  assert.match(modalBody.innerHTML, /data-fix-tag-field="track"/);
  assert.match(modalBody.innerHTML, /data-fix-tag-field="genre"/);
  assert.doesNotMatch(modalBody.innerHTML, /data-fix-tag-field="artist"/);
  assert.doesNotMatch(modalBody.innerHTML, /data-fix-tag-field="disc"/);
  assert.match(modalBody.innerHTML, /Apply suggested tags/);

  const chromeBeforeRetag = chromeRenders.length;
  clickBody('data-fix-apply-tags');
  await flush();
  const retagReq = libraryCalls[libraryCalls.length - 1];
  assert.equal(retagReq.action, 'retag');
  assert.equal(retagReq.title, 'Wick Man');
  assert.equal(retagReq.album, 'For All The Dogs');
  assert.equal(retagReq.year, '2023');
  assert.equal(retagReq.track, '2');
  assert.equal(retagReq.genre, 'Hip-Hop');
  assert.equal(retagReq.artist, undefined);
  assert.equal(currentPlaying.title, 'Wick Man');
  assert.equal(currentPlaying.album, 'For All The Dogs');
  assert.equal(currentPlaying.year, 2023);
  assert.ok(metaPatches.some(p => p.id === 's1' && p.patch.title === 'Wick Man'));
  assert.ok(chromeRenders.length > chromeBeforeRetag);
  assert.match(modalBody.innerHTML, /<div class="fix-track-title">Wick Man<\/div>/);
  const retagToast = toasts[toasts.length - 1];
  assert.equal(retagToast.opts.actionLabel, 'Undo');

  await retagToast.opts.onAction();
  await flush();
  assert.equal(libraryCalls[libraryCalls.length - 1].action, 'undo');
  assert.equal(currentPlaying.title, 'Old Title');
  assert.equal(currentPlaying.album, 'FATD');
  assert.match(modalBody.innerHTML, /<div class="fix-track-title">Old Title<\/div>/);

  libraryActionHandler = async params => {
    if (params.action === 'lookup') {
      return {
        id: 's1',
        action: 'lookup',
        state: 'found',
        current: { title: 'Old Title' },
        suggested: { title: 'Checked Title' },
      };
    }
    if (params.action === 'retag') {
      return { id: 's1', action: 'retag', state: 'rehearsed', detail: 'Tag update checked without writing.' };
    }
    return null;
  };
  clickBody('data-fix-meta', 'lookup');
  await flush();
  const toastsBeforeRehearsedRetag = toasts.length;
  clickBody('data-fix-apply-tags');
  await flush();
  assert.equal(toasts.length, toastsBeforeRehearsedRetag);
  assert.match(modalBody.innerHTML, /class="fix-banner" data-fix-meta-notice="1"/);
  assert.match(modalBody.innerHTML, /Tag update checked without writing\./);
  assert.doesNotMatch(modalBody.innerHTML, /data-fix-error-banner="1"/);

  for (const badState of ['failed', 'error', 'notFound', 'cancelled', 'skipped']) {
    const reloadsBefore = reloads.length;
    const toastsBefore = toasts.length;
    fixSongAnswer = { id: 's1', state: badState, detail: `Put back ${badState}.` };
    clickBody('data-fix-put-back');
    await flush();
    assert.equal(reloads.length, reloadsBefore, `modal putBack ${badState} must not reload`);
    assert.equal(toasts.length, toastsBefore, `modal putBack ${badState} must not toast success`);
    assert.match(modalBody.innerHTML, /data-fix-error-banner="1"/);
    assert.match(modalBody.innerHTML, new RegExp(`Put back ${badState}\\.`));
    assert.doesNotMatch(modalBody.innerHTML, /data-fix-outcome="done"/);

    await api.triggerPutBackFromToast(currentPlaying);
    assert.equal(reloads.length, reloadsBefore, `toast putBack ${badState} must not reload`);
    assert.equal(toasts[toasts.length - 1].kind, 'error');
    assert.equal(toasts[toasts.length - 1].msg, `Put back ${badState}.`);
    assert.notEqual(toasts[toasts.length - 1].msg, 'Put back previous copy.');
  }

  const reloadsBeforeOkPutBack = reloads.length;
  fixSongAnswer = { id: 's1', state: 'done', revision: 81, reloadMode: 'restart', detail: 'Previous file restored.' };
  await api.triggerPutBackFromToast(currentPlaying);
  assert.equal(reloads.length, reloadsBeforeOkPutBack + 1);
  assert.equal(toasts[toasts.length - 1].msg, 'Put back previous copy.');

  fixSongAnswer = { id: 's1', state: 'skipped', detail: 'Replace disabled by policy.' };
  clickBody('data-fix-issue', 'instrumental');
  clickBody('data-fix-submit');
  await flush();
  assert.match(modalBody.innerHTML, /data-fix-outcome="failed"/);
  assert.match(modalBody.innerHTML, /Replace disabled by policy\./);
  assert.equal(pendingTimers.size, 0);
});

test('T-W1g: modal-fix class cleanup within 190ms, #imm-more radio visibility, #track-menu dismissals, and [data-track-menu] toggle', () => {
  const helpersBlock = sliceBlock(appSrc, '  function esc(value)', '  function greetingForHour(');
  const pureFixBlock = sliceBlock(appSrc, '  const SONG_FIX_POLL_MS = 1200;', '  const MAX_ACQ_ENTRIES = 500;');
  const modalBlock = sliceBlock(appSrc, '    function openModal(', '    function syncHistoryButtons()');
  const chromeBlock = sliceBlock(appSrc, '    function renderPlayerChrome(snap)', '    async function loadLyricsForTrack(');
  const fixUiBlock = sliceBlock(appSrc, '    let trackMenuState = null;', '    function openSettingsModal(');
  const radioPopBlock = sliceBlock(appSrc, '    function setRadioMixPopoverOpen(', '    $(');
  const resizeScrollBlock = sliceBlock(appSrc, "    window.addEventListener('resize', () => {", "    if (typeof MutationObserver === 'function' && $('main-stage')) {");
  const queueBlock = sliceBlock(appSrc, '    function toggleQueueDrawer(', "    $('dock-queue-btn')?.addEventListener");
  const immOpenBlock = sliceBlock(appSrc, '    function setImmersiveOpen(', '    const openNowPlaying = () => {');

  const makeEl = (id = '') => {
    const classes = new Set();
    const attrs = new Map();
    let focusedCount = 0;
    return {
      id,
      innerHTML: '',
      textContent: '',
      value: '',
      disabled: false,
      hidden: true,
      dataset: {},
      style: { setProperty() {} },
      offsetWidth: 256,
      offsetHeight: 240,
      onclick: null,
      classList: {
        add(...cs) { for (const c of cs) classes.add(c); },
        remove(...cs) { for (const c of cs) classes.delete(c); },
        contains(c) { return classes.has(c); },
        toggle(c, on) { if (on) classes.add(c); else classes.delete(c); },
      },
      setAttribute(k, v) { attrs.set(k, String(v)); },
      getAttribute(k) { return attrs.has(k) ? attrs.get(k) : null; },
      removeAttribute(k) { attrs.delete(k); },
      contains() { return false; },
      querySelector() { return null; },
      querySelectorAll() { return []; },
      getBoundingClientRect() { return { left: 100, right: 140, top: 80, bottom: 112 }; },
      focus() { focusedCount += 1; },
      get focusedCount() { return focusedCount; },
      addEventListener() {},
    };
  };

  const ids = [
    'modal-backdrop', 'modal-card', 'modal-title', 'modal-body',
    'track-menu', 'track-action-menu', 'radio-mix-popover', 'account-menu',
    'immersive-view', 'queue-drawer-backdrop', 'queue-drawer-list', 'imm-queue-panel',
    'ambient-art', 'dock-title', 'dock-sub', 'dock-art', 'dock-heart', 'dock-play',
    'imm-play', 'dock-shuffle', 'imm-shuffle', 'dock-repeat', 'imm-repeat',
    'dock-repeat-one', 'imm-repeat-one', 'dock-speed-pill', 'dock-volume', 'imm-volume',
    'dock-mute', 'dock-quality-label', 'dock-quality', 'imm-quality', 'dock-signal-dot',
    'dock-queue-count', 'imm-title', 'imm-artist', 'imm-codec-badge', 'imm-art',
    'imm-bg-art', 'imm-heart', 'imm-more', 'imm-rating', 'imm-close',
  ];
  const els = new Map(ids.map(id => [id, makeEl(id)]));
  const modalCard = els.get('modal-card');
  const modalBackdrop = els.get('modal-backdrop');
  const modalBody = els.get('modal-body');
  const trackMenu = els.get('track-menu');
  const immMore = els.get('imm-more');
  const winListeners = new Map();
  let pendingCloseCb = null;

  const ui = {
    supportsSongFix: true,
    supportsStreamVersions: true,
    supportsManage: false,
    supportsRadioDiscovery: false,
    userProfile: { shareRole: true },
    lastModalTrigger: null,
    modalOnClose: null,
    modalSessionId: 0,
    modalCardClass: '',
    lastArtId: '',
    lastAnnouncedTrackId: '',
    lastRowPlayingSig: '',
    lastRatingSig: '',
    lastQueueSig: '',
    lyricsSongId: '',
    activeLyricIdx: -1,
    lyrics: { synced: false, lines: [] },
    immTab: 'lyrics',
    immReturnFocus: null,
    queueTab: 'upnext',
    stageTracks: new Map(),
    detailSongs: [],
    supportsRadioDiscovery: true,
  };

  let currentSnap = {
    track: { id: 's1', title: 'Wick Man', artist: 'Drake', album: 'FATD' },
    activeRadio: null,
    radioSession: { id: 1, effectivePercent: 50 },
    playing: true,
    loading: false,
    shuffle: false,
    repeat: 'off',
    playbackRate: 1,
    muted: false,
    volume: 1,
    quality: { shortLabel: 'Original' },
    queue: [],
    history: [],
    index: 0,
  };

  const ctx = {
    window: {
      innerWidth: 1280,
      innerHeight: 800,
      scrollY: 0,
      localStorage: makeFixMemStorage(),
      requestAnimationFrame: fn => fn(),
      addEventListener(t, fn) {
        if (!winListeners.has(t)) winListeners.set(t, []);
        winListeners.get(t).push(fn);
      },
      emit(t, ev) { for (const fn of [...(winListeners.get(t) || [])]) fn(ev); },
    },
    doc: { title: '', activeElement: null, body: { classList: { toggle() {}, add() {}, remove() {} } } },
    ui,
    prefs: { getDevice: () => ({}) },
    manage: null,
    wash: null,
    liveChannel: null,
    faviconState: { lastUrl: null, seq: 0 },
    lastLiveSig: '',
    radioMixTriggerSource: '',
    radioMixTriggerEl: null,
    rmpKeyTimer: null,
    rmpKeyStepping: false,
    rmpDragging: false,
    trackMenuTriggerEl: null,
    trackMenuSongIdx: -1,
    isExternalItem: App.isExternalItem,
    isExternalLive: item => App.isExternalItem(item),
    formatCodecBadge: () => '',
    buildArtHtml: url => `<img src="${url}" />`,
    DEFAULT_ART_FALLBACK: '',
    announce() {},
    applyNowPlayingLight() {},
    clearNowPlayingLight() {},
    publishLiveState() {},
    updateDynamicFavicon() {},
    syncTrackHeartOrAdd() {},
    syncBufferingVisual() {},
    renderPlaybackTick() {},
    labelVolume() {},
    syncTrackRowIndicators() {},
    renderStarButtons: () => '',
    loadLyricsForTrack() {},
    renderLyricsPanel() {},
    syncQueueRadioBar() {},
    renderRadioMixPopoverContent() {},
    renderQueueList() {},
    getRadioMixTrigger: () => null,
    clampPopoverToViewport() {},
    syncResponsiveSidebarRail() {},
    syncNavThumb() {},
    syncImmTabThumb() {},
    syncQueueTabThumb() {},
    openSettingsModal() {},
    signOutUser() {},
    openMobileMoreModal() {},
    fitTitles() {},
    isItemContextMenuOpen: () => false,
    closeItemContextMenu() {},
    setAccountMenuOpen() {},
    toast() {},
    $: id => els.get(id) || null,
    isOverlayActive: el => Boolean(el && !el.hidden && !el.classList.contains('is-closing')),
    openOverlay: el => {
      if (el === modalBackdrop) pendingCloseCb = null;
      el.hidden = false;
      el.classList.remove('is-closing');
    },
    closeOverlay: (el, ms, cb) => {
      if (el === modalBackdrop && ms === 190) {
        el.classList.add('is-closing');
        pendingCloseCb = () => {
          el.hidden = true;
          el.classList.remove('is-closing');
          if (typeof cb === 'function') cb();
        };
        return;
      }
      el.hidden = true;
      el.classList.remove('is-closing');
      if (typeof cb === 'function') cb();
    },
    syncOverlayScrollLock() {},
    getFocusable: () => [],
    engine: { getSnapshot: () => currentSnap },
    client: { coverArtUrl: (id, size) => `/rest/getCoverArt?id=${id}&size=${size}` },
    setTimeout,
    clearTimeout,
  };
  vm.createContext(ctx);
  vm.runInContext(
    `${helpersBlock}\n${pureFixBlock}\n${modalBlock}\n${chromeBlock}\n${fixUiBlock}\n${radioPopBlock}\n${resizeScrollBlock}\n${queueBlock}\n${immOpenBlock}\nthis.api = { openModal, closeModal, renderPlayerChrome, openTrackMenu, closeTrackMenu, isTrackMenuOpen, setRadioMixPopoverOpen, toggleQueueDrawer, setImmersiveOpen, getTrackMenuState: () => trackMenuState };`,
    ctx,
  );
  const { api } = ctx;

  api.openModal('Fix this song', '<p>Fix body</p>', null, { cardClass: 'modal-fix' });
  assert.equal(modalCard.classList.contains('modal-fix'), true);
  assert.equal(modalCard.dataset.modalCardClass, 'modal-fix');
  api.closeModal();
  const staleCloseCb = pendingCloseCb;
  assert.equal(typeof staleCloseCb, 'function');
  api.openModal('Standard Dialog', '<p>Standard body</p>');
  assert.equal(modalCard.classList.contains('modal-fix'), false);
  assert.equal(modalCard.dataset.modalCardClass, '');
  assert.equal(modalBody.innerHTML, '<p>Standard body</p>');
  staleCloseCb();
  assert.equal(modalBody.innerHTML, '<p>Standard body</p>');

  api.renderPlayerChrome(currentSnap);
  assert.equal(immMore.hidden, false);
  const triggerBtn = makeEl('row-menu-btn');
  api.openTrackMenu({ song: currentSnap.track, trigger: triggerBtn });
  assert.equal(trackMenu.hidden, false);

  currentSnap = { ...currentSnap, track: null, activeRadio: { name: 'Jazz FM', streamUrl: 'https://radio.example/stream' } };
  api.renderPlayerChrome(currentSnap);
  assert.equal(immMore.hidden, true);
  assert.equal(trackMenu.hidden, false, 'a row\'s menu is not the player bar\'s to close');
  api.openTrackMenu({ song: { id: 's1', title: 'Wick Man' }, trigger: immMore });
  api.renderPlayerChrome(currentSnap);
  assert.equal(trackMenu.hidden, true);

  currentSnap = { ...currentSnap, track: { id: 's1', title: 'Wick Man', artist: 'Drake', album: 'FATD' }, activeRadio: null };
  api.renderPlayerChrome(currentSnap);
  assert.equal(immMore.hidden, false);

  const openMenu = () => {
    api.openTrackMenu({ song: currentSnap.track, trigger: triggerBtn });
    assert.equal(trackMenu.hidden, false);
  };

  openMenu();
  ctx.window.emit('resize');
  assert.equal(trackMenu.hidden, true);

  openMenu();
  ctx.window.scrollY = 40;
  ctx.window.emit('scroll');
  assert.equal(trackMenu.hidden, true);

  openMenu();
  api.setRadioMixPopoverOpen(true);
  assert.equal(trackMenu.hidden, true);

  openMenu();
  api.toggleQueueDrawer(true);
  assert.equal(trackMenu.hidden, true);

  api.setImmersiveOpen(true);
  openMenu();
  api.setImmersiveOpen(false);
  assert.equal(trackMenu.hidden, true);

  const trackMenuClickSlice = sliceBlock(appSrc, '      const trackMenuBtn = ev.target.closest(\'[data-track-menu]\');', '      const row = ev.target.closest(\'.track-row[data-song-idx]\');');
  assert.match(trackMenuClickSlice, /if \(typeof isTrackMenuOpen === 'function' && isTrackMenuOpen\(\) && trackMenuState\?\.triggerEl === trackMenuBtn\)/);
  assert.match(trackMenuClickSlice, /closeTrackMenu\(\{ restoreFocus: true \}\);/);
  const stageHandlerFn = vm.runInContext(
    `(function(ev) {\n${trackMenuClickSlice}\n})`,
    ctx,
  );
  ui.detailSongs = [currentSnap.track];
  const fakeRow = { dataset: { songId: 's1' }, querySelector: () => null };
  const fakeRowBtn = makeEl('row-btn-0');
  fakeRowBtn.dataset.trackMenu = '0';
  fakeRowBtn.closest = sel => (sel === '.track-row' ? fakeRow : null);
  const fireTrackMenuBtnClick = () => stageHandlerFn({
    stopPropagation() {},
    target: { closest: sel => (sel === '[data-track-menu]' ? fakeRowBtn : null) },
  });
  fireTrackMenuBtnClick();
  assert.equal(trackMenu.hidden, false);
  assert.equal(api.getTrackMenuState()?.triggerEl, fakeRowBtn);
  fireTrackMenuBtnClick();
  assert.equal(trackMenu.hidden, true);
  assert.equal(fakeRowBtn.focusedCount, 1);
});

test('external track HTTP 429 reports Retry-After wait without firing a forceFallback reload', async () => {
  const makeAudio = () => {
    const listeners = new Map();
    return {
      src: '',
      currentTime: 0,
      duration: 0,
      volume: 1,
      muted: false,
      paused: true,
      readyState: 0,
      playbackRate: 1,
      preservesPitch: true,
      error: null,
      play() { this.paused = false; return Promise.resolve(); },
      pause() { this.paused = true; },
      load() {},
      removeAttribute(attr) { if (attr === 'src') this.src = ''; },
      addEventListener(type, fn) {
        if (!listeners.has(type)) listeners.set(type, new Set());
        listeners.get(type).add(fn);
      },
      removeEventListener(type, fn) { listeners.get(type)?.delete(fn); },
      emit(type) { for (const fn of listeners.get(type) || []) fn(); },
    };
  };

  const deck = makeAudio();
  const streamCalls = [];
  const errors = [];
  const probeCalls = [];
  const client = {
    isSignedIn: () => true,
    getQuality: () => ({ key: 'original', shortLabel: 'Original', format: 'raw', maxBitRate: 0 }),
    streamUrl: (id, opts) => {
      streamCalls.push({ id, forceFallback: !!opts?.forceFallback });
      return `/rest/stream?id=${id}${opts?.forceFallback ? '&format=mp3' : ''}`;
    },
    coverArtUrl: id => `/rest/getCoverArt?id=${id}`,
    savePlayQueueByIndex: () => Promise.resolve(),
    scrobble: () => Promise.resolve(),
  };

  let probeResponse = {
    ok: false,
    status: 429,
    headers: { get: name => (name.toLowerCase() === 'retry-after' ? '120' : null) },
  };
  const eng = Eng.createEngine({
    audio: deck,
    client,
    onError: msg => errors.push(msg),
    fetchImpl: async (url, init) => {
      probeCalls.push({ url, method: init?.method });
      return probeResponse;
    },
  });

  eng.playTracks([{ id: 'ext-chart-1', title: 'Chart Hit', duration: 200, isExternal: true }], 0);
  assert.equal(streamCalls.length, 1);

  deck.error = { code: 4 };
  deck.emit('error');
  await new Promise(r => setImmediate(r));

  assert.equal(probeCalls.length, 1);
  assert.equal(probeCalls[0].method, 'HEAD');
  assert.equal(streamCalls.length, 1, '429 must not trigger forceFallback reload');
  assert.equal(errors.length, 1);
  assert.match(errors[0], /rate-limiting/i);
  assert.match(errors[0], /2 minutes/i);

  // Clicking Play after a 429 reloads the errored track instead of reusing the failed element.
  eng.play();
  assert.equal(streamCalls.length, 2, 'play() after 429 must reload the failed deck');
  assert.equal(streamCalls[1].forceFallback, false);

  // Non-ok 502 on external track also suppresses forceFallback reload.
  probeResponse = { ok: false, status: 502, headers: { get: () => null } };
  eng.playTracks([{ id: 'ext-chart-2', title: 'Unavailable Hit', duration: 200, isExternal: true }], 0);
  assert.equal(streamCalls.length, 3);
  deck.error = { code: 4 };
  deck.emit('error');
  await new Promise(r => setImmediate(r));
  assert.equal(streamCalls.length, 3, '502 must not trigger forceFallback reload');

  // MEDIA_ERR_DECODE (code 3) skips HEAD probe and still retries with forceFallback.
  eng.playTracks([{ id: 'ext-chart-3', title: 'Decode Retry', duration: 200, isExternal: true }], 0);
  assert.equal(streamCalls.length, 4);
  const probesBeforeDecode = probeCalls.length;
  deck.error = { code: 3 };
  deck.emit('error');
  assert.equal(probeCalls.length, probesBeforeDecode);
  assert.equal(streamCalls.length, 5);
  assert.equal(streamCalls[4].forceFallback, true);
});

test('songs table, bespoke checkboxes, smoked-glass menus, and pure-translate stage transitions keep design and motion invariants', () => {
  const manageCss = readFileSync(new URL('../manage.css', import.meta.url), 'utf8');
  // Bespoke pure-CSS checkboxes & radios (zero native accent-color boxes left)
  assert.match(manageCss, /\.m-pop-check input\[type="checkbox"\][\s\S]*?appearance:\s*none;/);
  assert.doesNotMatch(manageCss, /accent-color\s*:/, 'no native browser accent-color checkboxes remain');
  // Header checkbox centered to match row checkbox column & desktop-only full-height row hit target
  assert.match(manageCss, /\.m-row:not\(\.is-two\) \.m-c-check,\s*\.m-headrow \.m-cell\.m-c-check\s*\{[^}]*align-self:\s*stretch;[^}]*height:\s*100%;/);
  // Grid card overlays stay above img[data-art-img] (z-index: 1) and .m-thumb isolates its stacking context
  assert.match(manageCss, /\.m-card-art \.m-check\s*\{[^}]*z-index:\s*2;/);
  assert.match(manageCss, /\.m-card-menu\s*\{[^}]*z-index:\s*2;/);
  assert.match(manageCss, /\.m-card-play\s*\{[^}]*z-index:\s*2;/);
  assert.match(manageCss, /\.m-thumb\s*\{[^}]*isolation:\s*isolate;/);
  // Seamless transparent header at rest, opaque scrim only when stuck
  assert.match(manageCss, /\.m-headrow\s*\{[^}]*background:\s*transparent;/);
  assert.match(manageCss, /\.m-headrow\.is-stuck\s*\{[^}]*background:\s*var\(--table-head-bg\);/);
  // Selection bar matches Dock width token
  assert.match(manageCss, /width:\s*min\(var\(--dock-w\),/);
  assert.doesNotMatch(manageCss, /min\(1040px,/);

  // player.css tokens, pure-translate stageIn (no scale() to poison virtual row measurement), menuInUp, reduced motion
  assert.match(playerCss, /--table-head-bg:/);
  assert.match(playerCss, /--menu-glass-depth:/);
  const stageInMatch = playerCss.match(/@keyframes stageIn\s*\{([\s\S]*?)\n\}/);
  assert.ok(stageInMatch, 'stageIn keyframes exist');
  assert.doesNotMatch(stageInMatch[1], /scale\(/, 'stageIn must not apply scale() transform');
  assert.match(playerCss, /@keyframes menuInUp\s*\{/);
  assert.match(playerCss, /html\[data-motion="reduced"\] \.m-pop,/);
  assert.match(playerCss, /html\[data-motion="reduced"\] \.radio-mix-popover,/);
  assert.match(playerCss, /html:not\(\[data-motion="full"\]\) \.m-pop,/);
  assert.match(playerCss, /body\.has-track \.item-context-menu\s*\{[^}]*max-height:\s*calc\(100vh - var\(--dock-h\) - var\(--dock-gap\) - 36px\);/);

  // Manage routes trigger animateStage() and skip transform when restoring Back scroll
  assert.match(appSrc, /function manageTakesRoute\([\s\S]*?animateStage\(\);/);
  assert.match(appSrc, /function animateStage\(\)[\s\S]*?ui\.pages\?\.target\?\.\(\)/);
});

test('openSignalPathModal guards duplicate quality clicks, preserves ReplayGain album preference, and exposes radiogroup ARIA', () => {
  const signalModalBlock = sliceBlock(appSrc, '    function openSignalPathModal()', '    const KEYBOARD_SHORTCUTS');
  let quality = { key: 'original', shortLabel: 'Original', format: 'raw', maxBitRate: 0 };
  const presets = [
    { key: 'original', shortLabel: 'Original', format: 'raw', maxBitRate: 0 },
    { key: 'opus-192', shortLabel: 'Opus 192k', format: 'opus', maxBitRate: 192 },
    { key: 'mp3-320', shortLabel: 'MP3 320k', format: 'mp3', maxBitRate: 320 },
  ];
  const setQualityCalls = [];
  const toasts = [];
  const userPrefs = { replayGainMode: 'album', eqEnabled: false, eqPreset: 'Flat' };
  let modalHtml = '';
  let modalOpts = null;
  const modalBody = {
    onclick: null,
    onkeydown: null,
    querySelector: () => null,
    querySelectorAll: () => [],
  };
  const sandbox = {
    root: { OctoSubsonic: { QUALITY_PRESETS: presets } },
    ui: { userProfile: { maxBitRate: 0 }, spFocusSel: '' },
    acq: { landed: new Map(), phases: new Map() },
    engine: {
      getSnapshot: () => ({ track: null, quality, dspActive: false, signalPath: { status: 'idle', nodes: [] } }),
      getSignalPath: () => ({ status: 'idle', nodes: [] }),
      setQuality: k => {
        setQualityCalls.push(k);
        quality = presets.find(p => p.key === k) || quality;
      },
    },
    client: { getQuality: () => quality },
    prefs: {
      getUser: () => userPrefs,
      setUser: patch => Object.assign(userPrefs, patch),
    },
    esc: s => String(s ?? ''),
    toast: msg => toasts.push(msg),
    isExternalLive: () => false,
    isExternalItem: () => false,
    openSettingsModal: () => {},
    openModal: (title, html, onMount, opts) => {
      modalHtml = html;
      modalOpts = opts;
      if (onMount) onMount(modalBody);
    },
  };
  vm.createContext(sandbox);
  vm.runInContext(`${signalModalBlock}\nthis.openSignalPathModal = openSignalPathModal;`, sandbox);

  sandbox.openSignalPathModal();
  assert.equal(modalOpts?.cardClass, 'modal-audio-quality');
  assert.match(modalHtml, /role="radiogroup"/);
  assert.match(modalHtml, /role="radio" aria-checked="true" tabindex="0" data-sp-quality="original"/);
  assert.match(modalHtml, /role="radio" aria-checked="false" tabindex="-1" data-sp-quality="opus-192"/);
  assert.match(modalHtml, /class="sp-tile-switch"/);
  assert.match(modalHtml, /class="btn btn-ghost btn-sm signal-actions-cta" id="sp-open-settings"/);

  // Clicking already-active quality preset must NOT reload engine or toast
  modalBody.onclick({ target: { closest: sel => (sel === '[data-sp-quality]' ? { dataset: { spQuality: 'original' } } : null) } });
  assert.equal(setQualityCalls.length, 0, 'duplicate click on active quality is a no-op');
  assert.equal(toasts.length, 0);

  // ArrowRight inside radiogroup advances to the next quality option
  const radioEls = presets.map(p => ({ dataset: { spQuality: p.key }, focus() {}, closest(sel) { return sel === '[data-sp-quality]' ? this : null; } }));
  modalBody.querySelectorAll = sel => (sel === '[data-sp-quality]' ? radioEls : []);
  modalBody.onkeydown({ key: 'ArrowRight', target: radioEls[0], preventDefault() {} });
  assert.deepEqual(setQualityCalls, ['opus-192']);
  assert.equal(toasts.at(-1), 'Quality set to Opus 192k.');

  // closeModal clears body.onkeydown immediately alongside body.onclick
  assert.match(appSrc, /function closeModal\(\)[\s\S]*?closingBody\.onkeydown = null;/);

  // Toggling ReplayGain Off then On restores Album mode instead of overwriting with Smart
  modalBody.onclick({ target: { closest: sel => (sel === '#sp-toggle-rg' ? {} : null) } });
  assert.equal(userPrefs.replayGainMode, 'off');
  modalBody.onclick({ target: { closest: sel => (sel === '#sp-toggle-rg' ? {} : null) } });
  assert.equal(userPrefs.replayGainMode, 'album', 'restores previous non-off ReplayGain mode');
});
