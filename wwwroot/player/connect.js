// Octo Connect in the web player: this browser's device identity and headers, its live event
// stream to the server, commands to the person's other devices and their answers, the bridge
// that reports this browser's playback and carries out what other devices ask, and the remote
// that shows and steers another device from this one.
(function (root) {
  'use strict';

  const INSTALL_KEY = 'octo_install_id';
  const NAME_KEY = 'octo_device_name';
  const TAB_KEY = 'octo_connect_tab_id';
  const SETTINGS_KEY = 'octo.connect.v1';
  const NAME_MAX = 64;
  const IDLE_MS = 45000;
  const ACK_TIMEOUT_MS = 4000;
  const SEEK_SETTLE_MS = 1500;
  const HEARTBEAT_MS = 30000;
  const REPORT_DEBOUNCE_MS = 250;
  const VOLUME_THROTTLE_MS = 80;
  const START_WAIT_MS = 1500;
  const BACKOFF_MS = [1000, 2000, 4000, 8000, 15000, 30000];
  const SEEN_MAX = 64;
  const STOP_CODES = new Set([40, 41, 43, 44, 50]);
  const QUEUE_IDS_MAX = 400;
  const KEEP_BEFORE = 50;
  const ROWS_BEFORE = 5;
  const ROWS_MAX = 40;
  const RESOLVE_AT_ONCE = 4;
  const SEEK_JUMP_MS = 2500;

  const PLATFORM_WORDS = {
    web: 'browser',
    desktop: 'computer',
    android: 'phone',
    ios: 'iPhone',
  };

  function randomHex(bytes = 12, cryptoObj = root.crypto) {
    const out = new Uint8Array(bytes);
    if (cryptoObj && typeof cryptoObj.getRandomValues === 'function') cryptoObj.getRandomValues(out);
    else for (let i = 0; i < out.length; i += 1) out[i] = Math.floor(Math.random() * 256);
    return Array.from(out, b => b.toString(16).padStart(2, '0')).join('');
  }

  function browserName(userAgent = '') {
    const ua = String(userAgent || '');
    const browser = /Edg\//.test(ua) ? 'Edge'
      : /OPR\//.test(ua) ? 'Opera'
        : /Firefox\//.test(ua) ? 'Firefox'
          : /Chrome\//.test(ua) ? 'Chrome'
            : /Safari\//.test(ua) ? 'Safari'
              : 'Browser';
    const system = /iPhone/.test(ua) ? 'iPhone'
      : /iPad/.test(ua) ? 'iPad'
        : /Android/.test(ua) ? 'Android'
          : /CrOS/.test(ua) ? 'ChromeOS'
            : /Windows/.test(ua) ? 'Windows'
              : /Mac OS X|Macintosh/.test(ua) ? 'Mac'
                : /Linux/.test(ua) ? 'Linux'
                  : '';
    return system ? `${browser} on ${system}` : browser;
  }

  function cleanName(name) {
    return Array.from(String(name ?? '').replace(/[\u0000-\u001f\u007f]/g, '').trim()).slice(0, NAME_MAX).join('').trim();
  }

  function readKey(store, key) {
    try {
      return store?.getItem(key) ?? null;
    } catch {
      return null;
    }
  }

  function writeKey(store, key, value) {
    try {
      if (value === null) store?.removeItem(key);
      else store?.setItem(key, value);
    } catch { /* ignore */ }
  }

  function loadIdentity({ local, session, userAgent = '', cryptoObj } = {}) {
    let installId = readKey(local, INSTALL_KEY);
    if (!installId || !/^[\w-]{8,128}$/.test(installId)) {
      installId = `web-${randomHex(12, cryptoObj)}`;
      writeKey(local, INSTALL_KEY, installId);
    }
    let tabId = readKey(session, TAB_KEY);
    if (!tabId || !/^[\w-]{1,64}$/.test(tabId)) {
      tabId = randomHex(10, cryptoObj);
      writeKey(session, TAB_KEY, tabId);
    }
    const fallbackName = browserName(userAgent);
    return {
      installId,
      get tabId() { return tabId; },
      fallbackName,
      get customName() { return cleanName(readKey(local, NAME_KEY)); },
      get name() { return cleanName(readKey(local, NAME_KEY)) || fallbackName; },
      setName(next) {
        const name = cleanName(next);
        writeKey(local, NAME_KEY, name || null);
        return name || fallbackName;
      },
      renewTab() {
        tabId = randomHex(10, cryptoObj);
        writeKey(session, TAB_KEY, tabId);
        return tabId;
      },
    };
  }

  function deviceHeaders(identity) {
    if (!identity) return {};
    return {
      'X-Octo-Device-Id': identity.installId,
      'X-Octo-Connect-Session': identity.tabId,
      'X-Octo-Device-Name': encodeURIComponent(identity.name),
    };
  }

  function loadSettings(local) {
    let saved = {};
    try {
      saved = JSON.parse(readKey(local, SETTINGS_KEY) || '{}') || {};
    } catch {
      saved = {};
    }
    return {
      enabled: saved.enabled !== false,
      pauseWhenElsewhere: saved.pauseWhenElsewhere !== false,
    };
  }

  function saveSettings(local, next) {
    const clean = { enabled: next.enabled !== false, pauseWhenElsewhere: next.pauseWhenElsewhere !== false };
    writeKey(local, SETTINGS_KEY, JSON.stringify(clean));
    return clean;
  }

  function createSseParser(onEvent) {
    let buffer = '';
    return {
      push(text) {
        buffer += String(text);
        const held = buffer.endsWith('\r') ? '\r' : '';
        let body = (held ? buffer.slice(0, -1) : buffer).replace(/\r\n?/g, '\n');
        let cut = body.indexOf('\n\n');
        while (cut >= 0) {
          const block = body.slice(0, cut);
          body = body.slice(cut + 2);
          let name = 'message';
          const data = [];
          for (const line of block.split('\n')) {
            if (!line || line.startsWith(':')) continue;
            const colon = line.indexOf(':');
            const field = colon < 0 ? line : line.slice(0, colon);
            let value = colon < 0 ? '' : line.slice(colon + 1);
            if (value.startsWith(' ')) value = value.slice(1);
            if (field === 'event') name = value;
            else if (field === 'data') data.push(value);
          }
          if (data.length) onEvent(name, data.join('\n'));
          cut = body.indexOf('\n\n');
        }
        buffer = body + held;
      },
    };
  }

  function anchorFor(device, serverNowMs, monoMs) {
    const rate = Number(device?.playbackRate) || 1;
    const age = Math.max(0, (Number(serverNowMs) || 0) - (Number(device?.updatedAtServerMs) || 0));
    const moving = Boolean(device?.playing && !device?.buffering && device?.current?.kind !== 'radio');
    return { positionMs: (Number(device?.positionMs) || 0) + (moving ? age * rate : 0), monoMs };
  }

  function positionAt(device, anchor, monoMs) {
    if (!device || !anchor) return 0;
    const duration = Number(device.current?.durationMs) || 0;
    const moving = Boolean(device.playing && !device.buffering && device.online !== false && device.current?.kind !== 'radio');
    const rate = Number(device.playbackRate) || 1;
    const raw = anchor.positionMs + (moving ? Math.max(0, monoMs - anchor.monoMs) * rate : 0);
    return Math.max(0, duration > 0 ? Math.min(raw, duration) : raw);
  }

  function mergeDevices(previous, incoming) {
    const before = new Map((previous || []).map(d => [d.deviceId, d]));
    return (incoming || []).map(d => {
      const old = before.get(d.deviceId);
      if (!old || d.queueTrackIds !== undefined || old.queueRevision !== d.queueRevision) return d;
      return { ...d, queueTrackIds: old.queueTrackIds, localTrackOffsets: old.localTrackOffsets, queueTracks: old.queueTracks };
    });
  }

  function codeError(message, code) {
    const err = new Error(message);
    err.code = code;
    return err;
  }

  function createConnect({
    client,
    identity,
    fetchImpl = null,
    timers = null,
    monoNow = null,
    random = Math.random,
    onView = null,
    onCommand = null,
    onStatus = null,
  } = {}) {
    const doFetch = fetchImpl || (typeof fetch !== 'undefined' ? fetch.bind(root) : null);
    const later = timers?.setTimeout || ((fn, ms) => setTimeout(fn, ms));
    const cancel = timers?.clearTimeout || (id => clearTimeout(id));
    const mono = monoNow || (() => (root.performance?.now ? root.performance.now() : Date.now()));
    let running = false;
    let status = 'off';
    let stopReason = '';
    let attempt = 0;
    let generation = 0;
    let retryTimer = null;
    let idleTimer = null;
    let controller = null;
    let commandCount = 0;
    let view = emptyView();
    const seen = [];
    let inOrder = Promise.resolve();
    const waiting = new Map();

    function emptyView() {
      return { selfDeviceId: '', activeDeviceId: null, activeRevision: 0, serverNowMs: 0, devices: [], anchors: new Map(), full: false };
    }

    function setStatus(next, reason = '') {
      if (status === next && reason === stopReason) return;
      status = next;
      if (reason) stopReason = reason;
      onStatus?.(status, stopReason);
    }

    function clearTimers() {
      if (retryTimer !== null) cancel(retryTimer);
      if (idleTimer !== null) cancel(idleTimer);
      retryTimer = null;
      idleTimer = null;
    }

    function halt(nextStatus, reason) {
      running = false;
      generation += 1;
      clearTimers();
      controller?.abort?.();
      controller = null;
      view = emptyView();
      onView?.(view);
      setStatus(nextStatus, reason);
    }

    function armIdle(mine) {
      if (idleTimer !== null) cancel(idleTimer);
      idleTimer = later(() => {
        if (mine === generation) controller?.abort?.();
      }, IDLE_MS);
    }

    function dropped(mine) {
      if (mine !== generation || !running) return;
      if (idleTimer !== null) cancel(idleTimer);
      idleTimer = null;
      controller = null;
      setStatus('offline');
      if (view.devices.length) {
        view = emptyView();
        onView?.(view);
      }
      const base = BACKOFF_MS[Math.min(attempt, BACKOFF_MS.length - 1)];
      attempt += 1;
      retryTimer = later(() => {
        retryTimer = null;
        if (running && mine === generation) open();
      }, Math.round(base * (0.8 + random() * 0.4)));
    }

    async function open() {
      const mine = ++generation;
      const url = client?.restUrl?.('octoConnectEvents') || '';
      if (!url || !doFetch) {
        halt('off', 'signed_out');
        return;
      }
      controller = typeof AbortController !== 'undefined' ? new AbortController() : null;
      if (status !== 'online') setStatus('connecting');
      let res;
      try {
        res = await doFetch(url, {
          headers: { ...deviceHeaders(identity), Accept: 'text/event-stream' },
          credentials: 'same-origin',
          cache: 'no-store',
          signal: controller?.signal,
        });
      } catch {
        dropped(mine);
        return;
      }
      if (mine !== generation) return;
      if (res.status === 401 || res.status === 403) {
        halt('stopped', 'signed_out');
        return;
      }
      if (!res.ok) {
        dropped(mine);
        return;
      }
      const type = String(res.headers?.get?.('content-type') || '');
      if (!type.includes('text/event-stream')) {
        const env = (await res.json().catch(() => null))?.['subsonic-response'];
        if (mine !== generation) return;
        if (STOP_CODES.has(Number(env?.error?.code))) halt('stopped', 'signed_out');
        else dropped(mine);
        return;
      }
      const reader = res.body?.getReader?.();
      if (!reader) {
        dropped(mine);
        return;
      }
      const decoder = new TextDecoder();
      const parser = createSseParser((name, data) => {
        if (mine === generation) receive(name, data);
      });
      armIdle(mine);
      try {
        for (;;) {
          const { done, value } = await reader.read();
          if (mine !== generation) {
            reader.cancel?.()?.catch?.(() => {});
            return;
          }
          if (done) break;
          armIdle(mine);
          parser.push(decoder.decode(value, { stream: true }));
        }
      } catch { /* ignore */ }
      dropped(mine);
    }

    function receive(name, data) {
      let payload;
      try {
        payload = JSON.parse(data);
      } catch {
        return;
      }
      if (name === 'snapshot') {
        attempt = 0;
        setStatus('online');
        applyView(payload, true);
      } else if (name === 'devices') {
        applyView(payload, false);
      } else if (name === 'command') {
        handleCommand(payload);
      } else if (name === 'commandAck') {
        settle(payload);
      } else if (name === 'revoked') {
        halt('stopped', 'revoked');
      }
    }

    function applyView(payload, full) {
      const devices = full ? (payload.devices || []) : mergeDevices(view.devices, payload.devices);
      const now = mono();
      const anchors = new Map(devices.map(d => [d.deviceId, anchorFor(d, payload.serverNowMs, now)]));
      view = {
        selfDeviceId: payload.selfDeviceId || view.selfDeviceId,
        activeDeviceId: payload.activeDeviceId ?? null,
        activeRevision: Number(payload.activeRevision) || 0,
        serverNowMs: Number(payload.serverNowMs) || 0,
        devices,
        anchors,
        full,
      };
      onView?.(view);
    }

    function handleCommand(payload) {
      const id = String(payload?.commandId || '');
      if (!id || seen.includes(id)) return;
      seen.push(id);
      if (seen.length > SEEN_MAX) seen.shift();
      const system = payload.action?.type === 'pauseSystem';
      const run = () => Promise.resolve().then(() => onCommand?.(payload));
      const done = system ? run() : (inOrder = inOrder.catch(() => {}).then(run));
      done
        .catch(err => ({ ok: false, errorCode: 'failed', message: String(err?.message || '') }))
        .then(result => {
          if (system) return;
          const outcome = result || { ok: true };
          post('octoConnectAck', {
            commandId: id,
            fromDeviceId: payload.fromDeviceId || undefined,
            ok: Boolean(outcome.ok),
            errorCode: outcome.errorCode || undefined,
            message: outcome.message || undefined,
          }).catch(() => {});
        });
    }

    function settle(payload) {
      const entry = waiting.get(String(payload?.commandId || ''));
      if (!entry) return;
      waiting.delete(String(payload.commandId));
      if (entry.timer !== null) cancel(entry.timer);
      entry.resolve({ ok: Boolean(payload.ok), errorCode: payload.errorCode || '', message: payload.message || '' });
    }

    async function post(endpoint, body, { keepalive = false } = {}) {
      const url = client?.restUrl?.(endpoint) || '';
      if (!url || !doFetch) throw codeError('Sign in first.', 40);
      const res = await doFetch(url, {
        method: 'POST',
        headers: { ...deviceHeaders(identity), 'Content-Type': 'application/json' },
        body: JSON.stringify(body ?? {}),
        credentials: 'same-origin',
        keepalive,
      });
      if (!res.ok) throw codeError(`Server returned HTTP ${res.status}.`, 0);
      const env = (await res.json().catch(() => null))?.['subsonic-response'];
      if (!env) throw codeError('Unexpected response from server.', 0);
      if (env.status !== 'ok') {
        const err = codeError(env.error?.message || 'Request failed.', Number(env.error?.code) || 0);
        if (STOP_CODES.has(err.code)) halt('stopped', 'signed_out');
        throw err;
      }
      return env.octoConnect || {};
    }

    function command(targetDeviceId, action, { commandId: reuse = '' } = {}) {
      commandCount += 1;
      const commandId = reuse || `w${Date.now().toString(36)}-${commandCount}-${randomHex(3)}`;
      return new Promise(done => {
        const resolve = result => done({ ...result, commandId });
        const entry = { resolve, timer: null };
        waiting.set(commandId, entry);
        const fail = errorCode => {
          if (!waiting.has(commandId)) return;
          waiting.delete(commandId);
          if (entry.timer !== null) cancel(entry.timer);
          resolve({ ok: false, errorCode, message: '' });
        };
        entry.timer = later(() => fail('timeout'), ACK_TIMEOUT_MS);
        post('octoConnectCommand', { targetDeviceId, commandId, action })
          .then(reply => {
            if (!reply.accepted) fail(reply.errorCode || 'failed');
          })
          .catch(err => fail(err.code === 10 ? 'bad_request' : 'unreachable'));
      });
    }

    function transfer(toDeviceId, { fromDeviceId = undefined, play = true } = {}) {
      return post('octoConnectTransfer', { fromDeviceId, toDeviceId, play })
        .catch(() => ({ ok: false, errorCode: 'unreachable' }));
    }

    function publish(report) {
      if (status !== 'online') return Promise.resolve(null);
      return post('octoConnectState', report).catch(() => null);
    }

    function start() {
      if (running) return;
      running = true;
      stopReason = '';
      attempt = 0;
      open();
    }

    function stop() {
      halt('off', 'off');
    }

    function leave() {
      const wasRunning = running || status === 'online';
      halt('off', 'left');
      if (!wasRunning) return;
      post('octoConnectLeave', {}, { keepalive: true }).catch(() => {});
    }

    function reconnect() {
      if (!running) {
        resume();
        return;
      }
      clearTimers();
      controller?.abort?.();
      attempt = 0;
      open();
    }

    function resume() {
      if (!running) {
        if (stopReason === 'revoked' || stopReason === 'signed_out' || stopReason === 'off') return;
        start();
        return;
      }
      if (status === 'online') return;
      clearTimers();
      controller?.abort?.();
      attempt = 0;
      open();
    }

    return {
      start,
      stop,
      leave,
      resume,
      reconnect,
      command,
      transfer,
      publish,
      getView: () => view,
      getStatus: () => status,
      getStopReason: () => stopReason,
      isOnline: () => status === 'online',
      monoNow: mono,
    };
  }

  function sleepOf(snap) {
    const mode = snap?.sleepMode || 'off';
    if (mode === 'endOfTrack') return { kind: 'end_of_track' };
    const left = Number(snap?.sleepRemainingSec) || 0;
    if (mode !== 'off' && mode !== 'endOfAlbum' && left > 0) {
      return { kind: 'time', endsAtServerMs: Date.now() + left * 1000 };
    }
    return null;
  }

  function nowPlayingOf(track, radio, measuredSec = 0) {
    if (radio) {
      const stationId = radio.id !== undefined && radio.id !== null && !String(radio.id).includes('://') ? String(radio.id) : null;
      const stationUuid = radio.stationuuid || radio.uuid || null;
      return {
        trackId: null,
        title: String(radio.name || 'Radio'),
        artist: '',
        album: '',
        coverArtId: null,
        durationMs: 0,
        kind: 'radio',
        playableRemotely: Boolean(stationId || stationUuid),
        stationId,
        stationUuid,
        stationName: radio.name ? String(radio.name) : null,
      };
    }
    if (!track) return null;
    return {
      trackId: String(track.id),
      title: String(track.title || ''),
      artist: String(track.artist || ''),
      album: String(track.album || ''),
      coverArtId: track.coverArt ? String(track.coverArt) : null,
      durationMs: Math.round(((Number(track.duration) || 0) > 0 ? Number(track.duration) : (Number(measuredSec) || 0)) * 1000),
      kind: track.outside || track.octoOutside ? 'outside' : 'library',
      playableRemotely: true,
      stationId: null,
      stationUuid: null,
      stationName: null,
    };
  }

  function rowOf(track, index) {
    const now = nowPlayingOf(track, null);
    return {
      index,
      trackId: now.trackId,
      title: now.title,
      artist: now.artist,
      album: now.album,
      coverArtId: now.coverArtId,
      durationMs: now.durationMs,
      kind: now.kind,
      playableRemotely: true,
    };
  }

  function queueWindow(queue, index) {
    const count = queue.length;
    const at = Math.max(0, index);
    const offset = count > QUEUE_IDS_MAX ? Math.max(0, Math.min(at - KEEP_BEFORE, count - QUEUE_IDS_MAX)) : 0;
    const ids = queue.slice(offset, offset + QUEUE_IDS_MAX).map(t => String(t.id));
    const first = Math.max(0, at - ROWS_BEFORE);
    const rows = queue.slice(first, first + ROWS_MAX).map((t, i) => rowOf(t, first + i));
    return { queueCount: count, queueWindowOffset: offset, queueTrackIds: ids, localTrackOffsets: [], queueTracks: rows };
  }

  function trackFromRow(row) {
    return {
      id: String(row.trackId || ''),
      title: String(row.title || ''),
      artist: String(row.artist || ''),
      album: String(row.album || ''),
      coverArt: row.coverArtId || undefined,
      duration: (Number(row.durationMs) || 0) / 1000,
    };
  }

  function tracksFromTransfer(action) {
    const ids = Array.isArray(action?.queueTrackIds) ? action.queueTrackIds.map(String) : [];
    const rows = new Map((action?.queueTracks || []).map(row => [Number(row.index), row]));
    const start = Number(action?.startIndex) || 0;
    return ids.map((id, i) => {
      const row = rows.get(i);
      if (row && String(row.trackId || '') === id) return trackFromRow(row);
      if (i === start && action.current && String(action.current.trackId || '') === id) return trackFromRow(action.current);
      return { id, title: '', artist: '', album: '', duration: 0, connectPending: true };
    });
  }

  function createBridge({
    connect,
    engine,
    client,
    identity,
    settings,
    resolveStation = null,
    onNotice = null,
    onBlocked = null,
    timers = null,
    userActivated = () => true,
  } = {}) {
    const later = timers?.setTimeout || ((fn, ms) => setTimeout(fn, ms));
    const cancel = timers?.clearTimeout || (id => clearTimeout(id));
    const every = timers?.setInterval || ((fn, ms) => setInterval(fn, ms));
    const stopEvery = timers?.clearInterval || (id => clearInterval(id));
    let queueSig = '';
    let queueIdsSig = '';
    let queueRevision = 0;
    let carryQueue = true;
    let lastPlaying = Boolean(engine.getSnapshot().playing);
    let lastKey = '';
    let lastPositionMs = 0;
    let lastPositionAt = 0;
    let remoteStart = false;
    let remoteStartTimer = null;
    let pendingExplicit = false;
    let selfActiveRevision = 0;
    let blocked = false;
    let debounce = null;
    let heartbeat = null;
    const startWaiters = new Set();

    function capabilities() {
      return {
        canReceivePlayback: true,
        canControlVolume: true,
        canPlayOutside: true,
        canPlayRadio: true,
        autoplayRestricted: !userActivated(),
      };
    }

    function report(snap, explicit) {
      const radio = snap.activeRadio || null;
      const queue = radio ? [] : (snap.queue || []);
      const index = radio ? -1 : Number(snap.index);
      const slice = queueWindow(queue, index);
      const idsSig = `${slice.queueWindowOffset}\n${slice.queueTrackIds.join('\n')}\n${queue.length}`;
      const sig = `${idsSig}\n${slice.queueTracks?.[0]?.index ?? -1}`;
      const body = {
        playing: Boolean(snap.playing),
        buffering: Boolean(snap.loading),
        positionMs: Math.round((Number(snap.currentTime) || 0) * 1000),
        playbackRate: Number(snap.playbackRate) || 1,
        volume: Number(snap.volume) || 0,
        muted: Boolean(snap.muted),
        shuffle: Boolean(snap.shuffle),
        repeat: ['off', 'all', 'one'].includes(snap.repeat) ? snap.repeat : 'off',
        sleepTimer: sleepOf(snap),
        current: nowPlayingOf(snap.track, radio, snap.duration),
        queueIndex: index >= 0 ? index : null,
        name: identity.name,
        platform: 'web',
        capabilities: capabilities(),
        explicitPlay: Boolean(explicit),
      };
      if (sig !== queueSig || carryQueue) {
        if (idsSig !== queueIdsSig) queueRevision = Math.max(queueRevision + 1, Date.now());
        queueSig = sig;
        queueIdsSig = idsSig;
        carryQueue = false;
        Object.assign(body, slice, { queueRevision });
      }
      return body;
    }

    function send(snap, explicit = false) {
      if (debounce !== null) cancel(debounce);
      debounce = null;
      if (!settings.enabled() || !connect.isOnline()) return;
      lastPositionMs = (Number(snap.currentTime) || 0) * 1000;
      lastPositionAt = Date.now();
      connect.publish(report(snap, explicit));
    }

    function keyOf(snap) {
      const track = snap.activeRadio ? `radio:${snap.activeRadio.name}` : (snap.track?.id || '');
      const order = (snap.queue || []).map(t => t?.id ?? '').join(',');
      const lengthKnown = (Number(snap.duration) || 0) > 0;
      return [track, snap.index, Boolean(snap.loading), snap.shuffle, snap.repeat, snap.volume, snap.muted, snap.sleepMode, lengthKnown, order].join('|');
    }

    function changed(snap) {
      const playing = Boolean(snap.playing);
      if (playing !== lastPlaying) {
        const explicit = playing && !remoteStart;
        lastPlaying = playing;
        if (playing) clearRemoteStart();
        pendingExplicit = explicit ? !connect.isOnline() : (playing && pendingExplicit);
        lastKey = keyOf(snap);
        send(snap, explicit);
        syncHeartbeat(playing);
        finishStarts(snap);
        return;
      }
      finishStarts(snap);
      const key = keyOf(snap);
      if (key === lastKey) return;
      lastKey = key;
      if (debounce !== null) cancel(debounce);
      debounce = later(() => send(engine.getSnapshot()), REPORT_DEBOUNCE_MS);
    }

    function ticked(snap) {
      if (!connect.isOnline() || !settings.enabled()) return;
      const now = (Number(snap.currentTime) || 0) * 1000;
      const expected = lastPositionMs + (snap.playing ? (Date.now() - lastPositionAt) * (Number(snap.playbackRate) || 1) : 0);
      if (Math.abs(now - expected) > SEEK_JUMP_MS) send(snap);
    }

    function syncHeartbeat(playing) {
      if (playing && heartbeat === null) heartbeat = every(() => send(engine.getSnapshot()), HEARTBEAT_MS);
      if (!playing && heartbeat !== null) {
        stopEvery(heartbeat);
        heartbeat = null;
      }
    }

    function connected() {
      carryQueue = true;
      lastKey = '';
      const snap = engine.getSnapshot();
      const explicit = pendingExplicit && Boolean(snap.playing);
      pendingExplicit = false;
      send(snap, explicit);
    }

    function viewed(view) {
      if (!view?.selfDeviceId) return;
      if (view.activeDeviceId === view.selfDeviceId) {
        selfActiveRevision = Math.max(selfActiveRevision, Number(view.activeRevision) || 0);
        return;
      }
      if (!view.full || !selfActiveRevision || !view.activeDeviceId || pendingExplicit) return;
      if ((Number(view.activeRevision) || 0) <= selfActiveRevision) return;
      selfActiveRevision = Number(view.activeRevision) || 0;
      if (!engine.getSnapshot().playing || !settings.pauseWhenElsewhere()) return;
      const by = view.devices?.find(d => d.deviceId === view.activeDeviceId)?.name || 'another device';
      engine.pause();
      onNotice?.(`Paused here. ${by} started playing`, { kind: 'elsewhere', byDeviceName: by });
    }

    function clearRemoteStart() {
      remoteStart = false;
      if (remoteStartTimer !== null) cancel(remoteStartTimer);
      remoteStartTimer = null;
    }

    function markRemoteStart() {
      clearRemoteStart();
      remoteStart = true;
      blocked = false;
      remoteStartTimer = later(clearRemoteStart, START_WAIT_MS * 2);
    }

    function finishStarts(snap) {
      for (const check of Array.from(startWaiters)) check(snap);
    }

    function started() {
      return new Promise(resolve => {
        let timer = null;
        const finish = result => {
          if (!startWaiters.has(check)) return;
          startWaiters.delete(check);
          if (timer !== null) cancel(timer);
          resolve(result);
        };
        const check = snap => {
          if (blocked) finish({ ok: false, errorCode: 'autoplay_blocked', message: 'This browser needs a click before it plays.' });
          else if (snap.playing) finish({ ok: true });
        };
        startWaiters.add(check);
        timer = later(() => finish(blocked
          ? { ok: false, errorCode: 'autoplay_blocked', message: 'This browser needs a click before it plays.' }
          : { ok: true }), START_WAIT_MS);
        check(engine.getSnapshot());
      });
    }

    function playBlocked() {
      if (!remoteStart) return false;
      blocked = true;
      clearRemoteStart();
      finishStarts(engine.getSnapshot());
      onBlocked?.();
      return true;
    }

    async function resolveTracks(ids) {
      const list = (Array.isArray(ids) ? ids : []).map(String).filter(Boolean);
      const found = new Map();
      let next = 0;
      async function worker() {
        while (next < list.length) {
          const id = list[next];
          next += 1;
          if (found.has(id)) continue;
          const song = await client.getSong?.(id).catch(() => null);
          if (song) found.set(id, song);
        }
      }
      await Promise.all(Array.from({ length: Math.min(RESOLVE_AT_ONCE, list.length) }, worker));
      return list.map(id => found.get(id)).filter(Boolean);
    }

    function fillPending(tracks) {
      const ids = Array.from(new Set(tracks.filter(t => t.connectPending).map(t => t.id)));
      if (!ids.length) return;
      let next = 0;
      async function worker() {
        while (next < ids.length) {
          const id = ids[next];
          next += 1;
          const song = await client.getSong?.(id).catch(() => null);
          if (song) engine.updateTrackMetadata(id, { ...song, connectPending: false });
        }
      }
      for (let i = 0; i < Math.min(RESOLVE_AT_ONCE, ids.length); i += 1) worker();
    }

    function revisionMatches(action) {
      return action.expectedQueueRevision === undefined || Number(action.expectedQueueRevision) === queueRevision;
    }

    function pausedBy(command) {
      const action = command.action || {};
      const by = String(action.byDeviceName || 'another device');
      if (action.reason === 'transfer_expired') {
        engine.pause();
        return;
      }
      if (action.reason === 'transferred') {
        engine.pause();
        onNotice?.(`Playback moved to ${by}`, { kind: 'moved', byDeviceName: by, byDeviceId: String(command.fromDeviceId || '') });
        return;
      }
      if (!settings.pauseWhenElsewhere()) return;
      const snap = engine.getSnapshot();
      if (!snap.playing && !snap.loading) return;
      engine.pause();
      onNotice?.(`Paused here. ${by} started playing`, { kind: 'elsewhere', byDeviceName: by });
    }

    async function takeOver(command) {
      const action = command.action || {};
      const expires = Number(action.expiresAtServerMs) || 0;
      if (expires && Number(command.serverNowMs) > expires) return { ok: false, errorCode: 'transfer_expired' };
      const play = action.play !== false;
      if (action.radioStationId || action.radioStationUuid) {
        const station = await resolveStation?.({ stationId: action.radioStationId, stationUuid: action.radioStationUuid });
        if (!station) return { ok: false, errorCode: 'station_not_found', message: "This station isn't saved on the server." };
        if (play) markRemoteStart();
        engine.playRadio(station);
        if (!play) engine.pause();
        return play ? started() : { ok: true };
      }
      const tracks = tracksFromTransfer(action);
      if (!tracks.length) return { ok: false, errorCode: 'nothing_to_play' };
      if (play) markRemoteStart();
      engine.adoptQueue(tracks, Number(action.startIndex) || 0, {
        startAt: (Number(action.positionMs) || 0) / 1000,
        play,
        shuffle: Boolean(action.shuffle),
        repeat: action.repeat || 'off',
      });
      if (action.sleepTimer?.kind === 'end_of_track') engine.setSleepTimer('endOfTrack');
      else if (action.sleepTimer?.kind === 'time') engine.setSleepTimerUntil(Number(action.sleepTimer.endsAtServerMs) || 0);
      fillPending(tracks);
      const skipped = Number(action.skippedLocalCount) || 0;
      if (skipped > 0) {
        onNotice?.(skipped === 1
          ? `1 song stayed on ${action.fromDeviceName || 'the other device'}: it's only on that device.`
          : `${skipped} songs stayed on ${action.fromDeviceName || 'the other device'}: they're only on that device.`, { kind: 'skipped' });
      }
      return play ? started() : { ok: true };
    }

    async function apply(command) {
      const action = command?.action || {};
      if (!settings.enabled() && action.type !== 'pauseSystem') return { ok: false, errorCode: 'remote_off', message: 'Remote control is off on this browser.' };
      const snap = engine.getSnapshot();
      switch (action.type) {
        case 'pauseSystem':
          pausedBy(command);
          return { ok: true };
        case 'loadTransfer':
          return takeOver(command);
        case 'play':
          if (snap.playing) return { ok: true };
          markRemoteStart();
          engine.play();
          return started();
        case 'togglePlay':
          if (snap.playing) {
            engine.pause();
            return { ok: true };
          }
          markRemoteStart();
          engine.togglePlay();
          return started();
        case 'pause':
        case 'stop':
          engine.pause();
          return { ok: true };
        case 'next':
          engine.next();
          return { ok: true };
        case 'previous':
          engine.prev();
          return { ok: true };
        case 'seek':
          engine.seek((Number(action.positionMs) || 0) / 1000);
          return { ok: true };
        case 'setVolume': {
          const volume = Math.max(0, Math.min(1, Number(action.volume)));
          if (Number.isFinite(volume)) engine.setVolume(volume);
          const now = engine.getSnapshot();
          if (action.muted === true && !now.muted) engine.toggleMute();
          if (action.muted === false && now.muted && volume > 0) engine.toggleMute();
          return { ok: true };
        }
        case 'stepVolume': {
          const delta = Number(action.delta) || 0;
          if (snap.muted) {
            if (delta > 0) engine.setVolume(Math.min(snap.volume > 0 ? snap.volume : 0.15, 0.15));
            return { ok: true };
          }
          engine.setVolume(Math.max(0, Math.min(1, (Number(snap.volume) || 0) + delta)));
          return { ok: true };
        }
        case 'setShuffle':
          engine.setShuffle(Boolean(action.enabled));
          return { ok: true };
        case 'setRepeat':
          engine.setRepeat(action.mode);
          return { ok: true };
        case 'jumpTo': {
          const index = Number(action.index);
          if (!Number.isInteger(index) || index < 0 || index >= snap.queue.length) return { ok: false, errorCode: 'stale_revision' };
          if (action.trackId && String(snap.queue[index]?.id) !== String(action.trackId)) return { ok: false, errorCode: 'stale_revision' };
          markRemoteStart();
          engine.jumpTo(index);
          return started();
        }
        case 'playTracks': {
          const ids = (Array.isArray(action.trackIds) ? action.trackIds : []).map(String).filter(Boolean);
          const wanted = Math.max(0, Math.min(Number(action.startIndex) || 0, ids.length - 1));
          const first = ids.length ? await client.getSong?.(ids[wanted]).catch(() => null) : null;
          let tracks;
          let startIndex;
          if (first) {
            tracks = ids.map((id, i) => (i === wanted ? first : { id, title: '', artist: '', album: '', duration: 0, connectPending: true }));
            startIndex = wanted;
          } else {
            tracks = await resolveTracks(ids.slice(wanted));
            startIndex = 0;
          }
          if (!tracks.length) return { ok: false, errorCode: 'not_found', message: "Those songs aren't on this server." };
          markRemoteStart();
          if (action.shuffle) {
            engine.setShuffle(true);
            engine.playTracks(tracks, startIndex);
          } else {
            engine.adoptQueue(tracks, startIndex, {
              startAt: (Number(action.positionMs) || 0) / 1000,
              play: true,
              shuffle: false,
              repeat: snap.repeat,
            });
          }
          fillPending(tracks);
          return started();
        }
        case 'playNext': {
          const tracks = await resolveTracks(action.trackIds);
          if (!tracks.length) return { ok: false, errorCode: 'not_found' };
          for (const track of tracks.slice().reverse()) engine.playNext(track);
          return { ok: true };
        }
        case 'addToQueue': {
          const tracks = await resolveTracks(action.trackIds);
          if (!tracks.length) return { ok: false, errorCode: 'not_found' };
          engine.enqueue(tracks);
          return { ok: true };
        }
        case 'moveQueueItem':
          if (!revisionMatches(action)) return { ok: false, errorCode: 'stale_revision' };
          engine.moveTrack(Number(action.fromIndex), Number(action.toIndex));
          return { ok: true };
        case 'removeQueueItem': {
          const index = Number(action.index);
          if (!revisionMatches(action)) return { ok: false, errorCode: 'stale_revision' };
          if (action.trackId && String(snap.queue[index]?.id) !== String(action.trackId)) return { ok: false, errorCode: 'stale_revision' };
          engine.removeAt(index);
          return { ok: true };
        }
        case 'clearUpcoming':
          engine.clearUpcoming();
          return { ok: true };
        case 'playRadio': {
          const station = await resolveStation?.({ stationId: action.stationId, stationUuid: action.stationUuid });
          if (!station) return { ok: false, errorCode: 'station_not_found', message: "This station isn't saved on the server." };
          markRemoteStart();
          engine.playRadio(station);
          return started();
        }
        case 'cancelSleepTimer':
          engine.setSleepTimer('off');
          return { ok: true };
        default:
          return { ok: false, errorCode: 'unsupported', message: 'This browser cannot do that yet.' };
      }
    }

    function stopped() {
      syncHeartbeat(false);
      if (debounce !== null) cancel(debounce);
      debounce = null;
      clearRemoteStart();
    }

    return {
      changed,
      ticked,
      connected,
      viewed,
      apply,
      playBlocked,
      stopped,
      queueRevision: () => queueRevision,
      reportOf: (snap, explicit = false) => report(snap, explicit),
    };
  }

  function platformWord(platform) {
    return PLATFORM_WORDS[platform] || 'device';
  }

  function remoteSnapshot(device, anchor, monoMs, held = null) {
    if (!device) return null;
    const current = device.current || null;
    const radio = current?.kind === 'radio'
      ? { name: current.stationName || current.title || 'Radio', streamUrl: `station:${current.stationId || current.stationUuid || ''}` }
      : null;
    const track = !radio && current ? {
      id: String(current.trackId || ''),
      title: current.title || '',
      artist: current.artist || '',
      album: current.album || '',
      coverArt: current.coverArtId || undefined,
      duration: (Number(current.durationMs) || 0) / 1000,
      kind: current.kind,
    } : null;
    const rows = (device.queueTracks || []).slice().sort((a, b) => a.index - b.index);
    const queue = rows.map(row => ({ ...trackFromRow(row), connectIndex: row.index }));
    const at = rows.findIndex(row => row.index === device.queueIndex);
    const positionMs = held ?? positionAt(device, anchor, monoMs);
    return {
      remote: true,
      deviceId: device.deviceId,
      deviceName: device.name,
      queue,
      queueTotal: Number(device.queueCount) || queue.length,
      history: [],
      index: at,
      track,
      activeRadio: radio,
      radioFailed: false,
      radioSession: null,
      radioRetuning: false,
      playing: Boolean(device.playing),
      loading: Boolean(device.buffering),
      shuffle: Boolean(device.shuffle),
      repeat: device.repeat || 'off',
      volume: device.volume === null || device.volume === undefined ? 0 : Number(device.volume),
      muted: Boolean(device.muted),
      currentTime: positionMs / 1000,
      duration: (Number(current?.durationMs) || 0) / 1000,
      quality: { key: 'remote', shortLabel: device.name || 'Remote' },
      streamSpec: null,
      isTranscoded: false,
      playbackRate: Number(device.playbackRate) || 1,
      dspActive: false,
      replayGain: null,
      sleepMode: device.sleepTimer?.kind === 'end_of_track' ? 'endOfTrack' : (device.sleepTimer ? 'remote' : 'off'),
      sleepRemainingSec: device.sleepTimer?.endsAtServerMs ? Math.max(0, Math.round((device.sleepTimer.endsAtServerMs - Date.now()) / 1000)) : 0,
      outputSampleRate: 0,
      outputLabel: device.name || '',
      albumGaplessBypassed: false,
      signalPath: { status: 'idle' },
      canControlVolume: device.capabilities?.canControlVolume !== false,
    };
  }

  function createRemote({ connect, timers = null, onChange = null, onFailed = null } = {}) {
    const later = timers?.setTimeout || ((fn, ms) => setTimeout(fn, ms));
    const cancel = timers?.clearTimeout || (id => clearTimeout(id));
    let target = null;
    let optimistic = null;
    let optimisticRevision = null;
    let seekHold = null;
    let volumeTimer = null;
    let volumeNext = null;
    let seekTimer = null;
    let seekNext = 0;

    function view() {
      return connect.getView();
    }

    let held = null;

    function reconnecting() {
      return typeof connect.getStatus === 'function' && connect.getStatus() !== 'online';
    }

    function remember(d) {
      const anchor = view().anchors?.get(d.deviceId) || null;
      held = { device: d, anchor };
    }

    function frozen() {
      if (!held) return null;
      if (held.device.online !== false) {
        const now = connect.monoNow();
        const positionMs = positionAt(held.device, held.anchor, now);
        held = { device: { ...held.device, online: false }, anchor: { positionMs, monoMs: now } };
      }
      return held.device;
    }

    function device() {
      if (!target) return null;
      const found = view().devices.find(d => d.deviceId === target) || null;
      if (found) {
        remember(found);
        return found;
      }
      return reconnecting() ? frozen() : null;
    }

    function anchorOf(d) {
      return view().anchors?.get(d.deviceId) || (held?.device.deviceId === d.deviceId ? held.anchor : undefined);
    }

    function targetId() {
      return target;
    }

    function snapshot() {
      const d = device();
      if (!d) return null;
      const now = connect.monoNow();
      let heldPosition = null;
      if (seekHold) {
        const settled = d.revision > seekHold.revision || now - seekHold.at > SEEK_SETTLE_MS;
        if (settled) seekHold = null;
        else heldPosition = seekHold.positionMs + (d.playing ? (now - seekHold.at) * (Number(d.playbackRate) || 1) : 0);
      }
      return remoteSnapshot(optimistic ? { ...d, ...optimistic } : d, anchorOf(d), now, heldPosition);
    }

    function control(deviceId) {
      target = deviceId || null;
      optimistic = null;
      seekHold = null;
      held = null;
      onChange?.();
    }

    function release() {
      control(null);
    }

    function viewChanged() {
      if (!target) return;
      const v = view();
      if (!v.devices.some(d => d.deviceId === target)) {
        if (reconnecting()) {
          onChange?.({ reconnecting: true });
          return;
        }
        const name = held?.device.name || '';
        target = null;
        optimistic = null;
        seekHold = null;
        held = null;
        onChange?.({ lost: true, name });
        return;
      }
      if (optimistic && device()?.revision !== optimisticRevision) optimistic = null;
      onChange?.();
    }

    async function send(action, guess = null, commandId = '') {
      const d = device();
      if (!d) return { ok: false, errorCode: 'target_offline' };
      if (reconnecting()) {
        const result = { ok: false, errorCode: 'not_connected' };
        onFailed?.(d, action, result);
        return result;
      }
      if (guess) {
        optimistic = { ...(optimistic || {}), ...guess };
        optimisticRevision = d.revision;
        onChange?.();
      }
      const result = await connect.command(d.deviceId, action, { commandId });
      if (!result.ok) {
        optimistic = null;
        seekHold = null;
        onChange?.();
        const settled = action.type === 'togglePlay' && guess
          ? { type: guess.playing ? 'play' : 'pause' }
          : action;
        result.retry = () => send(settled, guess, settled === action ? result.commandId : '');
        onFailed?.(d, action, result);
      }
      return result;
    }

    function seek(seconds) {
      const d = device();
      if (!d) return;
      const positionMs = Math.max(0, Math.round((Number(seconds) || 0) * 1000));
      seekHold = { positionMs, at: connect.monoNow(), revision: d.revision };
      onChange?.();
      seekNext = positionMs;
      if (seekTimer !== null) return;
      send({ type: 'seek', positionMs });
      seekTimer = later(() => {
        seekTimer = null;
        if (seekNext !== positionMs) send({ type: 'seek', positionMs: seekNext });
      }, VOLUME_THROTTLE_MS);
    }

    function setVolume(volume) {
      const value = Math.max(0, Math.min(1, Number(volume) || 0));
      optimistic = { ...(optimistic || {}), volume: value, muted: value <= 0 };
      optimisticRevision = device()?.revision ?? null;
      onChange?.();
      volumeNext = value;
      if (volumeTimer !== null) return;
      volumeTimer = later(() => {
        volumeTimer = null;
        const next = volumeNext;
        send({ type: 'setVolume', volume: next, muted: next <= 0 });
      }, VOLUME_THROTTLE_MS);
    }

    function queueRow(i) {
      const snap = snapshot();
      return snap?.queue?.[i] || null;
    }

    const actions = {
      togglePlay: () => {
        const d = device();
        return send({ type: 'togglePlay' }, d ? { playing: !d.playing } : null);
      },
      play: () => send({ type: 'play' }, { playing: true }),
      pause: () => send({ type: 'pause' }, { playing: false }),
      next: () => send({ type: 'next' }),
      prev: () => send({ type: 'previous' }),
      seek,
      setVolume,
      toggleMute: () => {
        const d = device();
        if (!d) return null;
        return send({ type: 'setVolume', volume: d.muted ? Math.max(0.15, Number(d.volume) || 0.15) : Number(d.volume) || 0, muted: !d.muted }, { muted: !d.muted });
      },
      toggleShuffle: () => {
        const d = device();
        if (!d) return null;
        return send({ type: 'setShuffle', enabled: !d.shuffle }, { shuffle: !d.shuffle });
      },
      cycleRepeat: () => {
        const d = device();
        if (!d) return null;
        const mode = d.repeat === 'off' ? 'all' : d.repeat === 'all' ? 'one' : 'off';
        return send({ type: 'setRepeat', mode }, { repeat: mode });
      },
      jumpTo: i => {
        const row = queueRow(i);
        if (!row) return null;
        return send({ type: 'jumpTo', index: row.connectIndex, trackId: row.id });
      },
      moveTrack: (from, to) => {
        const a = queueRow(from);
        const b = queueRow(to);
        const d = device();
        if (!a || !b || !d) return null;
        return send({ type: 'moveQueueItem', fromIndex: a.connectIndex, toIndex: b.connectIndex, expectedQueueRevision: d.queueRevision });
      },
      removeAt: i => {
        const row = queueRow(i);
        const d = device();
        if (!row || !d) return null;
        return send({ type: 'removeQueueItem', index: row.connectIndex, trackId: row.id, expectedQueueRevision: d.queueRevision });
      },
      clearQueue: () => send({ type: 'clearUpcoming' }),
      playTracks: (tracks, startIndex = 0) => {
        const list = tracks || [];
        const start = Math.max(0, Math.min(Number(startIndex) || 0, list.length - 1));
        const offset = Math.max(0, Math.min(start - KEEP_BEFORE, list.length - QUEUE_IDS_MAX));
        const slice = list.slice(offset, offset + QUEUE_IDS_MAX);
        const at = start - offset;
        const kept = slice.map((t, i) => ({ id: t?.id ? String(t.id) : '', i })).filter(x => x.id);
        const keptStart = Math.max(0, kept.findIndex(x => x.i >= at));
        return send({ type: 'playTracks', trackIds: kept.map(x => x.id), startIndex: keptStart });
      },
      playNext: track => (track ? send({ type: 'playNext', trackIds: [String(track.id)] }) : null),
      enqueue: tracks => {
        const list = (Array.isArray(tracks) ? tracks : [tracks]).filter(Boolean).map(t => String(t.id));
        return list.length ? send({ type: 'addToQueue', trackIds: list.slice(0, 400) }) : null;
      },
      playRadio: station => {
        const stationId = station?.id !== undefined && station?.id !== null && !String(station.id).includes('://') ? String(station.id) : undefined;
        const stationUuid = station?.stationuuid || station?.uuid || undefined;
        if (!stationId && !stationUuid) return Promise.resolve({ ok: false, errorCode: 'radio_not_transferable' });
        return send({ type: 'playRadio', stationId, stationUuid });
      },
      setSleepTimer: () => send({ type: 'cancelSleepTimer' }),
    };

    return { control, release, targetId, device, snapshot, viewChanged, actions };
  }

  const ROUTED = ['togglePlay', 'play', 'pause', 'next', 'prev', 'seek', 'setVolume', 'toggleMute', 'toggleShuffle', 'cycleRepeat', 'jumpTo', 'moveTrack', 'removeAt', 'clearQueue', 'playTracks', 'playNext', 'enqueue', 'playRadio'];

  function routeEngine(engine, remote, { onLocalOnly = null } = {}) {
    const routed = { ...engine };
    for (const name of ROUTED) {
      routed[name] = (...args) => {
        if (remote.targetId() && typeof remote.actions[name] === 'function') return remote.actions[name](...args);
        return engine[name](...args);
      };
    }
    routed.getSnapshot = () => (remote.targetId() ? (remote.snapshot() || engine.getSnapshot()) : engine.getSnapshot());
    routed.captureQueueState = () => {
      const targetId = remote.targetId();
      if (!targetId) return engine.captureQueueState();
      const d = remote.device() || {};
      const ids = (d.queueTrackIds || []).map(String);
      const at = (Number(d.queueIndex) || 0) - (Number(d.queueWindowOffset) || 0);
      const upcoming = ids.slice(Math.max(0, at + 1));
      return { remoteDeviceId: targetId, upcoming, queue: upcoming };
    };
    routed.restoreQueueState = prev => {
      if (prev?.remoteDeviceId) {
        if (remote.targetId() !== prev.remoteDeviceId || !prev.upcoming.length) return null;
        return remote.actions.enqueue(prev.upcoming.map(id => ({ id })));
      }
      if (remote.targetId()) return null;
      return engine.restoreQueueState(prev);
    };
    routed.startSongRadio = (...args) => {
      if (remote.targetId()) {
        onLocalOnly?.('startSongRadio', args);
        return Promise.resolve(null);
      }
      return engine.startSongRadio(...args);
    };
    routed.setSleepTimer = mode => {
      if (!remote.targetId()) return engine.setSleepTimer(mode);
      if (mode === 'off') return remote.actions.setSleepTimer('off');
      onLocalOnly?.('setSleepTimer');
      return null;
    };
    routed.local = engine;
    return routed;
  }

  root.OctoConnect = {
    INSTALL_KEY,
    NAME_KEY,
    TAB_KEY,
    SETTINGS_KEY,
    IDLE_MS,
    ACK_TIMEOUT_MS,
    SEEK_SETTLE_MS,
    BACKOFF_MS,
    START_WAIT_MS,
    QUEUE_IDS_MAX,
    browserName,
    cleanName,
    loadIdentity,
    deviceHeaders,
    loadSettings,
    saveSettings,
    createSseParser,
    anchorFor,
    positionAt,
    mergeDevices,
    nowPlayingOf,
    queueWindow,
    tracksFromTransfer,
    remoteSnapshot,
    platformWord,
    createConnect,
    createBridge,
    createRemote,
    routeEngine,
  };
})(typeof window !== 'undefined' ? window : globalThis);
