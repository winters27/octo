// Playback engine, queue manager, scrobbler, synced LRC lyrics parser, and MediaSession bridge.
(function (root) {
  'use strict';

  const VOLUME_KEY = 'octo.webplayer.volume.v1';

  // Parses both OpenSubsonic structuredLyrics and raw LRC timestamp strings.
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
    // Check if plain lines actually carry embedded LRC timestamps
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

  function createEngine({ audio, client, storage, navigatorObj, onChange, onError } = {}) {
    const notify = () => { if (typeof onChange === 'function') onChange(getSnapshot()); };
    const reportErr = msg => { if (typeof onError === 'function') onError(msg); };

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
      queue: [],
      originalQueue: [],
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
      activeRadio: null,
      scrobbledCurrent: false,
      playedSeconds: 0,
      lastTickTime: 0,
      playNonce: 0,
    };

    let saveQueueTimer = null;
    let pendingMetaListener = null;

    function applyAudioVolume() {
      if (!audio) return;
      // Perceptual volume curve (v^1.5) gives fine low-end control without losing top-end loudness.
      audio.volume = state.muted ? 0 : Math.pow(Math.max(0, Math.min(1, state.volume)), 1.5);
      audio.muted = state.muted;
    }

    applyAudioVolume();

    function clearPendingMeta() {
      if (pendingMetaListener && audio && typeof audio.removeEventListener === 'function') {
        audio.removeEventListener('loadedmetadata', pendingMetaListener);
      }
      pendingMetaListener = null;
    }

    function detachAudioSrc() {
      clearPendingMeta();
      if (!audio) return;
      if (typeof audio.pause === 'function') audio.pause();
      if (typeof audio.removeAttribute === 'function') audio.removeAttribute('src');
      audio.src = '';
      if (typeof audio.load === 'function') audio.load();
    }

    function currentTrack() {
      if (state.activeRadio) return null;
      return state.index >= 0 && state.index < state.queue.length ? state.queue[state.index] : null;
    }

    function getSnapshot() {
      return {
        queue: state.queue,
        index: state.index,
        track: currentTrack(),
        activeRadio: state.activeRadio,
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
      };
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
        detachAudioSrc();
        notify();
      }
    }

    function scheduleQueueSave() {
      if (!client?.isSignedIn?.() || state.activeRadio) return;
      if (saveQueueTimer) clearTimeout(saveQueueTimer);
      saveQueueTimer = setTimeout(() => {
        const ids = state.queue.map(t => t.id).filter(Boolean).slice(0, 500);
        const cur = currentTrack()?.id || '';
        client.savePlayQueue(ids, cur, Math.floor(state.currentTime * 1000)).catch(() => {});
      }, 900);
    }

    function syncMediaSession() {
      const ms = navigatorObj?.mediaSession;
      if (!ms) return;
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
              playbackRate: 1,
              position: Math.max(0, Math.min(state.currentTime, dur)),
            });
          } catch { /* ignore unsupported position state */ }
        }
      }
    }

    function loadCurrent(autoplay = true, { startAt = 0, forceFallback = false, preserveScrobble = false } = {}) {
      clearPendingMeta();
      const track = currentTrack();
      if (!track || !audio) {
        state.playing = false;
        state.loading = false;
        notify();
        return;
      }
      state.activeRadio = null;
      if (!preserveScrobble) {
        state.scrobbledCurrent = false;
        state.playedSeconds = 0;
        state.decodeRetryCount = 0;
      }
      state.playNonce += 1;
      const nonce = state.playNonce;
      const clampedStart = Math.max(0, Number(startAt) || 0);
      state.duration = Number(track.duration) || 0;
      state.pendingResumeTime = 0;

      const spec = typeof client?.resolveStream === 'function'
        ? client.resolveStream(track, null, forceFallback)
        : {
            format: client?.getQuality?.()?.format || 'raw',
            maxBitRate: client?.getQuality?.()?.maxBitRate || 0,
            isTranscoded: Boolean(client?.getQuality?.()?.format && client.getQuality().format !== 'raw'),
            label: client?.getQuality?.()?.shortLabel || 'Original',
          };
      state.streamSpec = spec;
      state.isTranscoded = Boolean(spec.isTranscoded);
      state.streamBaseOffset = state.isTranscoded ? Math.floor(clampedStart) : 0;
      state.currentTime = clampedStart;
      state.lastTickTime = clampedStart;
      state.loading = autoplay;

      const streamOpts = (state.isTranscoded && clampedStart > 0)
        ? { timeOffset: Math.floor(clampedStart), track, forceFallback }
        : (forceFallback || track ? { track, forceFallback } : null);
      const url = streamOpts ? client.streamUrl(track.id, streamOpts) : client.streamUrl(track.id);
      audio.src = url;
      if (typeof audio.load === 'function') audio.load();

      if (!state.isTranscoded && clampedStart > 0 && typeof audio.addEventListener === 'function') {
        const onMeta = () => {
          clearPendingMeta();
          if (nonce !== state.playNonce) return;
          try {
            audio.currentTime = clampedStart;
            state.currentTime = clampedStart;
            state.lastTickTime = clampedStart;
          } catch { /* ignore */ }
        };
        pendingMetaListener = onMeta;
        audio.addEventListener('loadedmetadata', onMeta);
      }

      syncMediaSession();
      notify();

      if (autoplay) {
        const playPromise = audio.play();
        if (playPromise && typeof playPromise.then === 'function') {
          playPromise.then(() => {
            if (nonce !== state.playNonce) return;
            state.loading = false;
            notify();
          }).catch(err => {
            if (nonce !== state.playNonce) return;
            state.loading = false;
            state.playing = false;
            if (err && err.name !== 'AbortError') {
              reportErr('Could not start playback. Check your connection or audio format.');
            }
            notify();
          });
        }
        if (!preserveScrobble && client?.scrobble) {
          client.scrobble(track.id, false).catch(() => {});
        }
      }
      scheduleQueueSave();
    }

    function playTracks(tracks, startIndex = 0) {
      if (!Array.isArray(tracks) || tracks.length === 0) return;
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
      if (state.queue.length === 0) {
        playTracks([track], 0);
        return;
      }
      const insertAt = Math.min(state.queue.length, Math.max(0, state.index + 1));
      state.queue.splice(insertAt, 0, { ...track });
      scheduleQueueSave();
      notify();
    }

    function enqueue(tracks) {
      const list = Array.isArray(tracks) ? tracks : [tracks];
      const valid = list.filter(Boolean).map(t => ({ ...t }));
      if (!valid.length) return;
      if (state.queue.length === 0) {
        playTracks(valid, 0);
        return;
      }
      state.queue.push(...valid);
      scheduleQueueSave();
      notify();
    }

    function removeAt(idx) {
      if (idx < 0 || idx >= state.queue.length) return;
      const wasCurrent = idx === state.index;
      state.queue.splice(idx, 1);
      if (state.queue.length === 0) {
        state.originalQueue = [];
        state.index = -1;
        state.playing = false;
        detachAudioSrc();
      } else if (wasCurrent) {
        state.index = Math.min(idx, state.queue.length - 1);
        loadCurrent(state.playing);
      } else if (idx < state.index) {
        state.index -= 1;
      }
      scheduleQueueSave();
      notify();
    }

    function clearQueue() {
      state.queue = [];
      state.originalQueue = [];
      state.index = -1;
      state.activeRadio = null;
      state.playing = false;
      state.currentTime = 0;
      state.duration = 0;
      state.streamBaseOffset = 0;
      state.pendingResumeTime = 0;
      detachAudioSrc();
      scheduleQueueSave();
      notify();
    }

    function jumpTo(idx) {
      if (idx < 0 || idx >= state.queue.length) return;
      state.index = idx;
      loadCurrent(true);
    }

    function next(fromEnded = false) {
      if (state.activeRadio || state.queue.length === 0) return;
      if (fromEnded && state.repeat === 'one') {
        seek(0);
        state.scrobbledCurrent = false;
        audio?.play?.()?.catch?.(() => {});
        return;
      }
      if (state.index + 1 < state.queue.length) {
        state.index += 1;
        loadCurrent(true);
      } else if (state.repeat === 'all') {
        state.index = 0;
        loadCurrent(true);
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
      if (!audio) return;
      if (!currentTrack() && !state.activeRadio) return;
      if (!audio.src && currentTrack()) {
        const resumeAt = state.pendingResumeTime;
        loadCurrent(true, { startAt: resumeAt });
        return;
      }
      const nonce = state.playNonce;
      const p = audio.play();
      if (p && typeof p.catch === 'function') {
        p.catch(err => {
          if (nonce !== state.playNonce) return;
          state.loading = false;
          state.playing = false;
          if (err && err.name !== 'AbortError') {
            reportErr('Could not resume playback.');
          }
          notify();
        });
      }
    }

    function pause() {
      if (!audio) return;
      if (!audio.paused) audio.pause();
    }

    function togglePlay() {
      if (!audio) return;
      if (!currentTrack() && !state.activeRadio) return;
      if (audio.paused) play();
      else pause();
    }

    function seek(seconds) {
      if (!audio || state.activeRadio) return;
      const dur = state.duration || currentTrack()?.duration || 0;
      const target = Math.max(0, dur > 0 ? Math.min(seconds, dur) : Math.max(0, seconds));
      if (state.isTranscoded && currentTrack()) {
        // Transcoded streams are chunked without Range support: restart ffmpeg at timeOffset.
        const wasPlaying = state.playing || !audio.paused;
        loadCurrent(wasPlaying, { startAt: target, preserveScrobble: true });
        return;
      }
      audio.currentTime = target;
      state.currentTime = target;
      state.lastTickTime = target;
      syncMediaSession();
      notify();
    }

    function toggleShuffle() {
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
        // Non-destructive shuffle OFF: restore original queue order anchored on current track.
        const restored = state.originalQueue.map(t => ({ ...t }));
        const foundIdx = cur ? restored.findIndex(t => t.id === cur.id) : 0;
        state.queue = restored;
        state.index = foundIdx >= 0 ? foundIdx : Math.min(state.index, restored.length - 1);
        scheduleQueueSave();
      }
      notify();
    }

    function cycleRepeat() {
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

    function setQuality(qualityKey) {
      client.setQuality(qualityKey);
      const track = currentTrack();
      if (track && audio && audio.src) {
        const resumeAt = state.currentTime;
        const wasPlaying = state.playing || !audio.paused;
        loadCurrent(wasPlaying, { startAt: resumeAt, preserveScrobble: true });
        return;
      }
      if (typeof client?.resolveStream === 'function') {
        state.streamSpec = client.resolveStream(track);
        state.isTranscoded = Boolean(state.streamSpec.isTranscoded);
      }
      notify();
    }

    function playRadio(station) {
      if (!station?.streamUrl || !audio) return;
      state.activeRadio = { ...station };
      state.currentTime = 0;
      state.duration = 0;
      state.loading = true;
      audio.src = station.streamUrl;
      syncMediaSession();
      notify();
      audio.play()?.catch?.(() => {
        state.loading = false;
        state.playing = false;
        reportErr(`Could not tune in to ${station.name}.`);
        notify();
      });
    }

    function updateTrackMetadata(songId, patch) {
      let touched = false;
      for (const t of state.queue) {
        if (t.id === songId) {
          Object.assign(t, patch);
          touched = true;
        }
      }
      if (touched) notify();
    }

    async function restoreSavedQueue() {
      if (!client?.getPlayQueue) return;
      const saved = await client.getPlayQueue().catch(() => null);
      const entries = saved?.entry || [];
      if (!Array.isArray(entries) || entries.length === 0) return;
      state.queue = entries.map(e => ({ ...e }));
      state.originalQueue = entries.map(e => ({ ...e }));
      const idx = saved.current ? state.queue.findIndex(t => t.id === saved.current) : 0;
      state.index = idx >= 0 ? idx : 0;
      const track = currentTrack();
      state.duration = Number(track?.duration) || 0;
      const savedSec = Math.max(0, Math.floor(Number(saved.position || 0) / 1000));
      state.currentTime = savedSec;
      state.pendingResumeTime = savedSec;
      notify();
    }

    if (audio) {
      audio.addEventListener('play', () => {
        state.playing = true;
        state.loading = false;
        syncMediaSession();
        notify();
      });
      audio.addEventListener('pause', () => {
        state.playing = false;
        syncMediaSession();
        notify();
      });
      audio.addEventListener('waiting', () => {
        state.loading = true;
        notify();
      });
      audio.addEventListener('playing', () => {
        state.loading = false;
        state.playing = true;
        notify();
      });
      audio.addEventListener('loadedmetadata', () => {
        if (!state.isTranscoded && Number.isFinite(audio.duration) && audio.duration > 0) {
          state.duration = audio.duration;
        }
        notify();
      });
      audio.addEventListener('timeupdate', () => {
        const pos = state.streamBaseOffset + (audio.currentTime || 0);
        if (pos > state.lastTickTime) {
          state.playedSeconds += (pos - state.lastTickTime);
        }
        state.lastTickTime = pos;
        state.currentTime = pos;
        const dur = (!state.isTranscoded && Number.isFinite(audio.duration) && audio.duration > 0)
          ? audio.duration
          : (Number(currentTrack()?.duration) || 0);
        if (dur > 0) state.duration = dur;
        const track = currentTrack();
        if (track && !state.scrobbledCurrent && shouldSubmitScrobble(state.playedSeconds, dur)) {
          state.scrobbledCurrent = true;
          client?.scrobble?.(track.id, true)?.catch?.(() => {});
        }
        notify();
      });
      audio.addEventListener('ended', () => {
        next(true);
      });
      audio.addEventListener('error', () => {
        if (!audio.src) return;
        const track = currentTrack();
        const errCode = audio.error?.code || 0;
        // Auto-retry once with a compatible server transcode when browser cannot decode the stream.
        if (track && state.decodeRetryCount < 1 && (errCode === 3 || errCode === 4 || !state.isTranscoded)) {
          state.decodeRetryCount += 1;
          loadCurrent(true, { startAt: state.currentTime, forceFallback: true, preserveScrobble: true });
          return;
        }
        state.loading = false;
        state.playing = false;
        if (track) {
          reportErr(`Could not play "${track.title || 'track'}". Check your connection or try another quality.`);
        } else if (state.activeRadio) {
          reportErr(`Stream disconnected for ${state.activeRadio.name}.`);
        }
        notify();
      });
    }

    if (navigatorObj?.mediaSession?.setActionHandler) {
      const bind = (action, fn) => {
        try { navigatorObj.mediaSession.setActionHandler(action, fn); } catch { /* unsupported */ }
      };
      bind('play', () => play());
      bind('pause', () => pause());
      bind('previoustrack', () => prev());
      bind('nexttrack', () => next(false));
      bind('seekto', details => { if (details?.seekTime !== undefined) seek(details.seekTime); });
    }

    return {
      getSnapshot,
      captureQueueState,
      restoreQueueState,
      playTracks,
      playNext,
      enqueue,
      removeAt,
      clearQueue,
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
      playRadio,
      updateTrackMetadata,
      restoreSavedQueue,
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
