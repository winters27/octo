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
          .map(l => ({ time: Math.max(0, Number(l.start || 0) / 1000), text: String(l.value || '') }))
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
        const saved = Number(storage.getItem(VOLUME_KEY));
        if (Number.isFinite(saved) && saved >= 0 && saved <= 1) initialVol = saved;
      } catch { /* ignore */ }
    }

    const state = {
      queue: [],
      index: -1,
      playing: false,
      loading: false,
      shuffle: false,
      repeat: 'off', // 'off' | 'all' | 'one'
      volume: initialVol,
      muted: false,
      currentTime: 0,
      duration: 0,
      activeRadio: null,
      scrobbledCurrent: false,
      playNonce: 0,
    };

    let saveQueueTimer = null;

    if (audio) {
      audio.volume = state.volume;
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
      };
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
    }

    function loadCurrent(autoplay = true) {
      const track = currentTrack();
      if (!track || !audio) {
        state.playing = false;
        state.loading = false;
        notify();
        return;
      }
      state.activeRadio = null;
      state.scrobbledCurrent = false;
      state.playNonce += 1;
      state.currentTime = 0;
      state.duration = Number(track.duration) || 0;
      state.loading = autoplay;

      const url = client.streamUrl(track.id);
      audio.src = url;
      if (typeof audio.load === 'function') audio.load();
      syncMediaSession();
      notify();

      if (autoplay) {
        const playPromise = audio.play();
        if (playPromise && typeof playPromise.catch === 'function') {
          playPromise.catch(err => {
            state.loading = false;
            state.playing = false;
            if (err && err.name !== 'AbortError') {
              reportErr('Could not start playback. Check your connection or audio format.');
            }
            notify();
          });
        }
        if (client?.scrobble) {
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
        state.index = -1;
        state.playing = false;
        if (audio) { audio.pause(); audio.src = ''; }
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
      state.index = -1;
      state.activeRadio = null;
      state.playing = false;
      state.currentTime = 0;
      state.duration = 0;
      if (audio) { audio.pause(); audio.src = ''; }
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

    function togglePlay() {
      if (!audio) return;
      if (!currentTrack() && !state.activeRadio) return;
      if (audio.paused) {
        if (!audio.src && currentTrack()) {
          loadCurrent(true);
          return;
        }
        audio.play()?.catch?.(() => {});
      } else {
        audio.pause();
      }
    }

    function seek(seconds) {
      if (!audio || state.activeRadio) return;
      const dur = state.duration || currentTrack()?.duration || 0;
      const target = Math.max(0, dur > 0 ? Math.min(seconds, dur) : Math.max(0, seconds));
      audio.currentTime = target;
      state.currentTime = target;
      notify();
    }

    function toggleShuffle() {
      state.shuffle = !state.shuffle;
      if (state.shuffle && state.queue.length > 1) {
        const order = shuffledOrder(state.queue.length, state.index);
        state.queue = order.map(i => state.queue[i]);
        state.index = 0;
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
      state.muted = clamped === 0;
      if (audio) {
        audio.volume = clamped;
        audio.muted = state.muted;
      }
      if (storage) {
        try { storage.setItem(VOLUME_KEY, String(clamped)); } catch { /* ignore */ }
      }
      notify();
    }

    function toggleMute() {
      state.muted = !state.muted;
      if (audio) audio.muted = state.muted;
      notify();
    }

    function setQuality(qualityKey) {
      client.setQuality(qualityKey);
      const track = currentTrack();
      if (track && audio && audio.src) {
        const resumeAt = state.currentTime;
        const wasPlaying = state.playing;
        audio.src = client.streamUrl(track.id);
        if (resumeAt > 0) {
          const onMeta = () => {
            audio.removeEventListener('loadedmetadata', onMeta);
            try { audio.currentTime = resumeAt; } catch { /* stream may be transcoded without seek */ }
          };
          audio.addEventListener('loadedmetadata', onMeta);
        }
        if (wasPlaying) audio.play()?.catch?.(() => {});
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
      const idx = saved.current ? state.queue.findIndex(t => t.id === saved.current) : 0;
      state.index = idx >= 0 ? idx : 0;
      const track = currentTrack();
      state.duration = Number(track?.duration) || 0;
      state.currentTime = Math.max(0, Math.floor(Number(saved.position || 0) / 1000));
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
        if (Number.isFinite(audio.duration) && audio.duration > 0) {
          state.duration = audio.duration;
        }
        notify();
      });
      audio.addEventListener('timeupdate', () => {
        state.currentTime = audio.currentTime || 0;
        const dur = (Number.isFinite(audio.duration) && audio.duration > 0)
          ? audio.duration
          : (Number(currentTrack()?.duration) || 0);
        if (dur > 0) state.duration = dur;
        const track = currentTrack();
        if (track && !state.scrobbledCurrent && shouldSubmitScrobble(state.currentTime, dur)) {
          state.scrobbledCurrent = true;
          client?.scrobble?.(track.id, true)?.catch?.(() => {});
        }
        notify();
      });
      audio.addEventListener('ended', () => {
        next(true);
      });
      audio.addEventListener('error', () => {
        state.loading = false;
        state.playing = false;
        notify();
      });
    }

    if (navigatorObj?.mediaSession?.setActionHandler) {
      const bind = (action, fn) => {
        try { navigatorObj.mediaSession.setActionHandler(action, fn); } catch { /* unsupported */ }
      };
      bind('play', () => togglePlay());
      bind('pause', () => togglePlay());
      bind('previoustrack', () => prev());
      bind('nexttrack', () => next(false));
      bind('seekto', details => { if (details?.seekTime !== undefined) seek(details.seekTime); });
    }

    return {
      getSnapshot,
      playTracks,
      playNext,
      enqueue,
      removeAt,
      clearQueue,
      jumpTo,
      next,
      prev,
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
