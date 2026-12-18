// Octo Connect in the web player: this browser's device identity and headers, its live event
// stream to the server (with every install's place), commands to the person's other devices and
// their answers, take-here, the bridge that reports this browser's playback and carries out what
// other devices ask (a move waits for real sound), and the remote that shows and steers another
// device from this one and lets go with its place when that device goes away.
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
  const HEARTBEAT_MS = 10000;
  const PAUSED_HEARTBEAT_MS = 60000;
  const REPORT_DEBOUNCE_MS = 250;
  const VOLUME_THROTTLE_MS = 80;
  const COMMAND_WAIT_MS = 1500;
  const START_WAIT_MS = 6000;
  const START_MARGIN_MS = 300;
  const START_CAP_MS = 30000;
  const PROGRESS_EVERY_MS = 2000;
  const IDLE_FAIL_MS = 2000;
  const REMOTE_START_WINDOW_MS = 32000;
  const REMOTE_COMMAND_WINDOW_MS = 8000;
  const SOUND_POLL_MS = 50;
  const SOUND_ADVANCE_MS = 100;
  const SOUND_SLACK_MS = 500;
  const RADIO_HOLD_MS = 300;
  const LEFTOVER_SEEK_MS = 750;
  const FLOOR_SAVE_MS = 15000;
  const LOST_AFTER_MS = 5000;
  const OWN_STOPS = new Set(['', 'left']);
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

  function placesOf(rows) {
    return rows.filter(row => row && typeof row.baseDeviceId === 'string' && row.baseDeviceId);
  }

  function timingLine(event, serverNowMs, trackId, positionMs) {
    root.console?.info?.(`connect-timing ${event} ${Math.round(Number(serverNowMs) || 0)} ${trackId || '-'} ${Math.round(Number(positionMs) || 0)}`);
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
    onUnknownTransfer = null,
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
    let drops = 0;
    let serverOffset = null;
    const onlineWaiters = new Set();
    const selfMoves = new Set();
    let selfMoveCount = 0;

    function emptyView() {
      return {
        selfDeviceId: '',
        activeDeviceId: null,
        activeRevision: 0,
        serverNowMs: 0,
        devices: [],
        anchors: new Map(),
        full: false,
        selfBaseDeviceId: '',
        places: null,
        placesUnavailable: false,
      };
    }

    function setStatus(next, reason = '') {
      if (status === next && reason === stopReason) return;
      status = next;
      if (reason) stopReason = reason;
      onStatus?.(status, stopReason);
      if (status === 'online') settleWaiters(true);
    }

    function settleWaiters(online) {
      for (const waiter of Array.from(onlineWaiters)) waiter(online);
    }

    function noteDrop() {
      drops += 1;
      settleWaiters(false);
    }

    function waitOnline(ms, dropsBefore = drops) {
      if (status === 'online') return Promise.resolve(true);
      if (drops > dropsBefore) return Promise.resolve(false);
      return new Promise(resolve => {
        let timer = null;
        const waiter = online => {
          onlineWaiters.delete(waiter);
          if (timer !== null) cancel(timer);
          resolve(online);
        };
        onlineWaiters.add(waiter);
        timer = later(() => waiter(false), ms);
      });
    }

    function beginSelfMove() {
      selfMoveCount += 1;
      selfMoves.add(selfMoveCount);
      return selfMoveCount;
    }

    function cancelSelfMoves() {
      selfMoves.clear();
    }

    function lateSelfMove(payload) {
      return payload?.action?.type === 'loadTransfer'
        && Boolean(view.selfDeviceId)
        && payload.fromDeviceId === view.selfDeviceId
        && selfMoves.size === 0;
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
      setStatus(nextStatus, reason);
      view = emptyView();
      onView?.(view);
      noteDrop();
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
      noteDrop();
      if (view.devices.length || view.places) {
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
      } else if (name === 'stale') {
        forgotten();
      }
    }

    function forgotten() {
      if (!running) return;
      clearTimers();
      controller?.abort?.();
      controller = null;
      generation += 1;
      setStatus('offline');
      noteDrop();
      if (view.devices.length || view.places) {
        view = emptyView();
        onView?.(view);
      }
      attempt = 0;
      open();
    }

    function applyView(payload, full) {
      const devices = full ? (payload.devices || []) : mergeDevices(view.devices, payload.devices);
      const now = mono();
      const anchors = new Map(devices.map(d => [d.deviceId, anchorFor(d, payload.serverNowMs, now)]));
      const serverNowMs = Number(payload.serverNowMs) || 0;
      if (serverNowMs > 0) serverOffset = serverNowMs - Date.now();
      view = {
        selfDeviceId: payload.selfDeviceId || view.selfDeviceId,
        activeDeviceId: payload.activeDeviceId ?? null,
        activeRevision: Number(payload.activeRevision) || 0,
        serverNowMs,
        devices,
        anchors,
        full,
        selfBaseDeviceId: payload.selfBaseDeviceId || view.selfBaseDeviceId || '',
        places: Array.isArray(payload.places) ? placesOf(payload.places) : view.places,
        placesUnavailable: payload.placesUnavailable === true,
      };
      onView?.(view);
    }

    function handleCommand(payload) {
      const id = String(payload?.commandId || '');
      if (!id || seen.includes(id)) return;
      seen.push(id);
      if (seen.length > SEEN_MAX) seen.shift();
      const system = payload.action?.type === 'pauseSystem';
      const run = () => Promise.resolve().then(() => (lateSelfMove(payload)
        ? { ok: false, errorCode: 'superseded' }
        : onCommand?.(payload)));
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
          }).then(reply => {
            if (reply?.errorCode === 'unknown_command' && outcome.ok && payload.action?.type === 'loadTransfer') onUnknownTransfer?.();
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
      const token = toDeviceId && toDeviceId === view.selfDeviceId ? beginSelfMove() : null;
      return post('octoConnectTransfer', { fromDeviceId, toDeviceId, play })
        .catch(() => ({ ok: false, errorCode: 'unreachable' }))
        .finally(() => {
          if (token !== null) selfMoves.delete(token);
        });
    }

    function takeHere(fromBaseDeviceId, expectTrackId, capabilities) {
      const token = beginSelfMove();
      return post('octoConnectResume', { fromBaseDeviceId, expectTrackId: expectTrackId ?? null, capabilities: capabilities || {} })
        .catch(err => ({ ok: false, errorCode: STOP_CODES.has(err?.code) ? 'signed_out' : 'unreachable' }))
        .finally(() => selfMoves.delete(token));
    }

    function progress(commandId, fromDeviceId) {
      return post('octoConnectAck', { commandId, fromDeviceId: fromDeviceId || undefined, progress: true }).catch(() => null);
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
      takeHere,
      progress,
      publish,
      cancelSelfMoves,
      waitOnline,
      drops: () => drops,
      selfMoveInFlight: () => selfMoves.size > 0,
      serverNow: () => (serverOffset === null ? null : Date.now() + serverOffset),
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
    onSound = null,
    onStartBegan = null,
    onStartEnded = null,
    saveQueue = null,
    timers = null,
    now = () => Date.now(),
    userActivated = () => true,
  } = {}) {
    const later = timers?.setTimeout || ((fn, ms) => setTimeout(fn, ms));
    const cancel = timers?.clearTimeout || (id => clearTimeout(id));
    const every = timers?.setInterval || ((fn, ms) => setInterval(fn, ms));
    const stopEvery = timers?.clearInterval || (id => clearInterval(id));
    let heartbeatPlaying = null;
    let claim = false;
    let listSerial = null;
    let playedOffline = false;
    let playedOfflineAt = 0;
    let serverOffset = 0;
    let startGen = 0;
    let run = null;
    let lastSoundedCommandId = '';
    let localStart = false;
    let floor = null;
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
        heartbeatMs: snap.playing ? HEARTBEAT_MS : PAUSED_HEARTBEAT_MS,
      };
      if (listSerial !== null) body.listSerial = listSerial;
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
      const separate = !settings.pauseWhenElsewhere();
      if (separate) {
        claim = false;
        pendingExplicit = false;
      }
      const claimed = !separate && claim;
      const offline = playedOffline;
      const offlineAt = playedOfflineAt;
      const body = report(snap, !separate && (explicit || claimed));
      if (offline) Object.assign(body, { playedOffline: true, playedOfflineAtServerMs: Math.round(offlineAt + serverOffset) });
      Promise.resolve(connect.publish(body)).then(reply => {
        if (reply?.ok !== true) return;
        if (claimed && body.playing) claim = false;
        if (offline && playedOfflineAt === offlineAt) playedOffline = false;
      }).catch(() => {});
    }

    function notePlayedOffline(snap) {
      if (connect.isOnline() || !settings.enabled()) return;
      if (!snap.playing && !lastPlaying) return;
      playedOffline = true;
      playedOfflineAt = Date.now();
    }

    function claimPlayback() {
      if (!settings.pauseWhenElsewhere()) return;
      claim = true;
      const snap = engine.getSnapshot();
      if (snap.playing) send(snap, false);
    }

    function listStarted() {
      listSerial = Math.max(Date.now(), (listSerial ?? 0) + 1);
    }

    function personPlayed({ newList = false } = {}) {
      bump('superseded');
      clearRemoteStart();
      lastSoundedCommandId = '';
      if (newList) listStarted();
    }

    function personPaused() {
      if (run) cancelStart();
    }

    function mediaProgress() {
      run?.ping?.();
    }

    function syncFloor(snap = engine.getSnapshot()) {
      const want = Boolean(snap.playing) && !connect.isOnline() && typeof saveQueue === 'function';
      if (want && floor === null) floor = every(() => saveQueue(), FLOOR_SAVE_MS);
      if (!want && floor !== null) {
        stopEvery(floor);
        floor = null;
      }
    }

    function keyOf(snap) {
      const track = snap.activeRadio ? `radio:${snap.activeRadio.name}` : (snap.track?.id || '');
      const order = (snap.queue || []).map(t => t?.id ?? '').join(',');
      const lengthKnown = (Number(snap.duration) || 0) > 0;
      return [track, snap.index, Boolean(snap.loading), snap.shuffle, snap.repeat, snap.volume, snap.muted, snap.sleepMode, lengthKnown, order].join('|');
    }

    function changed(snap) {
      notePlayedOffline(snap);
      const playing = Boolean(snap.playing);
      if (playing !== lastPlaying) {
        const separate = !settings.pauseWhenElsewhere();
        const explicit = playing && !remoteStart && !separate;
        lastPlaying = playing;
        if (playing) clearRemoteStart();
        pendingExplicit = separate
          ? false
          : (explicit ? !connect.isOnline() : (playing && pendingExplicit));
        if (separate) claim = false;
        lastKey = keyOf(snap);
        send(snap, explicit);
        if (settings.enabled() && connect.isOnline()) syncHeartbeat(playing);
        syncFloor(snap);
        if (!playing) timing('sound-stop', snap);
        else if (!run) timing('sound-start', snap);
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
      notePlayedOffline(snap);
      if (!connect.isOnline() || !settings.enabled()) return;
      const position = (Number(snap.currentTime) || 0) * 1000;
      const expected = lastPositionMs + (snap.playing ? (Date.now() - lastPositionAt) * (Number(snap.playbackRate) || 1) : 0);
      if (Math.abs(position - expected) > SEEK_JUMP_MS) send(snap);
    }

    function timing(event, snap) {
      const serverNow = connect.serverNow?.() ?? Date.now();
      timingLine(event, serverNow, snap?.track?.id || '', (Number(snap?.currentTime) || 0) * 1000);
    }

    function syncHeartbeat(playing) {
      if (heartbeat !== null && heartbeatPlaying === playing) return;
      if (heartbeat !== null) stopEvery(heartbeat);
      heartbeatPlaying = playing;
      heartbeat = every(() => send(engine.getSnapshot()), playing ? HEARTBEAT_MS : PAUSED_HEARTBEAT_MS);
    }

    function stopHeartbeat() {
      if (heartbeat !== null) stopEvery(heartbeat);
      heartbeat = null;
      heartbeatPlaying = null;
    }

    function connected() {
      carryQueue = true;
      lastKey = '';
      const snap = engine.getSnapshot();
      const separate = !settings.pauseWhenElsewhere();
      const explicit = !separate && pendingExplicit && Boolean(snap.playing);
      pendingExplicit = false;
      if (separate) claim = false;
      send(snap, explicit);
      syncHeartbeat(Boolean(snap.playing));
      syncFloor(snap);
    }

    function viewed(view) {
      if (Number(view?.serverNowMs) > 0) serverOffset = Number(view.serverNowMs) - Date.now();
      if (!view?.selfDeviceId) return;
      if (view.activeDeviceId === view.selfDeviceId) {
        selfActiveRevision = Math.max(selfActiveRevision, Number(view.activeRevision) || 0);
        return;
      }
      if (!settings.pauseWhenElsewhere()) {
        if (view.activeDeviceId) {
          selfActiveRevision = Math.max(selfActiveRevision, Number(view.activeRevision) || 0);
        }
        return;
      }
      if (!view.full || !selfActiveRevision || !view.activeDeviceId || pendingExplicit) return;
      if ((Number(view.activeRevision) || 0) <= selfActiveRevision) return;
      selfActiveRevision = Number(view.activeRevision) || 0;
      if (!engine.getSnapshot().playing) return;
      const by = view.devices?.find(d => d.deviceId === view.activeDeviceId)?.name || 'another device';
      engine.pause();
      onNotice?.(`Paused here. ${by} started playing`, { kind: 'elsewhere', byDeviceName: by });
    }

    function clearRemoteStart() {
      remoteStart = false;
      if (remoteStartTimer !== null) cancel(remoteStartTimer);
      remoteStartTimer = null;
    }

    function markRemoteStart(windowMs = REMOTE_COMMAND_WINDOW_MS) {
      clearRemoteStart();
      lastSoundedCommandId = '';
      remoteStart = true;
      blocked = false;
      remoteStartTimer = later(clearRemoteStart, windowMs);
    }

    function finishStarts(snap) {
      for (const check of Array.from(startWaiters)) check(snap);
    }

    const BLOCKED = Object.freeze({ ok: false, errorCode: 'autoplay_blocked', message: 'This browser needs a click before it plays.' });
    const NOT_PLAYABLE = Object.freeze({ ok: false, errorCode: 'not_playable', message: "This browser couldn't play that." });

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
          if (blocked) finish(BLOCKED);
          else if (snap.playing) finish({ ok: true });
        };
        startWaiters.add(check);
        timer = later(() => finish(blocked ? BLOCKED : { ok: true }), COMMAND_WAIT_MS);
        check(engine.getSnapshot());
      });
    }

    function playBlocked() {
      if (!remoteStart && !localStart) return false;
      const fromHere = localStart && !remoteStart;
      blocked = true;
      clearRemoteStart();
      localStart = false;
      finishStarts(engine.getSnapshot());
      if (!fromHere) onBlocked?.();
      return true;
    }

    function stopStart() {
      if (typeof engine.dropQueue === 'function') engine.dropQueue();
      else engine.pause();
    }

    function bump(why) {
      const mine = run;
      startGen += 1;
      run = null;
      if (!mine || mine.done) return;
      if (why === 'superseded') {
        mine.finish({ ok: false, errorCode: 'superseded' });
        return;
      }
      if (mine.started) stopStart();
      mine.finish({ ok: false, errorCode: why === 'cancelled' ? 'superseded' : 'target_slow' });
    }

    function abandonStart() {
      if (run) bump('abandoned');
    }

    function cancelStart() {
      clearRemoteStart();
      if (run) bump('cancelled');
    }

    function startWaitMs(action, serverNow) {
      const expires = Number(action.expiresAtServerMs) || 0;
      if (!expires || !serverNow) return START_WAIT_MS;
      return Math.max(0, Math.min(START_WAIT_MS, expires - serverNow() - START_MARGIN_MS));
    }

    function giveUpDelay(action, local, arrivedAt, serverNow) {
      const giveUpAt = Number(action.giveUpAtServerMs) || 0;
      if (!local && giveUpAt && serverNow) return Math.max(0, giveUpAt - START_MARGIN_MS - serverNow());
      return Math.max(0, arrivedAt + (local ? START_CAP_MS : startWaitMs(action, serverNow)) - now());
    }

    function placeMs(action, serverNow) {
      const base = Number(action.positionMs) || 0;
      const at = action.positionAtServerMs;
      if (at === null || at === undefined || !serverNow) return base;
      return base + Math.max(0, serverNow() - Number(at)) * (Number(action.playbackRate) || 1);
    }

    function probeOf(snap) {
      if (typeof engine.soundProbe === 'function') return engine.soundProbe();
      return {
        playing: Boolean(snap.playing),
        loading: Boolean(snap.loading),
        radio: Boolean(snap.activeRadio),
        positionMs: (Number(snap.currentTime) || 0) * 1000,
        durationMs: (Number(snap.duration) || 0) * 1000,
        failed: false,
      };
    }

    function startLoad(action, { command = null, arrivedAt = now(), serverNow = null } = {}) {
      bump('superseded');
      lastSoundedCommandId = '';
      const local = !command;
      const play = action.play !== false;
      const mine = { gen: startGen, commandId: String(command?.commandId || ''), done: false, started: false, finish: null, ping: null };
      run = mine;
      const wanted = () => mine.gen === startGen;
      blocked = false;
      let poll = null;
      let deadline = null;
      let ticker = null;
      let check = null;
      return new Promise(resolve => {
        mine.finish = result => {
          if (mine.done) return;
          mine.done = true;
          if (poll !== null) stopEvery(poll);
          if (ticker !== null) stopEvery(ticker);
          if (deadline !== null) cancel(deadline);
          if (check) startWaiters.delete(check);
          if (run === mine) run = null;
          if (!result.ok) {
            clearRemoteStart();
            localStart = false;
          }
          onStartEnded?.(result);
          resolve(result);
        };
        if (play && !local) markRemoteStart(REMOTE_START_WINDOW_MS);
        onStartBegan?.(local ? null : mine.commandId, local ? '' : String(command.fromDeviceId || ''));
        deadline = later(() => {
          deadline = null;
          if (wanted()) bump('timeout');
        }, giveUpDelay(action, local, arrivedAt, serverNow));
        if (!local && Number(action.giveUpAtServerMs) > 0 && typeof connect.progress === 'function') {
          const from = String(command.fromDeviceId || '');
          let pingedAt = null;
          mine.ping = () => {
            if (mine.done) return;
            const at = now();
            if (pingedAt !== null && at - pingedAt < PROGRESS_EVERY_MS) return;
            pingedAt = at;
            Promise.resolve(connect.progress(mine.commandId, from)).then(reply => {
              if (reply?.errorCode === 'transfer_expired' && run === mine) bump('expired');
            }).catch(() => {});
          };
          mine.ping();
          ticker = every(mine.ping, PROGRESS_EVERY_MS);
        }
        if (local) {
          localStart = play;
          claimPlayback();
        }
        const listen = () => {
          let base = null;
          let heldSince = 0;
          let idleSince = null;
          check = snap => {
            if (mine.done) return;
            if (blocked) {
              mine.finish(BLOCKED);
              return;
            }
            const probe = probeOf(snap);
            const at = now();
            if (probe.failed) {
              mine.finish(NOT_PLAYABLE);
              return;
            }
            if (probe.playing || probe.loading) idleSince = null;
            else if (idleSince === null) idleSince = at;
            else if (at - idleSince >= IDLE_FAIL_MS) {
              mine.finish(NOT_PLAYABLE);
              return;
            }
            const steady = probe.playing && !probe.loading;
            if (probe.radio) {
              if (!steady) {
                heldSince = 0;
                return;
              }
              if (!heldSince) heldSince = at;
              if (at - heldSince >= RADIO_HOLD_MS) sounded(probe);
              return;
            }
            if (!steady) return;
            if (!base) {
              base = { positionMs: probe.positionMs, at };
              return;
            }
            const advance = probe.positionMs - base.positionMs;
            if (advance >= SOUND_ADVANCE_MS && advance <= (at - base.at) + SOUND_SLACK_MS) sounded(probe);
            else if (advance < 0 || advance > (at - base.at) + SOUND_SLACK_MS) base = { positionMs: probe.positionMs, at };
          };
          startWaiters.add(check);
          poll = every(() => check(engine.getSnapshot()), SOUND_POLL_MS);
          check(engine.getSnapshot());
        };
        const sounded = probe => {
          localStart = false;
          const at = action.positionAtServerMs;
          if (at !== null && at !== undefined && serverNow && !probe.radio) {
            const want = placeMs(action, serverNow);
            const fits = !(probe.durationMs > 0) || want < probe.durationMs;
            if (fits && Math.abs(want - probe.positionMs) > LEFTOVER_SEEK_MS) engine.seek(want / 1000);
          }
          const snap = engine.getSnapshot();
          timing('sound-start', snap);
          if (!local) lastSoundedCommandId = mine.commandId;
          onSound?.(snap);
          mine.finish({ ok: true });
        };
        const quit = () => {
          if (!mine.done) mine.finish({ ok: false, errorCode: 'superseded' });
        };
        (async () => {
          if (action.radioStationId || action.radioStationUuid) {
            const station = await resolveStation?.({ stationId: action.radioStationId, stationUuid: action.radioStationUuid });
            if (!wanted()) return quit();
            if (!station) {
              mine.finish({ ok: false, errorCode: 'station_not_found', message: "This station isn't saved on the server." });
              return null;
            }
            mine.started = true;
            engine.playRadio(station);
            if (!play) {
              engine.pause();
              mine.finish({ ok: true });
              return null;
            }
            listen();
            return null;
          }
          const tracks = tracksFromTransfer(action);
          if (!tracks.length) {
            mine.finish({ ok: false, errorCode: 'nothing_to_play' });
            return null;
          }
          mine.started = true;
          engine.adoptQueue(tracks, Number(action.startIndex) || 0, {
            startAt: placeMs(action, serverNow) / 1000,
            play,
            shuffle: Boolean(action.shuffle),
            repeat: action.repeat || 'off',
          });
          if (!local && action.sleepTimer?.kind === 'end_of_track') engine.setSleepTimer('endOfTrack');
          else if (!local && action.sleepTimer?.kind === 'time') engine.setSleepTimerUntil(Number(action.sleepTimer.endsAtServerMs) || 0);
          fillPending(tracks);
          const skipped = Number(action.skippedLocalCount) || 0;
          if (skipped > 0) {
            onNotice?.(skipped === 1
              ? `1 song stayed on ${action.fromDeviceName || 'the other device'}: it's only on that device.`
              : `${skipped} songs stayed on ${action.fromDeviceName || 'the other device'}: they're only on that device.`, { kind: 'skipped' });
          }
          if (!play) {
            mine.finish({ ok: true });
            return null;
          }
          listen();
          return null;
        })().catch(() => {
          if (!mine.done) mine.finish({ ok: false, errorCode: 'failed' });
        });
      });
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
        const moveId = String(action.commandId || '');
        if (run && !run.commandId) return;
        if (!moveId) engine.pause();
        else if (run && run.commandId === moveId) bump('expired');
        else if (moveId === lastSoundedCommandId) {
          lastSoundedCommandId = '';
          engine.pause();
        }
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

    function takeOver(command) {
      const action = command.action || {};
      const arrivedAt = now();
      const serverAt = Number(command.serverNowMs) || 0;
      const expires = Number(action.expiresAtServerMs) || 0;
      if (expires && serverAt > expires) return Promise.resolve({ ok: false, errorCode: 'transfer_expired' });
      const serverNow = serverAt ? () => serverAt + (now() - arrivedAt) : null;
      return startLoad(action, { command, arrivedAt, serverNow });
    }

    async function apply(command) {
      const action = command?.action || {};
      if (!settings.enabled() && action.type !== 'pauseSystem') return { ok: false, errorCode: 'remote_off', message: 'Remote control is off on this browser.' };
      const snap = engine.getSnapshot();
      if (['play', 'jumpTo', 'playTracks', 'playRadio'].includes(action.type) || (action.type === 'togglePlay' && !snap.playing)) bump('superseded');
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
      stopHeartbeat();
      if (debounce !== null) cancel(debounce);
      debounce = null;
      clearRemoteStart();
      syncFloor();
    }

    return {
      changed,
      ticked,
      connected,
      viewed,
      apply,
      playBlocked,
      stopped,
      capabilities,
      claimPlayback,
      listStarted,
      personPlayed,
      personPaused,
      mediaProgress,
      abandonStart,
      cancelStart,
      startLocal: action => startLoad(action || {}),
      starting: () => Boolean(run),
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

    let absentTimer = null;

    function device() {
      if (!target) return null;
      const found = view().devices.find(d => d.deviceId === target) || null;
      if (found) {
        remember(found);
        return found;
      }
      return reconnecting() || absentTimer !== null ? frozen() : null;
    }

    function stopAbsence() {
      if (absentTimer !== null) cancel(absentTimer);
      absentTimer = null;
    }

    function rowOfBase(base) {
      return base ? (view().places || []).find(p => p.baseDeviceId === base) || null : null;
    }

    function lose(id, base, row) {
      const name = held?.device.name || row?.name || '';
      const place = row && !row.live ? row : null;
      target = null;
      optimistic = null;
      seekHold = null;
      held = null;
      stopAbsence();
      onChange?.({
        lost: true,
        name,
        change: {
          base: base || null,
          deviceId: id,
          name,
          trackId: place?.current?.trackId ?? null,
          title: place?.current?.title ?? null,
          positionMs: place ? Number(place.positionMs) || 0 : null,
        },
      });
    }

    function startAbsence(id) {
      if (absentTimer !== null) return;
      absentTimer = later(() => {
        absentTimer = null;
        if (target !== id || reconnecting() || view().devices.some(d => d.deviceId === id)) return;
        const base = held?.device.baseDeviceId || null;
        lose(id, base, rowOfBase(base));
      }, LOST_AFTER_MS);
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
      stopAbsence();
      onChange?.();
    }

    function release() {
      control(null);
    }

    function viewChanged() {
      if (!target) return;
      const v = view();
      const found = v.devices.find(d => d.deviceId === target) || null;
      if (reconnecting()) {
        stopAbsence();
        if (!found) {
          if (OWN_STOPS.has(connect.getStopReason?.() || '')) onChange?.({ reconnecting: true });
          else release();
          return;
        }
      } else {
        const base = found?.baseDeviceId || held?.device.baseDeviceId || null;
        const row = rowOfBase(base);
        if (row && !row.live) {
          lose(target, base, row);
          return;
        }
        if (!found) {
          startAbsence(target);
          onChange?.();
          return;
        }
        stopAbsence();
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
  const PERSON_STARTS = { playTracks: true, playRadio: true, startSongRadio: true, play: false, togglePlay: false, jumpTo: false };

  function routeEngine(engine, remote, { onLocalOnly = null, onPersonPlay = null, onPersonPause = null } = {}) {
    const routed = { ...engine };
    const personStart = name => {
      if (!(name in PERSON_STARTS)) return;
      if ((name === 'play' || name === 'togglePlay') && engine.getSnapshot().playing) return;
      onPersonPlay?.({ newList: PERSON_STARTS[name] });
    };
    const personStop = name => {
      if (name === 'pause' || (name === 'togglePlay' && engine.getSnapshot().playing)) onPersonPause?.();
    };
    for (const name of ROUTED) {
      routed[name] = (...args) => {
        if (remote.targetId() && typeof remote.actions[name] === 'function') return remote.actions[name](...args);
        personStop(name);
        personStart(name);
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
      personStart('startSongRadio');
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
    START_CAP_MS,
    PROGRESS_EVERY_MS,
    IDLE_FAIL_MS,
    COMMAND_WAIT_MS,
    HEARTBEAT_MS,
    PAUSED_HEARTBEAT_MS,
    REMOTE_START_WINDOW_MS,
    REMOTE_COMMAND_WINDOW_MS,
    SOUND_POLL_MS,
    FLOOR_SAVE_MS,
    LOST_AFTER_MS,
    QUEUE_IDS_MAX,
    timingLine,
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
