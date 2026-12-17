// Dual-deck playback engine, gapless/crossfade scheduler, Web Audio DSP integration,
// sleep timer, playback speed, Endless Auto-Radio, scrobbler, synced lyrics, and MediaSession bridge.
(function (root) {
  'use strict';

  const VOLUME_KEY = 'octo.webplayer.volume.v1';
  const OWED_SAVE_MAX_AGE_MS = 60 * 60 * 1000;
  const SILENT_SRC = 'data:audio/wav;base64,UklGRiQAAABXQVZFZm10IBAAAAABAAEAQB8AAIA+AAACABAAZGF0YQAAAAA=';

  function parseLrc(text) {
    if (!text) return [];
    const lines = [];
    const tagRe = /\[(\d{1,3}):(\d{2})(?:[.:](\d{1,3}))?\]/g;
    for (const rawLine of String(text).split(/\r?\n/)) {
      const timestamps = [];
      let match;
      tagRe.lastIndex = 0;
      while ((match = tagRe.exec(rawLine)) !== null) {
        const mins = Number(match[1]);
        const secs = Number(match[2]);
        const fracRaw = match[3] || '0';
        const frac = fracRaw.length === 1
          ? Number(fracRaw) / 10
          : fracRaw.length === 2
            ? Number(fracRaw) / 100
            : Number(fracRaw) / 1000;
        timestamps.push(mins * 60 + secs + frac);
      }
      const lyricText = rawLine.replace(tagRe, '').trim();
      if (timestamps.length > 0) {
        for (const time of timestamps) {
          lines.push({ time, text: lyricText });
        }
      }
    }
    lines.sort((a, b) => a.time - b.time);
    return lines;
  }

  function normalizeStructuredLyrics(structuredList) {
    if (!Array.isArray(structuredList) || structuredList.length === 0) {
      return { synced: false, lines: [] };
    }
    const chosen = structuredList.find(l => l.synced && Array.isArray(l.line) && l.line.length > 0)
      || structuredList[0];
    const rawLines = Array.isArray(chosen?.line) ? chosen.line : [];
    const synced = Boolean(chosen?.synced) && rawLines.some(l => typeof l.start === 'number');
    if (synced) {
      return {
        synced: true,
        lines: rawLines
          .map(l => ({
            time: Math.max(0, Number(l.start || 0) / 1000),
            text: String(l.value || ''),
            words: Array.isArray(l.words)
              ? l.words.map(w => ({
                  time: Math.max(0, Number(w.start || 0) / 1000),
                  end: typeof w.end === 'number' ? Math.max(0, Number(w.end) / 1000) : null,
                  text: String(w.value || ''),
                }))
              : null,
          }))
          .sort((a, b) => a.time - b.time),
      };
    }
    const joined = rawLines.map(l => String(l.value || '')).join('\n');
    const parsed = parseLrc(joined);
    if (parsed.length > 0) return { synced: true, lines: parsed };
    return {
      synced: false,
      lines: rawLines.map(l => ({ time: null, text: String(l.value || '') })),
    };
  }

  function findActiveLyricIndex(lines, currentSeconds) {
    if (!Array.isArray(lines) || lines.length === 0) return -1;
    const t = Number(currentSeconds) || 0;
    let active = -1;
    for (let i = 0; i < lines.length; i += 1) {
      if (lines[i].time !== null && lines[i].time <= t + 0.15) active = i;
      else if (lines[i].time !== null && lines[i].time > t + 0.15) break;
    }
    return active;
  }

  function shouldSubmitScrobble(currentSeconds, durationSeconds) {
    const cur = Number(currentSeconds) || 0;
    const dur = Number(durationSeconds) || 0;
    if (dur <= 0 || cur <= 0) return false;
    const threshold = Math.min(dur * 0.5, 240);
    return cur >= Math.max(5, threshold);
  }

  function shuffledOrder(length, keepIndex) {
    const indices = Array.from({ length }, (_, i) => i);
    const rest = indices.filter(i => i !== keepIndex);
    for (let i = rest.length - 1; i > 0; i -= 1) {
      const j = Math.floor(Math.random() * (i + 1));
      [rest[i], rest[j]] = [rest[j], rest[i]];
    }
    return keepIndex >= 0 && keepIndex < length ? [keepIndex, ...rest] : rest;
  }

  // Inline Blob Web Worker timer for background-tab-safe 25ms gapless/crossfade checks.
  function createPrecisionTimer(onBeat) {
    let worker = null;
    let fallbackId = null;
    let running = false;

    function start() {
      if (running) return;
      running = true;
      if (typeof Worker === 'function' && typeof Blob === 'function' && typeof URL !== 'undefined' && typeof URL.createObjectURL === 'function') {
        try {
          const blob = new Blob(['let t=null;self.onmessage=e=>{if(e.data==="start"){if(!t)t=setInterval(()=>self.postMessage(1),25);}else{clearInterval(t);t=null;}};'], { type: 'application/javascript' });
          const url = URL.createObjectURL(blob);
          worker = new Worker(url);
          URL.revokeObjectURL(url);
          worker.onmessage = () => { if (running) onBeat(); };
          worker.postMessage('start');
          return;
        } catch {
          worker = null;
        }
      }
      fallbackId = setInterval(() => { if (running) onBeat(); }, 40);
    }

    function stop() {
      running = false;
      if (worker) {
        try { worker.postMessage('stop'); worker.terminate(); } catch { /* ignore */ }
        worker = null;
      }
      if (fallbackId) {
        clearInterval(fallbackId);
        fallbackId = null;
      }
    }

    return { start, stop, isRunning: () => running };
  }

  function createEngine({
    audio,
    audioB = null,
    radioAudio = null,
    client,
    storage,
    navigatorObj,
    dsp = null,
    prefs = null,
    onChange,
    onTick,
    onError,
    radioDiscoveryAvailable = null,
    radioConnectMs = 20000,
    onPlayBlocked = null,
    mediaRouter = null,
    onPersonPlay = null,
    onPersonPause = null,
    onMediaProgress = null,
    savesByIndex = null,
    fetchImpl = null,
  } = {}) {
    const probeFetch = typeof fetchImpl === 'function'
      ? fetchImpl
      : (typeof fetch === 'function' ? fetch.bind(globalThis) : null);
    const isExternalTrack = track => !!track
      && (track.isExternal === true || /^ext-/i.test(String(track.id || '')));
    const formatRateLimitError = retryAfter => {
      const secs = parseInt(String(retryAfter || '').trim(), 10);
      if (Number.isFinite(secs) && secs > 0) {
        const wait = secs >= 120
          ? `about ${Math.ceil(secs / 60)} minutes`
          : (secs >= 60 ? 'about a minute' : `${secs} seconds`);
        return `YouTube is temporarily rate-limiting streams. Try again in ${wait}.`;
      }
      return 'YouTube is temporarily rate-limiting streams. Try again in a moment.';
    };
    let radioAttempt = 0;
    let radioHeard = false;
    let radioTimer = null;
    const decks = audio ? (audioB && audioB !== audio ? [audio, audioB] : [audio]) : [];
    const radioEl = radioAudio || audio || null;
    const hasDualDeck = decks.length === 2;

    const notify = () => { if (typeof onChange === 'function') onChange(getSnapshot()); };
    const notifyTick = () => {
      const snap = getSnapshot();
      if (typeof onTick === 'function') onTick(snap);
      else if (typeof onChange === 'function') onChange(snap);
    };
    const reportErr = msg => { if (typeof onError === 'function') onError(msg); };
    const reportBlocked = err => err?.name === 'NotAllowedError'
      && typeof onPlayBlocked === 'function'
      && onPlayBlocked() === true;

    const getUserPrefs = () => (prefs?.getUser ? prefs.getUser() : {
      gapless: true,
      crossfadeSec: 0,
      albumGapless: true,
      replayGainMode: 'off',
      eqEnabled: false,
      mono: false,
      balance: 0,
      playbackRate: 1.0,
      autoRadio: false,
      radioDiscoveryPercent: 50,
      scrobbleEnabled: true,
      resumeOnReload: true,
    });
    const getDevicePrefs = () => (prefs?.getDevice ? prefs.getDevice() : {
      sinkId: 'default',
      visualizer: 'off',
      mediaSessionEnabled: true,
    });

    let initialVol = 0.85;
    if (storage) {
      try {
        const raw = storage.getItem(VOLUME_KEY);
        if (raw !== null && raw !== '') {
          const saved = Number(raw);
          if (Number.isFinite(saved) && saved >= 0 && saved <= 1) initialVol = saved;
        }
      } catch { /* ignore */ }
    }

    const state = {
      activeDeckIdx: 0,
      queue: [],
      originalQueue: [],
      history: [],
      index: -1,
      playing: false,
      loading: false,
      shuffle: false,
      repeat: 'off', // 'off' | 'all' | 'one'
      volume: initialVol,
      lastNonZeroVolume: initialVol > 0 ? initialVol : 0.5,
      muted: initialVol === 0,
      currentTime: 0,
      duration: 0,
      streamBaseOffset: 0,
      pendingResumeTime: 0,
      isTranscoded: false,
      streamSpec: { format: 'raw', maxBitRate: 0, isTranscoded: false, label: 'Original' },
      decodeRetryCount: 0,
      deckFailed: false,
      activeRadio: null,
      radioFailed: false,
      radioSession: null,
      radioRetuning: false,
      scrobbledCurrent: false,
      playedSeconds: 0,
      lastTickTime: 0,
      playNonce: 0,
      playbackRate: Number(getUserPrefs().playbackRate) || 1.0,
      dspActive: false,
      replayGain: { linear: 1.0, appliedDb: 0, source: 'off', clipped: false },
      outputSampleRate: 0,
      outputLabel: 'System Default',
      albumGaplessBypassed: false,
      stagedNextIndex: -1,
      stagedTrackId: '',
      stagedSpec: null,
      crossfading: false,
      autoRadioFetching: false,
      sleepMode: 'off', // 'off' | '15m' | '30m' | '45m' | '60m' | 'endOfTrack' | 'endOfAlbum'
      sleepEndsAt: 0,
    };

    let saveQueueTimer = null;
    let owedSince = 0;
    let owedSerial = 0;
    let ownStampMs = null;
    let lastSent = null;
    let saveFailed = false;
    let loads = 0;
    let sleepTickTimer = null;
    let pendingMeta = null; // { deck, fn }
    let pendingAfterCrossfade = [];
    let nextRadioSessionId = 0;
    let radioGeneration = 0;
    let radioFollowUpAbort = null;

    function discoveryOffered() {
      return typeof radioDiscoveryAvailable !== 'function' || Boolean(radioDiscoveryAvailable());
    }

    function radioShare(mix, defPct, override) {
      if (!discoveryOffered()) return 0;
      return mix ? mix.effectiveDiscoveryPercent(defPct, override) : defPct;
    }

    function discoveryAsk(percent) {
      return discoveryOffered() ? percent : undefined;
    }
    let autoRadioDoneForId = '';
    let lastObservedDiscoveryPercent = getUserPrefs().radioDiscoveryPercent ?? 50;

    const activeDeck = () => decks[state.activeDeckIdx] || audio || null;
    const stagingDeck = () => (hasDualDeck ? decks[1 - state.activeDeckIdx] : null);

    function applyPlaybackRateToDeck(el) {
      if (!el) return;
      const rate = Math.max(0.75, Math.min(2.0, Number(state.playbackRate) || 1.0));
      try {
        el.playbackRate = rate;
        el.preservesPitch = true;
        el.mozPreservesPitch = true;
        el.webkitPreservesPitch = true;
      } catch { /* ignore */ }
    }

    function applyAudioVolume() {
      const gain = state.muted ? 0 : Math.pow(Math.max(0, Math.min(1, state.volume)), 1.5);
      for (const el of decks) {
        if (!el) continue;
        el.volume = gain;
        el.muted = state.muted;
      }
      if (radioEl && !decks.includes(radioEl)) {
        radioEl.volume = gain;
        radioEl.muted = state.muted;
      }
    }

    applyAudioVolume();

    function clearPendingMeta() {
      if (pendingMeta && pendingMeta.deck && typeof pendingMeta.deck.removeEventListener === 'function') {
        pendingMeta.deck.removeEventListener('loadedmetadata', pendingMeta.fn);
      }
      pendingMeta = null;
    }

    function detachElement(el) {
      if (!el) return;
      if (typeof el.pause === 'function') el.pause();
      if (typeof el.removeAttribute === 'function') el.removeAttribute('src');
      el.src = '';
      if (typeof el.load === 'function') el.load();
    }

    function clearStagedDeck() {
      state.stagedNextIndex = -1;
      state.stagedTrackId = '';
      state.stagedSpec = null;
      state.crossfading = false;
      const st = stagingDeck();
      if (st) detachElement(st);
      if (dsp) {
        dsp.setDeckGains(state.activeDeckIdx === 0 ? 1 : 0, state.activeDeckIdx === 1 ? 1 : 0);
      }
    }

    function clearStagedIfSong(songId) {
      const target = String(songId || '');
      if (!target) return false;
      const stagedId = String(state.stagedTrackId || '');
      const stagedQueueId = state.stagedNextIndex >= 0
        ? String(state.queue[state.stagedNextIndex]?.id || '')
        : '';
      if (stagedId === target || stagedQueueId === target) {
        clearStagedDeck();
        return true;
      }
      return false;
    }

    function detachAllAudio() {
      pendingAfterCrossfade = [];
      clearPendingMeta();
      precisionTimer.stop();
      clearStagedDeck();
      for (const el of decks) detachElement(el);
      if (radioEl && !decks.includes(radioEl)) detachElement(radioEl);
    }

    function runWhenNotCrossfading(fn) {
      if (!state.crossfading) {
        fn();
      } else {
        pendingAfterCrossfade.push(fn);
      }
    }

    function drainAfterCrossfade() {
      if (state.crossfading || pendingAfterCrossfade.length === 0) return;
      const writes = pendingAfterCrossfade;
      pendingAfterCrossfade = [];
      for (const write of writes) {
        try { write(); } catch {}
      }
    }

    function clearRadioSession() {
      radioGeneration += 1;
      if (radioFollowUpAbort) {
        radioFollowUpAbort.abort();
        radioFollowUpAbort = null;
      }
      state.radioSession = null;
      state.radioRetuning = false;
      autoRadioDoneForId = '';
    }

    function currentTrack() {
      if (state.activeRadio) return null;
      return state.index >= 0 && state.index < state.queue.length ? state.queue[state.index] : null;
    }

    function nextQueueIndex() {
      if (state.activeRadio || state.queue.length === 0) return -1;
      if (state.repeat === 'one') return state.index;
      if (state.index + 1 < state.queue.length) return state.index + 1;
      if (state.repeat === 'all') return 0;
      return -1;
    }

    function isSequentialAlbumNow() {
      const cur = currentTrack();
      if (!cur || !cur.albumId || state.shuffle) return false;
      const prev = state.index > 0 ? state.queue[state.index - 1] : null;
      const nxt = state.index + 1 < state.queue.length ? state.queue[state.index + 1] : null;
      return Boolean((prev && prev.albumId === cur.albumId) || (nxt && nxt.albumId === cur.albumId));
    }

    function refreshDsp() {
      const u = getUserPrefs();
      const d = getDevicePrefs();
      state.playbackRate = Number(u.playbackRate) || 1.0;
      for (const el of decks) applyPlaybackRateToDeck(el);
      if (dsp) {
        const res = dsp.applyPrefs(u, d, currentTrack(), { isSequentialAlbum: isSequentialAlbumNow() });
        state.dspActive = Boolean(res.dspActive);
        state.replayGain = res.replayGain;
        state.outputSampleRate = res.sampleRate || 0;
      }
    }

    function sleepRemainingSec() {
      if (state.sleepMode === 'off') return 0;
      if (state.sleepMode === 'endOfTrack' || state.sleepMode === 'endOfAlbum') return -1;
      return Math.max(0, Math.ceil((state.sleepEndsAt - Date.now()) / 1000));
    }

    function getSignalPath(opts = {}) {
      if (!root.OctoPlayerDsp?.buildSignalPath) return null;
      return root.OctoPlayerDsp.buildSignalPath({
        track: currentTrack(),
        streamSpec: state.streamSpec,
        quality: client?.getQuality?.() || { key: 'original', shortLabel: 'Original' },
        dspActive: state.dspActive,
        replayGain: state.replayGain,
        userPrefs: getUserPrefs(),
        outputSampleRate: state.outputSampleRate,
        outputLabel: state.outputLabel,
        albumGaplessBypassed: state.albumGaplessBypassed,
        landed: Boolean(opts?.landed),
      });
    }

    function getSnapshot() {
      const u = getUserPrefs();
      const mix = root.OctoRadioMix;
      const effectiveRadioPercent = state.radioSession && mix
        ? radioShare(mix, u.radioDiscoveryPercent ?? 50, state.radioSession.overridePercent)
        : null;
      return {
        queue: state.queue,
        history: state.history,
        index: state.index,
        track: currentTrack(),
        activeRadio: state.activeRadio,
        radioFailed: Boolean(state.activeRadio && state.radioFailed),
        radioSession: state.radioSession
          ? {
            id: state.radioSession.id,
            kind: state.radioSession.kind,
            sourceName: state.radioSession.sourceName,
            overridePercent: state.radioSession.overridePercent,
            effectivePercent: effectiveRadioPercent,
            notice: state.radioSession.retuneNotice || state.radioSession.notice || null,
          }
          : null,
        radioRetuning: state.radioRetuning,
        playing: state.playing,
        loading: state.loading,
        shuffle: state.shuffle,
        repeat: state.repeat,
        volume: state.volume,
        muted: state.muted,
        currentTime: state.currentTime,
        duration: state.duration || currentTrack()?.duration || 0,
        quality: client?.getQuality?.() || { key: 'original', shortLabel: 'Original' },
        streamSpec: state.streamSpec,
        isTranscoded: state.isTranscoded,
        playbackRate: state.playbackRate,
        dspActive: state.dspActive,
        replayGain: state.replayGain,
        sleepMode: state.sleepMode,
        sleepRemainingSec: sleepRemainingSec(),
        outputSampleRate: state.outputSampleRate,
        outputLabel: state.outputLabel,
        albumGaplessBypassed: state.albumGaplessBypassed,
        signalPath: getSignalPath(),
      };
    }

    function pushHistory(track) {
      if (!track || !track.id) return;
      if (state.history[0]?.id === track.id) return;
      state.history.unshift({ ...track, playedAt: Date.now() });
      if (state.history.length > 60) state.history.length = 60;
    }

    function captureQueueState() {
      return {
        queue: state.queue.map(t => ({ ...t })),
        originalQueue: state.originalQueue.map(t => ({ ...t })),
        index: state.index,
        shuffle: state.shuffle,
        currentTime: state.currentTime,
      };
    }

    function restoreQueueState(snap) {
      if (!snap || !Array.isArray(snap.queue)) return;
      clearRadioSession();
      clearStagedDeck();
      state.queue = snap.queue.map(t => ({ ...t }));
      state.originalQueue = Array.isArray(snap.originalQueue) ? snap.originalQueue.map(t => ({ ...t })) : [];
      state.index = Math.min(snap.index ?? -1, state.queue.length - 1);
      state.shuffle = Boolean(snap.shuffle);
      state.pendingResumeTime = Math.max(0, Number(snap.currentTime) || 0);
      state.currentTime = state.pendingResumeTime;
      state.duration = Number(currentTrack()?.duration) || 0;
      if (state.index >= 0) {
        loadCurrent(true, { startAt: state.pendingResumeTime });
      } else {
        detachAllAudio();
        notify();
      }
    }

    function markOwed() {
      if (!owedSince) owedSince = Date.now();
      owedSerial += 1;
    }

    function scheduleQueueSave() {
      if (!client?.isSignedIn?.() || state.activeRadio) return;
      markOwed();
      if (saveQueueTimer) clearTimeout(saveQueueTimer);
      saveQueueTimer = setTimeout(() => {
        saveQueueTimer = null;
        saveQueueNow();
      }, 900);
    }

    function saveQueueNow({ keepalive = false } = {}) {
      const byIndex = typeof client?.savePlayQueueByIndex === 'function';
      const byId = typeof client?.savePlayQueue === 'function';
      if (!client?.isSignedIn?.() || state.activeRadio || (!byIndex && !byId)) return Promise.resolve(false);
      if (saveQueueTimer) clearTimeout(saveQueueTimer);
      saveQueueTimer = null;
      const serial = owedSerial;
      const ids = state.queue.map(t => t.id).filter(Boolean).slice(0, 500);
      const index = Math.max(0, state.index);
      const posMs = Math.floor(state.currentTime * 1000);
      const cur = currentTrack()?.id || '';
      const opts = keepalive ? { keepalive: true } : {};
      const unloadByIndex = byIndex && (!byId || savesByIndex?.() !== false);
      const sent = keepalive
        ? (unloadByIndex ? client.savePlayQueueByIndex(ids, index, posMs, opts) : client.savePlayQueue(ids, cur, posMs, opts))
        : byIndex
          ? client.savePlayQueueByIndex(ids, index, posMs, opts).catch(err => (byId ? client.savePlayQueue(ids, cur, posMs, opts) : Promise.reject(err)))
          : client.savePlayQueue(ids, cur, posMs, opts);
      return Promise.resolve(sent).then(changed => {
        const stamp = typeof changed === 'string' ? Date.parse(changed) : NaN;
        ownStampMs = Number.isFinite(stamp) ? stamp : null;
        lastSent = { ids, index };
        saveFailed = false;
        if (owedSerial === serial) owedSince = 0;
        return true;
      }, () => {
        saveFailed = true;
        return false;
      });
    }

    function flushOwedSave() {
      if (!owedSince) return Promise.resolve(false);
      return saveQueueNow({ keepalive: true });
    }

    async function readSavedQueue() {
      let saved = null;
      if (typeof client?.getPlayQueueByIndex === 'function') saved = await client.getPlayQueueByIndex().catch(() => null);
      if (!saved && typeof client?.getPlayQueue === 'function') saved = await client.getPlayQueue().catch(() => null);
      return saved;
    }

    function savedIsOwn(saved) {
      if (!saved || !lastSent) return false;
      const ids = (saved.entry || []).map(e => e?.id).filter(Boolean);
      const index = typeof saved.currentIndex === 'number' ? saved.currentIndex : ids.indexOf(saved.current);
      return index === lastSent.index && ids.length === lastSent.ids.length && ids.every((id, i) => id === lastSent.ids[i]);
    }

    async function retryOwedSave() {
      if (!owedSince || !saveFailed || state.activeRadio) return 'none';
      if (Date.now() - owedSince > OWED_SAVE_MAX_AGE_MS) {
        owedSince = 0;
        saveFailed = false;
        return 'drop';
      }
      const saved = await readSavedQueue();
      const changedMs = Date.parse(saved?.changed || '');
      if (!savedIsOwn(saved) && Number.isFinite(changedMs) && changedMs > (ownStampMs ?? -Infinity)) {
        owedSince = 0;
        saveFailed = false;
        return 'skip';
      }
      return (await saveQueueNow()) ? 'sent' : 'failed';
    }

    function syncMediaSession() {
      const ms = navigatorObj?.mediaSession;
      if (!ms || getDevicePrefs().mediaSessionEnabled === false) return;
      if (typeof mediaRouter === 'function' && mediaRouter()) return;
      const track = currentTrack();
      if (track && typeof MediaMetadata === 'function') {
        const art = client?.coverArtUrl?.(track.coverArt || track.albumId || track.id, 512);
        ms.metadata = new MediaMetadata({
          title: track.title || 'Untitled',
          artist: track.artist || '',
          album: track.album || '',
          artwork: art ? [{ src: art, sizes: '512x512', type: 'image/jpeg' }] : [],
        });
      } else if (state.activeRadio && typeof MediaMetadata === 'function') {
        ms.metadata = new MediaMetadata({
          title: state.activeRadio.name || 'Internet Radio',
          artist: 'Live Radio',
          album: 'Octo',
        });
      }
      ms.playbackState = state.playing ? 'playing' : 'paused';
      if (typeof ms.setPositionState === 'function' && !state.activeRadio) {
        const dur = state.duration || track?.duration || 0;
        if (Number.isFinite(dur) && dur > 0) {
          try {
            ms.setPositionState({
              duration: dur,
              playbackRate: state.playbackRate || 1,
              position: Math.max(0, Math.min(state.currentTime, dur)),
            });
          } catch { /* ignore unsupported position state */ }
        }
      }
    }

    function resolveTrackStream(track, forceFallback = false) {
      if (typeof client?.resolveStream === 'function') {
        return client.resolveStream(track, null, forceFallback);
      }
      const q = client?.getQuality?.() || { format: 'raw', maxBitRate: 0, shortLabel: 'Original' };
      return {
        format: q.format || 'raw',
        maxBitRate: q.maxBitRate || 0,
        isTranscoded: Boolean(q.format && q.format !== 'raw'),
        label: q.shortLabel || 'Original',
      };
    }

    function stageNextTrackIfReady() {
      if (!hasDualDeck || state.activeRadio || state.crossfading) return;
      const u = getUserPrefs();
      if (!u.gapless && !(Number(u.crossfadeSec) > 0)) return;
      const nextIdx = nextQueueIndex();
      if (nextIdx < 0 || nextIdx === state.index && state.repeat !== 'one') return;
      const nextTrack = state.queue[nextIdx];
      if (!nextTrack || (state.stagedNextIndex === nextIdx && state.stagedTrackId === nextTrack.id)) return;
      const st = stagingDeck();
      if (!st) return;

      const spec = resolveTrackStream(nextTrack, false);
      const url = client.streamUrl(nextTrack.id, { track: nextTrack, forceFallback: false });
      state.stagedNextIndex = nextIdx;
      state.stagedTrackId = nextTrack.id;
      state.stagedSpec = spec;
      applyPlaybackRateToDeck(st);
      st.src = url;
      if (typeof st.load === 'function') st.load();
    }

    function promoteStagedDeck(fadeDuration = 0) {
      const st = stagingDeck();
      const outgoing = activeDeck();
      if (!st || state.stagedNextIndex < 0) return false;
      const nextIdx = state.stagedNextIndex;
      const nextTrack = state.queue[nextIdx];
      if (!nextTrack || nextTrack.id !== state.stagedTrackId) return false;

      const prevIdx = state.activeDeckIdx;
      const nextDeckIdx = 1 - prevIdx;
      const nextSpec = state.stagedSpec || resolveTrackStream(nextTrack, false);

      state.playNonce += 1;
      const nonce = state.playNonce;
      state.stagedNextIndex = -1;
      state.stagedTrackId = '';
      state.stagedSpec = null;

      pushHistory(currentTrack());
      state.index = nextIdx;
      state.activeDeckIdx = nextDeckIdx;
      state.streamSpec = nextSpec;
      state.isTranscoded = Boolean(nextSpec.isTranscoded);
      state.streamBaseOffset = 0;
      state.currentTime = 0;
      state.lastTickTime = 0;
      state.duration = Number(nextTrack.duration) || 0;
      state.scrobbledCurrent = false;
      state.playedSeconds = 0;
      state.decodeRetryCount = 0;
      state.loading = false;

      refreshDsp();
      dsp?.ensureResumed?.();

      if (fadeDuration > 0 && dsp?.scheduleCrossfade) {
        state.crossfading = true;
        dsp.scheduleCrossfade(prevIdx, fadeDuration);
        setTimeout(() => {
          if (state.activeDeckIdx === nextDeckIdx) {
            state.crossfading = false;
            detachElement(outgoing);
            drainAfterCrossfade();
          }
        }, Math.ceil(fadeDuration * 1000) + 120);
      } else {
        dsp?.setDeckGains?.(nextDeckIdx === 0 ? 1 : 0, nextDeckIdx === 1 ? 1 : 0);
        detachElement(outgoing);
      }

      const p = st.play();
      if (p && typeof p.catch === 'function') {
        p.catch(err => {
          if (nonce !== state.playNonce) return;
          if (err && err.name !== 'AbortError') {
            reportErr('Could not transition to next track.');
          }
        });
      }

      if (getUserPrefs().scrobbleEnabled !== false && client?.scrobble) {
        client.scrobble(nextTrack.id, false).catch(() => {});
      }
      syncMediaSession();
      scheduleQueueSave();
      maybePrefetchAutoRadio();
      notify();
      return true;
    }

    function checkTransitionWindow() {
      if (!state.playing || state.activeRadio || state.crossfading) return;
      const cur = currentTrack();
      const dur = state.duration || cur?.duration || 0;
      if (!cur || dur <= 0) return;

      const el = activeDeck();
      const pos = el ? (state.streamBaseOffset + (el.currentTime || 0)) : state.currentTime;
      const remaining = dur - pos;
      if (!Number.isFinite(remaining) || remaining < 0) return;

      const u = getUserPrefs();
      const rawFade = Number(u.crossfadeSec) || 0;
      const nextIdx = nextQueueIndex();
      const nextTrack = nextIdx >= 0 ? state.queue[nextIdx] : null;
      const albumProtected = Boolean(
        rawFade > 0
        && root.OctoPlayerDsp?.isConsecutiveAlbumTrack?.(cur, nextTrack, {
          shuffle: state.shuffle,
          albumGapless: u.albumGapless !== false,
        })
      );
      state.albumGaplessBypassed = albumProtected;

      const effectiveFade = (!albumProtected && rawFade > 0 && nextTrack && hasDualDeck)
        ? Math.min(rawFade, Math.floor(dur / 3), Math.floor((Number(nextTrack.duration) || dur) / 3))
        : 0;

      const stageWindow = state.isTranscoded ? Math.max(5, effectiveFade + 2) : Math.max(10, effectiveFade + 4);
      if (remaining <= stageWindow && nextTrack) {
        stageNextTrackIfReady();
      }
      if (remaining <= Math.max(1.5, effectiveFade + 0.5) && nextTrack && hasDualDeck) {
        precisionTimer.start();
      } else {
        precisionTimer.stop();
      }

      // Check Sleep Timer End-of-Track / End-of-Album before triggering pre-roll transition!
      if (state.sleepMode === 'endOfTrack') return;
      if (state.sleepMode === 'endOfAlbum' && nextTrack && nextTrack.albumId !== cur.albumId) return;

      if (effectiveFade > 0 && remaining <= effectiveFade && state.stagedNextIndex === nextIdx) {
        precisionTimer.stop();
        promoteStagedDeck(effectiveFade);
      } else if (u.gapless && effectiveFade === 0 && remaining <= 0.045 && state.stagedNextIndex === nextIdx) {
        precisionTimer.stop();
        promoteStagedDeck(0);
      }
    }

    const precisionTimer = createPrecisionTimer(checkTransitionWindow);

    async function maybePrefetchAutoRadio() {
      const u = getUserPrefs();
      if (!u.autoRadio || state.repeat !== 'off' || state.activeRadio || state.autoRadioFetching || state.radioRetuning) return;
      if (state.queue.length === 0 || state.index < state.queue.length - 1) return;
      const seedTrack = currentTrack();
      if (!seedTrack || autoRadioDoneForId === seedTrack.id) return;

      const mix = root.OctoRadioMix;
      const override = state.radioSession?.overridePercent ?? null;
      const effective = radioShare(mix, u.radioDiscoveryPercent ?? 50, override);
      const requestCount = effective >= 50 ? 50 : 24;
      const startNonce = state.playNonce;
      const startGen = radioGeneration;
      const startSessionId = state.radioSession?.id ?? null;

      state.autoRadioFetching = true;
      try {
        let candidates = [];
        let answered = true;
        if (typeof client?.getSimilarSongs2 === 'function') {
          candidates = await client.getSimilarSongs2(seedTrack.id, requestCount, { discoveryPercent: discoveryAsk(effective) }).catch(() => {
            answered = false;
            return [];
          });
        }
        if (!candidates.length && effective < 100 && typeof client?.getRandomSongs === 'function') {
          candidates = await client.getRandomSongs(16).catch(() => []);
        }
        if (
          state.playNonce !== startNonce
          || radioGeneration !== startGen
          || (state.radioSession?.id ?? null) !== startSessionId
          || currentTrack()?.id !== seedTrack.id
          || state.index < state.queue.length - 1
          || state.activeRadio
        ) {
          return;
        }
        autoRadioDoneForId = seedTrack.id;

        const seen = new Set([
          ...state.queue.slice(-30).map(t => t.id),
          ...state.history.slice(0, 20).map(t => t.id),
        ]);
        const buckets = mix
          ? mix.splitCandidateBuckets(candidates, state.radioSession?.cache || null)
          : { libraryPool: candidates, outsidePool: [] };
        const beforeOutside = mix ? state.queue.slice(-30).map(mix.isOutsideTrack) : [];
        const picked = mix
          ? mix.mixRadio({
            libraryPool: buckets.libraryPool,
            outsidePool: buckets.outsidePool,
            discoveryPercent: effective,
            count: 12,
            excludeIds: seen,
            beforeOutside,
            lastArtist: seedTrack.artist || '',
          })
          : candidates.filter(s => s && s.id && !seen.has(s.id)).slice(0, 12);

        const outsideCount = mix ? picked.filter(mix.isOutsideTrack).length : 0;
        const notice = mix ? mix.radioShortfallNotice(effective, picked.length, 12, outsideCount) : null;
        const nextCache = {
          ...buckets,
          libraryFetched: Boolean(state.radioSession?.cache?.libraryFetched || (answered && effective < 100)),
          outsideFetchedAt: Math.max(Number(state.radioSession?.cache?.outsideFetchedAt) || 0, answered ? effective : 0),
          outsideFetchedHigh: Boolean(state.radioSession?.cache?.outsideFetchedHigh || (answered && effective >= 50)),
          outsideFetchedPure: Boolean(state.radioSession?.cache?.outsideFetchedPure || (answered && effective === 100)),
        };
        if (!state.radioSession) {
          nextRadioSessionId += 1;
          state.radioSession = {
            id: nextRadioSessionId,
            kind: 'autoplayRadio',
            sourceName: 'Auto-Radio',
            seedTrack,
            similarSeedId: seedTrack.id,
            overridePercent: override,
            appliedPercent: effective,
            notice,
            cache: nextCache,
          };
        } else {
          state.radioSession.seedTrack = seedTrack;
          state.radioSession.similarSeedId = seedTrack.id;
          state.radioSession.notice = notice;
          state.radioSession.appliedPercent = effective;
          state.radioSession.cache = nextCache;
        }

        const sessionId = state.radioSession.id;
        if (picked.length > 0) {
          const tagged = picked.map(t => ({ ...t, autoRadio: true, userQueued: false, radioSessionId: sessionId }));
          state.queue.push(...tagged);
          if (state.originalQueue.length > 0) {
            state.originalQueue.push(...tagged.map(t => ({ ...t })));
          }
          scheduleQueueSave();
        }
        notify();
      } finally {
        state.autoRadioFetching = false;
      }
    }

    function loadCurrent(autoplay = true, { startAt = 0, forceFallback = false, preserveScrobble = false } = {}) {
      loads += 1;
      clearPendingMeta();
      precisionTimer.stop();
      clearStagedDeck();
      const deck = activeDeck();
      const track = currentTrack();
      if (!track || !deck) {
        state.playing = false;
        state.loading = false;
        notify();
        return;
      }
      if (radioEl && radioEl !== deck) detachElement(radioEl);
      state.activeRadio = null;
      state.albumGaplessBypassed = false;
      if (!preserveScrobble) {
        state.scrobbledCurrent = false;
        state.playedSeconds = 0;
        state.decodeRetryCount = 0;
      }
      state.playNonce += 1;
      state.deckFailed = false;
      const nonce = state.playNonce;
      const clampedStart = Math.max(0, Number(startAt) || 0);
      state.duration = Number(track.duration) || 0;
      state.pendingResumeTime = 0;

      const spec = resolveTrackStream(track, forceFallback);
      state.streamSpec = spec;
      state.isTranscoded = Boolean(spec.isTranscoded);
      state.streamBaseOffset = state.isTranscoded ? Math.floor(clampedStart) : 0;
      state.currentTime = clampedStart;
      state.lastTickTime = clampedStart;
      state.loading = autoplay;

      refreshDsp();
      dsp?.setDeckGains?.(state.activeDeckIdx === 0 ? 1 : 0, state.activeDeckIdx === 1 ? 1 : 0);
      if (autoplay) dsp?.ensureResumed?.();

      const streamOpts = (state.isTranscoded && clampedStart > 0)
        ? { timeOffset: Math.floor(clampedStart), track, forceFallback }
        : (forceFallback || track ? { track, forceFallback } : null);
      const url = streamOpts ? client.streamUrl(track.id, streamOpts) : client.streamUrl(track.id);
      deck.src = url;
      applyPlaybackRateToDeck(deck);
      if (typeof deck.load === 'function') deck.load();

      if (!state.isTranscoded && clampedStart > 0 && typeof deck.addEventListener === 'function') {
        const onMeta = () => {
          clearPendingMeta();
          if (nonce !== state.playNonce) return;
          try {
            deck.currentTime = clampedStart;
            state.currentTime = clampedStart;
            state.lastTickTime = clampedStart;
          } catch { /* ignore */ }
        };
        pendingMeta = { deck, fn: onMeta };
        deck.addEventListener('loadedmetadata', onMeta);
      }

      syncMediaSession();
      notify();

      if (autoplay) {
        const playPromise = deck.play();
        if (playPromise && typeof playPromise.then === 'function') {
          playPromise.then(() => {
            if (nonce !== state.playNonce) return;
            state.loading = false;
            notify();
          }).catch(err => {
            if (nonce !== state.playNonce) return;
            state.loading = false;
            state.playing = false;
            const deferExternalUnsupported = isExternalTrack(track) && err?.name === 'NotSupportedError';
            if (err && err.name !== 'AbortError' && !deferExternalUnsupported && !reportBlocked(err)) {
              reportErr('Could not start playback. Check your connection or audio format.');
            }
            notify();
          });
        }
        if (!preserveScrobble && getUserPrefs().scrobbleEnabled !== false && client?.scrobble) {
          client.scrobble(track.id, false).catch(() => {});
        }
      }
      scheduleQueueSave();
      maybePrefetchAutoRadio();
    }

    function playTracks(tracks, startIndex = 0, { keepRadioSession = false } = {}) {
      if (!Array.isArray(tracks) || tracks.length === 0) return;
      if (!keepRadioSession) clearRadioSession();
      pushHistory(currentTrack());
      state.activeRadio = null;
      const clean = tracks.map(t => ({ ...t }));
      const safeIdx = Math.max(0, Math.min(startIndex, clean.length - 1));
      state.originalQueue = clean.map(t => ({ ...t }));
      if (state.shuffle) {
        const order = shuffledOrder(clean.length, safeIdx);
        state.queue = order.map(i => clean[i]);
        state.index = 0;
      } else {
        state.queue = clean;
        state.index = safeIdx;
      }
      loadCurrent(true);
    }

    function playNext(track) {
      if (!track) return;
      const marked = { ...track, userQueued: true, autoRadio: false, radioSessionId: null };
      if (state.queue.length === 0) {
        playTracks([marked], 0);
        return;
      }
      clearStagedDeck();
      const insertAt = Math.min(state.queue.length, Math.max(0, state.index + 1));
      state.queue.splice(insertAt, 0, marked);
      if (state.originalQueue.length > 0) {
        state.originalQueue.push({ ...marked });
      }
      scheduleQueueSave();
      notify();
    }

    function enqueue(tracks) {
      const list = Array.isArray(tracks) ? tracks : [tracks];
      const valid = list.filter(Boolean).map(t => ({ ...t, userQueued: true, autoRadio: false, radioSessionId: null }));
      if (!valid.length) return;
      if (state.queue.length === 0) {
        playTracks(valid, 0);
        return;
      }
      clearStagedDeck();
      state.queue.push(...valid);
      if (state.originalQueue.length > 0) {
        state.originalQueue.push(...valid.map(t => ({ ...t })));
      }
      scheduleQueueSave();
      notify();
    }

    function replaceUpcomingRadio(replacement, { sessionId, kind, gen = radioGeneration }) {
      const applySplice = () => {
        if (gen !== radioGeneration || !state.radioSession || state.radioSession.id !== sessionId) return;
        if (state.index < 0 || state.index >= state.queue.length) return;
        const mix = root.OctoRadioMix;
        const isReplaceable = t => Boolean(
          t && !t.userQueued && (
            t.radioSessionId === sessionId
            || (kind === 'autoplayRadio' && t.autoRadio === true)
          )
        );
        const prevNextIdx = nextQueueIndex();
        const prevNextId = prevNextIdx >= 0 ? state.queue[prevNextIdx]?.id : '';
        const wasAtEndPaused = !state.playing && state.index === state.queue.length - 1;
        const upcoming = state.queue.slice(state.index + 1);
        const part = mix
          ? mix.partitionUpcomingForRetune(upcoming, isReplaceable)
          : { leadingPinned: [], replaceable: upcoming, trailingPinned: [] };
        const tagged = (replacement || []).map(t => ({
          ...t,
          userQueued: false,
          radioSessionId: sessionId,
          autoRadio: kind === 'autoplayRadio',
        }));
        const head = state.queue.slice(0, state.index + 1);
        state.queue = [...head, ...part.leadingPinned, ...tagged, ...part.trailingPinned];
        settleRadioSplice(prevNextId, wasAtEndPaused, tagged.length);
      };
      runWhenNotCrossfading(applySplice);
    }

    function appendRadio(more, { sessionId, gen }) {
      runWhenNotCrossfading(() => {
        if (gen !== radioGeneration || !state.radioSession || state.radioSession.id !== sessionId) return;
        if (state.index < 0 || state.index >= state.queue.length) return;
        const tagged = (more || []).map(t => ({ ...t, userQueued: false, radioSessionId: sessionId, autoRadio: false }));
        let at = state.queue.length - 1;
        for (let i = state.queue.length - 1; i > state.index; i -= 1) {
          if (!state.queue[i]?.userQueued && state.queue[i]?.radioSessionId === sessionId) {
            at = i;
            break;
          }
        }
        const prevNextIdx = nextQueueIndex();
        const prevNextId = prevNextIdx >= 0 ? state.queue[prevNextIdx]?.id : '';
        const wasAtEndPaused = !state.playing && state.index === state.queue.length - 1;
        state.queue.splice(at + 1, 0, ...tagged);
        settleRadioSplice(prevNextId, wasAtEndPaused, tagged.length);
      });
    }

    function settleRadioSplice(prevNextId, wasAtEndPaused, added) {
      if (state.originalQueue.length > 0) {
        state.originalQueue = state.queue.map(t => ({ ...t }));
      }
      const newNextIdx = nextQueueIndex();
      const newNextId = newNextIdx >= 0 ? state.queue[newNextIdx]?.id : '';
      if (!state.crossfading && prevNextId !== newNextId) {
        if (state.stagedNextIndex >= 0) clearStagedDeck();
        checkTransitionWindow();
      }
      scheduleQueueSave();
      const curDur = state.duration || currentTrack()?.duration || 0;
      if (wasAtEndPaused && added > 0 && curDur > 0 && state.currentTime >= curDur - 0.5) {
        next(false);
        return;
      }
      notify();
    }

    async function startSongRadio({ seed, similarSeedId = '', sourceName = '', overridePercent = null, count = 30, progressive = false } = {}) {
      if (!seed || !seed.id) return null;
      const mix = root.OctoRadioMix;
      const u = getUserPrefs();
      const defPct = u.radioDiscoveryPercent ?? 50;
      const clampedOverride = (overridePercent !== null && overridePercent !== undefined)
        ? (mix ? mix.clampDiscoveryPercent(overridePercent) : Number(overridePercent))
        : null;
      const effective = radioShare(mix, defPct, clampedOverride);
      const title = sourceName || `${seed.title || 'Song'} radio`;
      const querySeedId = similarSeedId || seed.id;

      clearRadioSession();
      nextRadioSessionId += 1;
      const sessionId = nextRadioSessionId;
      const gen = radioGeneration;
      state.radioSession = {
        id: sessionId,
        kind: 'explicitRadio',
        sourceName: title,
        seedTrack: { ...seed },
        similarSeedId: querySeedId,
        overridePercent: clampedOverride !== null && clampedOverride !== defPct ? clampedOverride : null,
        appliedPercent: effective,
        notice: null,
        cache: {
          libraryPool: [],
          outsidePool: [],
          libraryFetched: false,
          outsideFetchedAt: 0,
          outsideFetchedHigh: false,
          outsideFetchedPure: false,
        },
      };
      state.radioRetuning = true;
      playTracks([{ ...seed, userQueued: false, radioSessionId: sessionId }], 0, { keepRadioSession: true });

      const abort = typeof AbortController === 'function' ? new AbortController() : null;
      radioFollowUpAbort = abort;
      const sameRadio = () => gen === radioGeneration && state.radioSession?.id === sessionId;
      const mixPart = (raw, want, sent) => {
        const buckets = mix
          ? mix.splitCandidateBuckets(raw)
          : { libraryPool: raw, outsidePool: [] };
        const exclude = new Set([seed.id, ...sent.map(t => t.id)]);
        const last = sent.length ? sent[sent.length - 1] : seed;
        const picked = mix
          ? mix.mixRadio({
            libraryPool: buckets.libraryPool,
            outsidePool: buckets.outsidePool,
            discoveryPercent: effective,
            count: want,
            excludeIds: exclude,
            beforeOutside: [seed, ...sent].map(mix.isOutsideTrack),
            lastArtist: last.artist || '',
          })
          : raw.filter(t => t && t.id && !exclude.has(t.id)).slice(0, want);
        return { buckets, picked };
      };

      try {
        const requestCount = effective >= 50 ? 100 : 50;
        let firstRaw = [];
        let sent = [];
        let rest = [];
        let answered = true;
        const failed = () => {
          answered = false;
          return [];
        };
        if (typeof client?.radioInParts === 'function') {
          rest = await client.radioInParts(querySeedId, requestCount, {
            discoveryPercent: discoveryAsk(effective),
            progressive,
            signal: abort?.signal || null,
            first: (songs, partial) => {
              firstRaw = songs;
              if (!partial || !sameRadio()) return;
              sent = mixPart(songs, mix ? mix.firstRadioPicks(count) : Math.min(count, 10), []).picked;
              if (sent.length > 0) replaceUpcomingRadio(sent, { sessionId, kind: 'explicitRadio', gen });
            },
          }).catch(failed);
        } else if (typeof client?.getSimilarSongs2 === 'function') {
          firstRaw = await client.getSimilarSongs2(querySeedId, requestCount, { discoveryPercent: discoveryAsk(effective) }).catch(failed);
        }
        if (radioFollowUpAbort === abort) radioFollowUpAbort = null;
        if (!sameRadio()) return null;

        const { buckets, picked: more } = mixPart([...firstRaw, ...rest], count - sent.length, sent);
        const picked = [...sent, ...more];

        const outsideCount = mix ? picked.filter(mix.isOutsideTrack).length : 0;
        const notice = mix ? mix.radioShortfallNotice(effective, picked.length, count, outsideCount) : null;
        state.radioSession.cache = {
          ...buckets,
          libraryFetched: answered && effective < 100,
          outsideFetchedAt: answered ? effective : 0,
          outsideFetchedHigh: answered && effective >= 50,
          outsideFetchedPure: answered && effective === 100,
        };
        state.radioSession.notice = notice;
        state.radioRetuning = false;

        if (more.length > 0 && sent.length > 0) {
          appendRadio(more, { sessionId, gen });
        } else if (more.length > 0) {
          replaceUpcomingRadio(more, { sessionId, kind: 'explicitRadio', gen });
        } else {
          notify();
        }
        return { sessionId, pickedCount: picked.length, effectivePercent: effective, notice };
      } catch {
        if (gen === radioGeneration) {
          state.radioRetuning = false;
          notify();
        }
        return null;
      }
    }

    async function retuneRadioSession(rawPercent, { clearOverride = false } = {}) {
      if (!state.radioSession) return null;
      const mix = root.OctoRadioMix;
      const u = getUserPrefs();
      const defPct = u.radioDiscoveryPercent ?? 50;
      const target = mix
        ? mix.clampDiscoveryPercent(rawPercent)
        : (Number.isFinite(Number(rawPercent)) ? Math.max(0, Math.min(100, Math.round(Number(rawPercent)))) : 50);
      const effective = discoveryOffered()
        ? (mix ? mix.effectiveDiscoveryPercent(defPct, clearOverride ? null : target) : target)
        : 0;
      let outsideFailed = false;
      let libraryFailed = false;

      radioGeneration += 1;
      const gen = radioGeneration;
      const session = state.radioSession;
      const sessionId = session.id;
      const previousOverride = session.overridePercent ?? null;
      const appliedBefore = session.appliedPercent ?? (mix ? mix.effectiveDiscoveryPercent(defPct, previousOverride) : defPct);
      const keepsQueue = picked => Boolean(mix) && mix.retuneKeepsQueue(outsideFailed, libraryFailed, picked, effective === 0);
      const keepQueue = cache => {
        session.overridePercent = mix.overrideAfterFailedRetune(previousOverride, getUserPrefs().radioDiscoveryPercent ?? 50, appliedBefore);
        session.cache = cache;
        session.retuneNotice = mix.retuneFailedNotice(appliedBefore);
        state.radioRetuning = false;
        notify();
        return { sessionId, pickedCount: 0, effectivePercent: appliedBefore, notice: session.retuneNotice };
      };
      session.retuneNotice = null;
      session.overridePercent = (clearOverride || target === defPct) ? null : target;
      autoRadioDoneForId = '';

      const head = state.queue.slice(0, Math.max(0, state.index + 1));
      const upcoming = state.queue.slice(Math.max(0, state.index + 1));
      const isReplaceable = t => Boolean(
        t && !t.userQueued && (
          t.radioSessionId === sessionId
          || (session.kind === 'autoplayRadio' && t.autoRadio === true)
        )
      );
      const part = mix
        ? mix.partitionUpcomingForRetune(upcoming, isReplaceable)
        : { leadingPinned: [], replaceable: upcoming, trailingPinned: [] };
      const exclude = new Set([
        ...head.map(t => t.id),
        ...part.leadingPinned.map(t => t.id),
        ...part.trailingPinned.map(t => t.id),
        ...(state.history || []).slice(0, 20).map(t => t.id),
      ]);

      const targetCount = session.kind === 'autoplayRadio' ? 12 : 30;
      const cache = session.cache || {
        libraryPool: [], outsidePool: [], libraryFetched: false, outsideFetchedAt: 0, outsideFetchedHigh: false, outsideFetchedPure: false,
      };
      const unexcludedLibraryCount = cache.libraryPool.filter(t => t && t.id && !exclude.has(t.id)).length;
      const needOutsideFetch = (
        (effective === 100 && !cache.outsideFetchedPure)
        || (effective >= 50 && !cache.outsideFetchedHigh)
        || (effective > 0 && cache.outsidePool.length === 0 && !cache.outsideFetchedHigh)
      );
      const desiredLib = Math.ceil(targetCount * (100 - effective) / 100);
      const needLibraryFetch = effective < 100 && !cache.libraryFetched && unexcludedLibraryCount < desiredLib;

      state.radioRetuning = needOutsideFetch || needLibraryFetch;
      notify();

      let nextCache = {
        libraryPool: cache.libraryPool.slice(),
        outsidePool: cache.outsidePool.slice(),
        libraryFetched: Boolean(cache.libraryFetched),
        outsideFetchedAt: Number(cache.outsideFetchedAt) || 0,
        outsideFetchedHigh: Boolean(cache.outsideFetchedHigh),
        outsideFetchedPure: Boolean(cache.outsideFetchedPure),
      };

      const querySeedId = session.similarSeedId || session.seedTrack?.id || '';
      if (needOutsideFetch && querySeedId && typeof client?.getSimilarSongs2 === 'function') {
        const requestCount = effective >= 50 ? 100 : 50;
        const fetched = await client.getSimilarSongs2(querySeedId, requestCount, { discoveryPercent: discoveryAsk(effective) }).catch(() => {
          outsideFailed = true;
          return [];
        });
        if (gen !== radioGeneration || state.radioSession?.id !== sessionId) return null;
        if (outsideFailed && keepsQueue(0)) return keepQueue(cache);
        const merged = mix ? mix.splitCandidateBuckets(fetched, nextCache) : nextCache;
        nextCache = {
          ...nextCache,
          ...merged,
          libraryFetched: Boolean(nextCache.libraryFetched || effective < 100),
          outsideFetchedAt: Math.max(nextCache.outsideFetchedAt, effective),
          outsideFetchedHigh: Boolean(nextCache.outsideFetchedHigh || effective >= 50),
          outsideFetchedPure: Boolean(nextCache.outsideFetchedPure || effective === 100),
        };
      }

      if (needLibraryFetch && querySeedId && typeof client?.getSimilarSongs2 === 'function') {
        const fetchedLib = await client.getSimilarSongs2(querySeedId, 50, { discoveryPercent: discoveryAsk(0) }).catch(() => {
          libraryFailed = true;
          return [];
        });
        if (gen !== radioGeneration || state.radioSession?.id !== sessionId) return null;
        const mergedLib = mix ? mix.splitCandidateBuckets(fetchedLib, nextCache) : nextCache;
        nextCache = { ...nextCache, ...mergedLib, libraryFetched: !libraryFailed };

        const nowLibCount = nextCache.libraryPool.filter(t => t && t.id && !exclude.has(t.id)).length;
        const seedGenre = String(session.seedTrack?.genre || '').trim();
        if (nowLibCount < desiredLib && seedGenre && typeof client?.getSongsByGenre === 'function') {
          const byGenre = await client.getSongsByGenre(seedGenre, 50).catch(() => []);
          if (gen !== radioGeneration || state.radioSession?.id !== sessionId) return null;
          const mergedGenre = mix ? mix.splitCandidateBuckets(byGenre, nextCache) : nextCache;
          nextCache = { ...nextCache, ...mergedGenre };
        }
      }

      if (gen !== radioGeneration || state.radioSession?.id !== sessionId) return null;
      const beforeOutside = mix ? head.slice(-30).map(mix.isOutsideTrack) : [];
      const curArtist = head.length > 0 ? (head[head.length - 1]?.artist || '') : '';
      const picked = mix
        ? mix.mixRadio({
          libraryPool: nextCache.libraryPool,
          outsidePool: nextCache.outsidePool,
          discoveryPercent: effective,
          count: targetCount,
          excludeIds: exclude,
          beforeOutside,
          lastArtist: curArtist,
        })
        : [];
      if (keepsQueue(picked.length)) return keepQueue(nextCache);
      const outsideCount = mix ? picked.filter(mix.isOutsideTrack).length : 0;
      const notice = mix ? mix.radioShortfallNotice(effective, picked.length, targetCount, outsideCount) : null;
      session.cache = nextCache;
      session.notice = notice;
      session.appliedPercent = effective;
      state.radioRetuning = false;

      replaceUpcomingRadio(picked, { sessionId, kind: session.kind, gen });
      return { sessionId, pickedCount: picked.length, effectivePercent: effective, notice };
    }

    function saveRadioSessionAsDefault() {
      if (!state.radioSession || !prefs?.setUser) return null;
      const mix = root.OctoRadioMix;
      const pct = mix
        ? mix.effectiveDiscoveryPercent(getUserPrefs().radioDiscoveryPercent ?? 50, state.radioSession.overridePercent)
        : 50;
      state.radioSession.overridePercent = null;
      lastObservedDiscoveryPercent = pct;
      prefs.setUser({ radioDiscoveryPercent: pct });
      notify();
      return pct;
    }

    function applyGlobalRadioDefaultNow() {
      if (!state.radioSession) return Promise.resolve(null);
      const def = getUserPrefs().radioDiscoveryPercent ?? 50;
      return retuneRadioSession(def, { clearOverride: true });
    }

    function moveTrack(fromIdx, toIdx) {
      if (
        fromIdx < 0 || fromIdx >= state.queue.length
        || toIdx < 0 || toIdx >= state.queue.length
        || fromIdx === toIdx
      ) return;
      clearStagedDeck();
      const [moved] = state.queue.splice(fromIdx, 1);
      state.queue.splice(toIdx, 0, moved);
      if (state.index === fromIdx) {
        state.index = toIdx;
      } else if (fromIdx < state.index && toIdx >= state.index) {
        state.index -= 1;
      } else if (fromIdx > state.index && toIdx <= state.index) {
        state.index += 1;
      }
      scheduleQueueSave();
      notify();
    }

    function removeAt(idx) {
      if (idx < 0 || idx >= state.queue.length) return;
      clearStagedDeck();
      const wasCurrent = idx === state.index;
      state.queue.splice(idx, 1);
      if (state.queue.length === 0) {
        clearRadioSession();
        state.originalQueue = [];
        state.index = -1;
        state.playing = false;
        state.loading = false;
        detachAllAudio();
      } else if (wasCurrent) {
        state.index = Math.min(idx, state.queue.length - 1);
        loadCurrent(state.playing);
      } else if (idx < state.index) {
        state.index -= 1;
      }
      scheduleQueueSave();
      notify();
    }

    function clearUpcoming() {
      if (state.index < 0 || state.index >= state.queue.length - 1) return;
      clearStagedDeck();
      state.queue = state.queue.slice(0, state.index + 1);
      scheduleQueueSave();
      notify();
    }

    function emptyQueue() {
      clearRadioSession();
      state.queue = [];
      state.originalQueue = [];
      state.index = -1;
      state.activeRadio = null;
      state.playing = false;
      state.loading = false;
      state.currentTime = 0;
      state.duration = 0;
      state.streamBaseOffset = 0;
      state.pendingResumeTime = 0;
      detachAllAudio();
    }

    function clearQueue() {
      emptyQueue();
      scheduleQueueSave();
      notify();
    }

    function dropQueue() {
      if (saveQueueTimer) clearTimeout(saveQueueTimer);
      saveQueueTimer = null;
      owedSince = 0;
      emptyQueue();
      notify();
    }

    function adoptQueue(tracks, index, { startAt = 0, play: autoplay = true, shuffle = false, repeat = 'off' } = {}) {
      if (!Array.isArray(tracks) || tracks.length === 0) return;
      clearRadioSession();
      pushHistory(currentTrack());
      state.activeRadio = null;
      state.queue = tracks.map(t => ({ ...t }));
      state.originalQueue = state.queue.map(t => ({ ...t }));
      state.index = Math.max(0, Math.min(Number(index) || 0, state.queue.length - 1));
      state.shuffle = Boolean(shuffle);
      state.repeat = ['off', 'all', 'one'].includes(repeat) ? repeat : 'off';
      loadCurrent(autoplay, { startAt: Math.max(0, Number(startAt) || 0) });
      if (!autoplay) state.pendingResumeTime = Math.max(0, Number(startAt) || 0);
    }

    function setShuffle(enabled) {
      if (Boolean(enabled) !== state.shuffle) toggleShuffle();
    }

    function setRepeat(mode) {
      if (!['off', 'all', 'one'].includes(mode) || mode === state.repeat) return;
      clearStagedDeck();
      state.repeat = mode;
      notify();
    }

    function jumpTo(idx) {
      if (idx < 0 || idx >= state.queue.length) return;
      pushHistory(currentTrack());
      state.index = idx;
      loadCurrent(true);
    }

    function next(fromEnded = false) {
      if (state.activeRadio || state.queue.length === 0) return;
      const cur = currentTrack();
      if (fromEnded && state.sleepMode === 'endOfTrack') {
        setSleepTimer('off');
        pause();
        return;
      }
      if (fromEnded && state.repeat === 'one') {
        seek(0);
        state.scrobbledCurrent = false;
        state.playedSeconds = 0;
        activeDeck()?.play?.()?.catch?.(() => {});
        return;
      }
      const nextIdx = nextQueueIndex();
      if (fromEnded && state.sleepMode === 'endOfAlbum') {
        const nextTrack = nextIdx >= 0 ? state.queue[nextIdx] : null;
        if (!nextTrack || nextTrack.albumId !== cur?.albumId) {
          setSleepTimer('off');
          pause();
          return;
        }
      }
      if (fromEnded && nextIdx >= 0 && state.stagedNextIndex === nextIdx && promoteStagedDeck(0)) {
        return;
      }
      if (state.index + 1 < state.queue.length) {
        pushHistory(cur);
        state.index += 1;
        loadCurrent(true);
      } else if (state.repeat === 'all') {
        pushHistory(cur);
        state.index = 0;
        loadCurrent(true);
      } else if (fromEnded && getUserPrefs().autoRadio) {
        maybePrefetchAutoRadio().then(() => {
          if (state.index + 1 < state.queue.length) {
            pushHistory(cur);
            state.index += 1;
            loadCurrent(true);
          } else {
            state.playing = false;
            notify();
          }
        });
      } else {
        state.playing = false;
        notify();
      }
    }

    function prev() {
      if (state.activeRadio || state.queue.length === 0) return;
      if (state.currentTime > 4) {
        seek(0);
        return;
      }
      if (state.index > 0) {
        state.index -= 1;
        loadCurrent(true);
      } else if (state.repeat === 'all') {
        state.index = state.queue.length - 1;
        loadCurrent(true);
      } else {
        seek(0);
      }
    }

    function play() {
      const targetEl = state.activeRadio ? radioEl : activeDeck();
      if (!targetEl) return;
      if (!currentTrack() && !state.activeRadio) return;
      dsp?.ensureResumed?.();
      if (state.activeRadio && (state.radioFailed || !radioHeard)) {
        playRadio(state.activeRadio);
        return;
      }
      if ((!targetEl.src || state.deckFailed) && currentTrack()) {
        const resumeAt = state.deckFailed ? state.currentTime : state.pendingResumeTime;
        loadCurrent(true, { startAt: resumeAt });
        return;
      }
      const nonce = state.playNonce;
      const p = targetEl.play();
      if (p && typeof p.catch === 'function') {
        p.catch(err => {
          if (nonce !== state.playNonce) return;
          state.loading = false;
          state.playing = false;
          if (err && err.name !== 'AbortError' && !reportBlocked(err)) {
            reportErr('Could not resume playback.');
          }
          notify();
        });
      }
    }

    function pause() {
      const targetEl = state.activeRadio ? radioEl : activeDeck();
      if (!targetEl) return;
      precisionTimer.stop();
      if (!targetEl.paused) targetEl.pause();
    }

    function togglePlay() {
      const targetEl = state.activeRadio ? radioEl : activeDeck();
      if (!targetEl) return;
      if (!currentTrack() && !state.activeRadio) return;
      if (targetEl.paused) play();
      else pause();
    }

    function seek(seconds) {
      const deck = activeDeck();
      if (!deck || state.activeRadio) return;
      clearStagedDeck();
      const dur = state.duration || currentTrack()?.duration || 0;
      const target = Math.max(0, dur > 0 ? Math.min(seconds, dur) : Math.max(0, seconds));
      if (state.isTranscoded && currentTrack()) {
        const wasPlaying = state.playing || !deck.paused;
        loadCurrent(wasPlaying, { startAt: target, preserveScrobble: true });
        return;
      }
      deck.currentTime = target;
      state.currentTime = target;
      state.lastTickTime = target;
      syncMediaSession();
      notifyTick();
    }

    function toggleShuffle() {
      clearStagedDeck();
      const cur = currentTrack();
      state.shuffle = !state.shuffle;
      if (state.shuffle) {
        if (state.queue.length > 0 && state.originalQueue.length === 0) {
          state.originalQueue = state.queue.map(t => ({ ...t }));
        }
        if (state.queue.length > 1) {
          const order = shuffledOrder(state.queue.length, state.index);
          state.queue = order.map(i => state.queue[i]);
          state.index = 0;
          scheduleQueueSave();
        }
      } else if (state.originalQueue.length > 0) {
        const restored = state.originalQueue.map(t => ({ ...t }));
        const foundIdx = cur ? restored.findIndex(t => t.id === cur.id) : 0;
        state.queue = restored;
        state.index = foundIdx >= 0 ? foundIdx : Math.min(state.index, restored.length - 1);
        scheduleQueueSave();
      }
      refreshDsp();
      notify();
    }

    function cycleRepeat() {
      clearStagedDeck();
      state.repeat = state.repeat === 'off' ? 'all' : state.repeat === 'all' ? 'one' : 'off';
      notify();
    }

    function setVolume(vol) {
      const clamped = Math.max(0, Math.min(1, Number(vol)));
      state.volume = clamped;
      if (clamped > 0) state.lastNonZeroVolume = clamped;
      state.muted = clamped === 0;
      applyAudioVolume();
      if (storage) {
        try { storage.setItem(VOLUME_KEY, String(clamped)); } catch { /* ignore */ }
      }
      notify();
    }

    function toggleMute() {
      if (state.muted) {
        state.muted = false;
        if (state.volume === 0) {
          state.volume = state.lastNonZeroVolume || 0.5;
          if (storage) {
            try { storage.setItem(VOLUME_KEY, String(state.volume)); } catch { /* ignore */ }
          }
        }
      } else {
        state.muted = true;
      }
      applyAudioVolume();
      notify();
    }

    function setSleepTimerUntil(endsAtMs) {
      const endsAt = Number(endsAtMs) || 0;
      if (endsAt <= Date.now()) return;
      setSleepTimer('15m');
      state.sleepMode = 'custom';
      state.sleepEndsAt = endsAt;
      notify();
    }

    function setPlaybackRate(rate) {
      const clamped = Math.max(0.75, Math.min(2.0, Number(rate) || 1.0));
      state.playbackRate = clamped;
      for (const el of decks) applyPlaybackRateToDeck(el);
      prefs?.setUser?.({ playbackRate: clamped });
      syncMediaSession();
      notify();
    }

    function setSleepTimer(mode) {
      if (sleepTickTimer) {
        clearInterval(sleepTickTimer);
        sleepTickTimer = null;
      }
      dsp?.setSleepGain?.(1.0);
      applyAudioVolume();
      const minsMap = { '15m': 15, '30m': 30, '45m': 45, '60m': 60 };
      if (mode in minsMap) {
        state.sleepMode = mode;
        state.sleepEndsAt = Date.now() + minsMap[mode] * 60 * 1000;
        sleepTickTimer = setInterval(() => {
          const remMs = state.sleepEndsAt - Date.now();
          if (remMs <= 0) {
            setSleepTimer('off');
            pause();
            return;
          }
          // Gentle 10-second fade-out before pausing.
          if (remMs <= 10000) {
            const frac = Math.max(0.01, remMs / 10000);
            if (dsp?.isAttached?.()) {
              dsp.setSleepGain(frac);
            } else {
              const baseGain = state.muted ? 0 : Math.pow(state.volume, 1.5);
              const el = activeDeck();
              if (el) el.volume = baseGain * frac;
            }
          }
          notifyTick();
        }, 1000);
      } else if (mode === 'endOfTrack' || mode === 'endOfAlbum') {
        state.sleepMode = mode;
        state.sleepEndsAt = 0;
      } else {
        state.sleepMode = 'off';
        state.sleepEndsAt = 0;
      }
      notify();
    }

    async function setOutputDevice(deviceId, label = 'System Default') {
      const id = deviceId || 'default';
      state.outputLabel = label || 'System Default';
      for (const el of decks) {
        if (el && typeof el.setSinkId === 'function') {
          try { await el.setSinkId(id === 'default' ? '' : id); } catch { /* ignore */ }
        }
      }
      if (radioEl && !decks.includes(radioEl) && typeof radioEl.setSinkId === 'function') {
        try { await radioEl.setSinkId(id === 'default' ? '' : id); } catch { /* ignore */ }
      }
      await dsp?.setSinkId?.(id);
      prefs?.setDevice?.({ sinkId: id });
      notify();
    }

    function setQuality(qualityKey) {
      clearStagedDeck();
      client.setQuality(qualityKey);
      const track = currentTrack();
      const deck = activeDeck();
      if (track && deck && deck.src) {
        const resumeAt = state.currentTime;
        const wasPlaying = state.playing || !deck.paused;
        loadCurrent(wasPlaying, { startAt: resumeAt, preserveScrobble: true });
        return;
      }
      state.streamSpec = resolveTrackStream(track, false);
      state.isTranscoded = Boolean(state.streamSpec.isTranscoded);
      notify();
    }

    function playRadio(station) {
      if (!station?.streamUrl || !radioEl) return;
      loads += 1;
      clearRadioSession();
      clearPendingMeta();
      precisionTimer.stop();
      clearStagedDeck();
      for (const el of decks) {
        if (el !== radioEl) detachElement(el);
      }
      const attempt = radioAttempt + 1;
      radioAttempt = attempt;
      radioHeard = false;
      state.activeRadio = { ...station };
      state.radioFailed = false;
      state.currentTime = 0;
      state.duration = 0;
      state.playing = false;
      state.loading = true;
      clearTimeout(radioTimer);
      radioTimer = decks.includes(radioEl) ? null : setTimeout(() => failRadio(attempt, true), radioConnectMs);
      radioTimer?.unref?.();
      radioEl.src = station.streamUrl;
      applyAudioVolume();
      syncMediaSession();
      notify();
      radioEl.play()?.catch?.(err => {
        if (err?.name !== 'AbortError') failRadio(attempt);
      });
    }

    function failRadio(attempt, timedOut = false) {
      const station = state.activeRadio;
      if (attempt !== radioAttempt || !station || state.radioFailed) return;
      clearTimeout(radioTimer);
      state.radioFailed = true;
      state.loading = false;
      state.playing = false;
      if (!radioEl.paused) radioEl.pause();
      reportErr(radioHeard
        ? `${station.name} stopped sending music. Try again in a moment.`
        : `Could not tune in to ${station.name}.${timedOut ? " It isn't answering." : ''}`);
      syncMediaSession();
      notify();
    }

    function reloadCurrent({ preservePosition = false } = {}) {
      const track = currentTrack();
      const deck = activeDeck();
      if (!track || !deck || state.activeRadio) return false;
      const wasPlaying = deck.paused === false;
      const deckPos = Number(deck.currentTime) || 0;
      const savedSec = deckPos > 0 ? (state.streamBaseOffset + deckPos) : (Number(state.currentTime) || 0);
      clearStagedDeck();
      if (!wasPlaying) {
        state.playing = false;
      }
      loadCurrent(wasPlaying, {
        startAt: preservePosition ? savedSec : 0,
        preserveScrobble: true,
      });
      return true;
    }

    function updateTrackMetadata(songId, patch) {
      if (!songId || !patch || typeof patch !== 'object') return false;
      const target = String(songId);
      let touched = false;
      for (const list of [state.queue, state.originalQueue, state.history]) {
        for (const t of list) {
          if (t && String(t.id) === target) {
            Object.assign(t, patch);
            touched = true;
          }
        }
      }
      if (touched) {
        const cur = currentTrack();
        if (cur && String(cur.id) === target) {
          if (typeof patch.duration === 'number' && patch.duration > 0) {
            state.duration = patch.duration;
          }
          syncMediaSession();
        }
        notify();
      }
      return touched;
    }

    function soundProbe() {
      const radio = Boolean(state.activeRadio);
      const el = radio ? radioEl : activeDeck();
      const raw = Number(el?.currentTime) || 0;
      return {
        playing: state.playing,
        loading: state.loading,
        radio,
        positionMs: radio ? 0 : (state.streamBaseOffset + raw) * 1000,
        durationMs: (state.duration || currentTrack()?.duration || 0) * 1000,
        failed: radio ? Boolean(state.radioFailed) : Boolean(state.deckFailed),
      };
    }

    function unlockAudio() {
      dsp?.ensureResumed?.();
      const els = Array.from(new Set([...decks, radioEl].filter(Boolean)));
      for (const el of els) {
        if (!el.paused || el.src || typeof el.play !== 'function') continue;
        el.src = SILENT_SRC;
        el.play()?.catch?.(() => {});
        el.pause?.();
        el.removeAttribute?.('src');
        el.load?.();
      }
    }

    async function restoreSavedQueue() {
      if (getUserPrefs().resumeOnReload === false) return;
      const began = loads;
      const saved = await readSavedQueue();
      if (loads !== began || state.queue.length > 0 || state.activeRadio) return;
      const entries = saved?.entry || [];
      if (!Array.isArray(entries) || entries.length === 0) return;
      clearRadioSession();
      state.queue = entries.map(e => ({ ...e }));
      state.originalQueue = entries.map(e => ({ ...e }));
      let idx = 0;
      if (typeof saved.currentIndex === 'number' && saved.currentIndex >= 0 && saved.currentIndex < state.queue.length) {
        idx = saved.currentIndex;
      } else if (saved.current) {
        const found = state.queue.findIndex(t => t.id === saved.current);
        idx = found >= 0 ? found : 0;
      }
      state.index = idx;
      const track = currentTrack();
      state.duration = Number(track?.duration) || 0;
      const savedSec = Math.max(0, Math.floor(Number(saved.position || 0) / 1000));
      state.currentTime = savedSec;
      state.pendingResumeTime = savedSec;
      notify();
    }

    function bindDeckEvents(el, deckIdx) {
      if (!el || typeof el.addEventListener !== 'function') return;
      const isPrimary = () => !state.activeRadio && state.activeDeckIdx === deckIdx;

      el.addEventListener('play', () => {
        if (!isPrimary()) return;
        state.playing = true;
        state.loading = false;
        syncMediaSession();
        notify();
      });
      el.addEventListener('pause', () => {
        if (!isPrimary()) return;
        state.playing = false;
        state.loading = false;
        if (owedSince) scheduleQueueSave();
        syncMediaSession();
        notify();
      });
      el.addEventListener('waiting', () => {
        if (!isPrimary()) return;
        state.loading = true;
        notify();
        onMediaProgress?.();
      });
      el.addEventListener('progress', () => {
        if (!isPrimary()) return;
        onMediaProgress?.();
      });
      el.addEventListener('playing', () => {
        if (!isPrimary()) return;
        state.loading = false;
        state.playing = true;
        notify();
      });
      el.addEventListener('loadedmetadata', () => {
        if (!isPrimary()) return;
        if (!state.isTranscoded && Number.isFinite(el.duration) && el.duration > 0) {
          state.duration = el.duration;
        }
        notify();
      });
      el.addEventListener('timeupdate', () => {
        if (!isPrimary()) return;
        if (pendingMeta && pendingMeta.deck === el) return;
        const pos = state.streamBaseOffset + (el.currentTime || 0);
        if (pos > state.lastTickTime) {
          state.playedSeconds += (pos - state.lastTickTime);
        }
        state.lastTickTime = pos;
        state.currentTime = pos;
        if (state.playing && client?.isSignedIn?.()) markOwed();
        const dur = (!state.isTranscoded && Number.isFinite(el.duration) && el.duration > 0)
          ? el.duration
          : (Number(currentTrack()?.duration) || 0);
        if (dur > 0) state.duration = dur;
        const track = currentTrack();
        if (
          track
          && !state.scrobbledCurrent
          && getUserPrefs().scrobbleEnabled !== false
          && shouldSubmitScrobble(state.playedSeconds, dur)
        ) {
          state.scrobbledCurrent = true;
          client?.scrobble?.(track.id, true)?.catch?.(() => {});
        }
        checkTransitionWindow();
        notifyTick();
      });
      el.addEventListener('ended', () => {
        if (!isPrimary()) return;
        next(true);
      });
      el.addEventListener('error', () => {
        if (!isPrimary() || !el.src) return;
        const track = currentTrack();
        const errCode = el.error?.code || 0;
        const finishDeckFailure = message => {
          state.loading = false;
          state.playing = false;
          state.deckFailed = true;
          if (message) {
            reportErr(message);
          } else if (track) {
            reportErr(`Could not play "${track.title || 'track'}". Check your connection or try another quality.`);
          }
          notify();
        };
        if (isExternalTrack(track) && errCode !== 3 && typeof probeFetch === 'function') {
          const nonce = state.playNonce;
          const probeUrl = el.src;
          Promise.resolve(probeFetch(probeUrl, { method: 'HEAD' })).then(resp => {
            if (nonce !== state.playNonce || !isPrimary()) return;
            if (resp?.status === 429) {
              finishDeckFailure(formatRateLimitError(resp.headers?.get?.('Retry-After')));
              return;
            }
            if (!resp?.ok) {
              finishDeckFailure();
              return;
            }
            if (state.decodeRetryCount < 1 && (errCode === 4 || !state.isTranscoded)) {
              state.decodeRetryCount += 1;
              loadCurrent(true, { startAt: state.currentTime, forceFallback: true, preserveScrobble: true });
              return;
            }
            finishDeckFailure();
          }).catch(() => {
            if (nonce !== state.playNonce || !isPrimary()) return;
            finishDeckFailure();
          });
          return;
        }
        if (track && state.decodeRetryCount < 1 && (errCode === 3 || errCode === 4 || !state.isTranscoded)) {
          state.decodeRetryCount += 1;
          loadCurrent(true, { startAt: state.currentTime, forceFallback: true, preserveScrobble: true });
          return;
        }
        finishDeckFailure();
      });
    }

    decks.forEach((el, idx) => bindDeckEvents(el, idx));

    if (radioEl && !decks.includes(radioEl) && typeof radioEl.addEventListener === 'function') {
      radioEl.addEventListener('play', () => {
        if (!state.activeRadio || state.radioFailed) return;
        state.playing = true;
        state.loading = radioEl.readyState === undefined ? false : radioEl.readyState < 3;
        syncMediaSession();
        notify();
      });
      radioEl.addEventListener('pause', () => {
        if (!state.activeRadio) return;
        clearTimeout(radioTimer);
        state.playing = false;
        state.loading = false;
        syncMediaSession();
        notify();
      });
      radioEl.addEventListener('waiting', () => {
        if (!state.activeRadio || state.radioFailed) return;
        state.loading = true;
        notify();
      });
      radioEl.addEventListener('playing', () => {
        if (!state.activeRadio) return;
        clearTimeout(radioTimer);
        radioHeard = true;
        state.radioFailed = false;
        state.loading = false;
        state.playing = true;
        notify();
      });
      radioEl.addEventListener('error', () => {
        if (!state.activeRadio || !radioEl.src) return;
        failRadio(radioAttempt);
      });
    }

    if (prefs?.subscribe) {
      prefs.subscribe(() => {
        const nextDiscovery = getUserPrefs().radioDiscoveryPercent ?? 50;
        if (nextDiscovery !== lastObservedDiscoveryPercent) {
          lastObservedDiscoveryPercent = nextDiscovery;
          autoRadioDoneForId = '';
          if (state.radioSession && state.radioSession.overridePercent === null) {
            retuneRadioSession(nextDiscovery, { clearOverride: true });
          }
        }
        refreshDsp();
        notify();
      });
    }

    if (navigatorObj?.mediaSession?.setActionHandler) {
      const bind = (action, fn) => {
        try { navigatorObj.mediaSession.setActionHandler(action, fn); } catch { /* unsupported */ }
      };
      const routed = () => (typeof mediaRouter === 'function' ? mediaRouter() : null);
      const at = () => {
        const r = routed();
        return r ? Number(r.getSnapshot()?.currentTime) || 0 : state.currentTime;
      };
      const go = (name, ...args) => {
        const r = routed();
        if (r) return r[name](...args);
        if (name === 'next') return next(false);
        return ({ play, pause, prev, seek })[name](...args);
      };
      bind('play', () => {
        if (!routed() && !state.playing) onPersonPlay?.({ newList: false });
        go('play');
      });
      bind('pause', () => {
        if (!routed()) onPersonPause?.();
        go('pause');
      });
      bind('previoustrack', () => go('prev'));
      bind('nexttrack', () => go('next'));
      bind('seekto', details => { if (details?.seekTime !== undefined) go('seek', details.seekTime); });
      bind('seekbackward', details => go('seek', Math.max(0, at() - (details?.seekOffset || 10))));
      bind('seekforward', details => go('seek', at() + (details?.seekOffset || 10)));
    }

    return {
      getSnapshot,
      getSignalPath,
      captureQueueState,
      restoreQueueState,
      playTracks,
      playNext,
      enqueue,
      moveTrack,
      removeAt,
      clearQueue,
      clearUpcoming,
      adoptQueue,
      setShuffle,
      setRepeat,
      jumpTo,
      next,
      prev,
      play,
      pause,
      togglePlay,
      seek,
      toggleShuffle,
      cycleRepeat,
      setVolume,
      toggleMute,
      setQuality,
      setPlaybackRate,
      setSleepTimer,
      setSleepTimerUntil,
      setOutputDevice,
      playRadio,
      startSongRadio,
      retuneRadioSession,
      replaceUpcomingRadio,
      saveRadioSessionAsDefault,
      applyGlobalRadioDefaultNow,
      clearRadioSession,
      clearStagedIfSong,
      reloadCurrent,
      updateTrackMetadata,
      restoreSavedQueue,
      saveQueueNow,
      flushOwedSave,
      retryOwedSave,
      owesSave: () => Boolean(owedSince),
      dropQueue,
      soundProbe,
      unlockAudio,
      refreshDsp,
      _setCrossfadingForTest(active) {
        state.crossfading = Boolean(active);
        if (!state.crossfading) drainAfterCrossfade();
      },
    };
  }

  root.OctoPlayerEngine = {
    parseLrc,
    normalizeStructuredLyrics,
    findActiveLyricIndex,
    shouldSubmitScrobble,
    shuffledOrder,
    createEngine,
  };
})(typeof window !== 'undefined' ? window : globalThis);
