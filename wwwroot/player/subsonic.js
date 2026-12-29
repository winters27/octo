// Pure OpenSubsonic API client for Octo's built-in web player.
// Talks exclusively to /rest/* endpoints using salted MD5 tokens (u+t+s) or OpenSubsonic apiKey.
(function (root) {
  'use strict';

  const API_VERSION = '1.16.1';
  const CLIENT_NAME = 'OctoWeb';
  const SESSION_KEY = 'octo.webplayer.session.v1';
  const QUALITY_KEY = 'octo.webplayer.quality.v1';

  const RADIO_FOLLOW_UP_EXTENSION = 'octoRadioFollowUp';
  const RADIO_PROGRESSIVE_PARAM = 'octoProgressive';
  const RADIO_FOLLOW_UP_PARAM = 'octoFollowUp';
  const RADIO_FOLLOW_UP_TIMEOUT_MS = 40000;
  const RADIO_FOLLOW_UP_CLAIMS = 2;
  const PING_TIMEOUT_MS = 10000;

  function radioSongKey(song) {
    const title = String(song?.title || '').trim().toLowerCase();
    if (!title) return '';
    return `${String(song?.artist || '').trim().toLowerCase()}\u0000${title}`;
  }

  function radioRestAfter(rest, sent, seedId) {
    const ids = new Set([String(seedId), ...sent.map(s => String(s?.id))]);
    const names = new Set(sent.map(radioSongKey).filter(Boolean));
    const seen = new Set();
    return (rest || []).filter(s => {
      if (!s || !s.id) return false;
      const id = String(s.id);
      const key = radioSongKey(s);
      if (ids.has(id) || (key && names.has(key)) || seen.has(id)) return false;
      seen.add(id);
      return true;
    });
  }

  const QUALITY_PRESETS = [
    { key: 'original', label: 'Original (Lossless / Direct)', shortLabel: 'Original', format: 'raw', maxBitRate: 0 },
    { key: 'opus-192', label: 'Opus 192 kbps (High)', shortLabel: 'Opus 192k', format: 'opus', maxBitRate: 192 },
    { key: 'mp3-320', label: 'MP3 320 kbps (Compat)', shortLabel: 'MP3 320k', format: 'mp3', maxBitRate: 320 },
    { key: 'mp3-128', label: 'MP3 128 kbps (Data saver)', shortLabel: 'MP3 128k', format: 'mp3', maxBitRate: 128 },
  ];

  // Formats browsers generally cannot decode natively without server-side transcoding.
  const NON_NATIVE_SUFFIXES = new Set(['alac', 'ape', 'wv', 'dsf', 'dff', 'aiff', 'aif', 'wma', 'mpc', 'shn', 'tta']);

  function detectBrowserCodecs(audioFactory) {
    let el = null;
    try {
      if (typeof audioFactory === 'function') el = audioFactory();
      else if (typeof document !== 'undefined' && document.createElement) el = document.createElement('audio');
    } catch { /* ignore */ }
    if (!el || typeof el.canPlayType !== 'function') {
      return { opus: true, ogg: true, flac: true, aac: true, mp3: true, wav: true };
    }
    const can = mime => {
      try { return el.canPlayType(mime) !== ''; } catch { return false; }
    };
    return {
      opus: can('audio/ogg; codecs="opus"'),
      ogg: can('audio/ogg; codecs="vorbis"'),
      flac: can('audio/flac') || can('audio/x-flac'),
      aac: can('audio/mp4; codecs="mp4a.40.2"') || can('audio/aac'),
      mp3: can('audio/mpeg'),
      wav: can('audio/wav'),
    };
  }

  function resolveStreamSpec(track, quality, caps = null, forceFallback = false) {
    const c = caps || { opus: true, ogg: true, flac: true, aac: true, mp3: true, wav: true };
    const q = quality || QUALITY_PRESETS[0];
    const suffix = String(track?.suffix || '').trim().toLowerCase();

    if (forceFallback) {
      const fmt = c.mp3 ? 'mp3' : (c.aac ? 'aac' : 'mp3');
      const rate = q.maxBitRate > 0 ? q.maxBitRate : 320;
      return { format: fmt, maxBitRate: rate, isTranscoded: true, label: `${fmt.toUpperCase()} ${rate}k` };
    }

    if (q.format && q.format !== 'raw') {
      // Avoid unnecessary lossy-to-lossy generation loss when source is already browser-playable
      // at or below the requested bitrate cap.
      const srcBitRate = Number(track?.bitRate) || 0;
      const lossyPlayable = Boolean(suffix) && (
        (suffix === 'mp3' && c.mp3)
        || ((suffix === 'aac' || suffix === 'm4a') && c.aac)
        || ((suffix === 'opus' || suffix === 'oga') && c.opus)
        || (suffix === 'ogg' && c.ogg)
      );
      if (lossyPlayable && q.maxBitRate > 0 && srcBitRate > 0 && srcBitRate <= q.maxBitRate) {
        return { format: 'raw', maxBitRate: 0, isTranscoded: false, label: 'Direct (Lossy)' };
      }

      let fmt = q.format;
      // Safari/iOS cannot decode Ogg/Opus containers; negotiate AAC/MP3 transparently.
      if (fmt === 'opus' && !c.opus) {
        fmt = c.aac ? 'aac' : 'mp3';
      } else if (fmt === 'ogg' && !c.ogg) {
        fmt = c.aac ? 'aac' : 'mp3';
      }
      return {
        format: fmt,
        maxBitRate: q.maxBitRate || 0,
        isTranscoded: true,
        label: q.maxBitRate > 0 ? `${fmt.toUpperCase()} ${q.maxBitRate}k` : fmt.toUpperCase(),
      };
    }

    // Original quality: auto-negotiate lossless FLAC (or AAC/MP3) when source codec is unsupported.
    const needsTranscode = Boolean(suffix) && (
      NON_NATIVE_SUFFIXES.has(suffix)
      || ((suffix === 'opus' || suffix === 'oga') && !c.opus)
      || (suffix === 'ogg' && !c.ogg)
      || (suffix === 'flac' && !c.flac)
    );
    if (needsTranscode) {
      if (c.flac) {
        return { format: 'flac', maxBitRate: 0, isTranscoded: true, label: 'FLAC (Lossless)' };
      }
      const fmt = c.aac ? 'aac' : 'mp3';
      return { format: fmt, maxBitRate: 320, isTranscoded: true, label: `${fmt.toUpperCase()} 320k` };
    }

    return { format: 'raw', maxBitRate: 0, isTranscoded: false, label: 'Original' };
  }

  // Compact RFC 1321 MD5 implementation (UTF-8 safe, zero external dependencies).
  function md5Hex(input) {
    const bytes = new TextEncoder().encode(String(input ?? ''));
    const bitLen = bytes.length * 8;
    const paddedLen = (((bytes.length + 8) >> 6) + 1) << 6;
    const buf = new Uint8Array(paddedLen);
    buf.set(bytes);
    buf[bytes.length] = 0x80;
    const view = new DataView(buf.buffer);
    view.setUint32(paddedLen - 8, bitLen >>> 0, true);
    view.setUint32(paddedLen - 4, Math.floor(bitLen / 0x100000000) >>> 0, true);

    let a0 = 0x67452301;
    let b0 = 0xefcdab89;
    let c0 = 0x98badcfe;
    let d0 = 0x10325476;

    const S = [
      7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22,
      5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20,
      4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
      6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K = new Uint32Array(64);
    for (let i = 0; i < 64; i += 1) {
      K[i] = Math.floor(Math.abs(Math.sin(i + 1)) * 0x100000000) >>> 0;
    }

    const M = new Uint32Array(16);
    for (let off = 0; off < paddedLen; off += 64) {
      for (let i = 0; i < 16; i += 1) {
        M[i] = view.getUint32(off + i * 4, true);
      }
      let A = a0;
      let B = b0;
      let C = c0;
      let D = d0;
      for (let i = 0; i < 64; i += 1) {
        let F;
        let g;
        if (i < 16) {
          F = (B & C) | (~B & D);
          g = i;
        } else if (i < 32) {
          F = (D & B) | (~D & C);
          g = (5 * i + 1) & 15;
        } else if (i < 48) {
          F = B ^ C ^ D;
          g = (3 * i + 5) & 15;
        } else {
          F = C ^ (B | ~D);
          g = (7 * i) & 15;
        }
        const sum = (A + F + K[i] + M[g]) >>> 0;
        const shift = S[i];
        const rot = ((sum << shift) | (sum >>> (32 - shift))) >>> 0;
        A = D;
        D = C;
        C = B;
        B = (B + rot) >>> 0;
      }
      a0 = (a0 + A) >>> 0;
      b0 = (b0 + B) >>> 0;
      c0 = (c0 + C) >>> 0;
      d0 = (d0 + D) >>> 0;
    }

    const out = new Uint8Array(16);
    const outView = new DataView(out.buffer);
    outView.setUint32(0, a0, true);
    outView.setUint32(4, b0, true);
    outView.setUint32(8, c0, true);
    outView.setUint32(12, d0, true);
    return Array.from(out, b => b.toString(16).padStart(2, '0')).join('');
  }

  function randomSalt(len = 12) {
    const chars = 'abcdef0123456789';
    const arr = new Uint8Array(len);
    if (typeof crypto !== 'undefined' && typeof crypto.getRandomValues === 'function') {
      crypto.getRandomValues(arr);
    } else {
      for (let i = 0; i < len; i += 1) arr[i] = Math.floor(Math.random() * 256);
    }
    return Array.from(arr, b => chars[b % chars.length]).join('');
  }

  function buildAuthSession({ mode, username, password, apiKey, salt }) {
    if (mode === 'apiKey') {
      const key = String(apiKey || '').trim();
      if (!key) throw new Error('Enter an OpenSubsonic API key.');
      return { mode: 'apiKey', apiKey: key, username: String(username || '').trim() };
    }
    const u = String(username || '').trim();
    const p = String(password || '');
    if (!u || !p) throw new Error('Enter both a username and password.');
    const s = salt || randomSalt(12);
    const t = md5Hex(`${p}${s}`);
    return { mode: 'token', username: u, token: t, salt: s };
  }

  function qualityByKey(key) {
    return QUALITY_PRESETS.find(q => q.key === key) || QUALITY_PRESETS[0];
  }

  function buildRestUrl(baseOrigin, endpoint, session, params = {}) {
    const search = new URLSearchParams();
    if (session?.mode === 'apiKey') {
      search.set('apiKey', session.apiKey);
    } else if (session?.mode === 'token') {
      search.set('u', session.username);
      search.set('t', session.token);
      search.set('s', session.salt);
    }
    search.set('v', API_VERSION);
    search.set('c', CLIENT_NAME);
    search.set('f', 'json');

    for (const [key, value] of Object.entries(params || {})) {
      if (value === undefined || value === null || value === '') continue;
      if (Array.isArray(value)) {
        for (const item of value) {
          if (item !== undefined && item !== null && item !== '') {
            search.append(key, typeof item === 'object' ? JSON.stringify(item) : String(item));
          }
        }
      } else if (typeof value === 'object') {
        search.set(key, JSON.stringify(value));
      } else {
        search.set(key, String(value));
      }
    }
    const prefix = baseOrigin ? String(baseOrigin).replace(/\/+$/, '') : '';
    return `${prefix}/rest/${endpoint}?${search.toString()}`;
  }

  // Request bodies keep "" (it clears a field) and send objects as one JSON field each.
  // Sign-in values never ride in a body: they stay in the signed query string.
  const BODY_SKIP_KEYS = new Set(['u', 'p', 't', 's', 'apiKey', 'v', 'c', 'f']);
  function encodeFormBody(params = {}) {
    const out = new URLSearchParams();
    for (const [key, value] of Object.entries(params || {})) {
      if (value === undefined || value === null || BODY_SKIP_KEYS.has(key)) continue;
      if (Array.isArray(value)) {
        for (const item of value) {
          if (item === undefined || item === null) continue;
          out.append(key, typeof item === 'object' ? JSON.stringify(item) : String(item));
        }
      } else if (typeof value === 'object') {
        out.append(key, JSON.stringify(value));
      } else {
        out.append(key, String(value));
      }
    }
    return out.toString();
  }

  function buildFormPostBody(session, params = {}) {
    const out = new URLSearchParams();
    if (session?.mode === 'apiKey') {
      out.set('apiKey', session.apiKey);
    } else if (session?.mode === 'token') {
      out.set('u', session.username);
      out.set('t', session.token);
      out.set('s', session.salt);
    }
    out.set('v', API_VERSION);
    out.set('c', CLIENT_NAME);
    out.set('f', 'json');
    for (const [key, value] of Object.entries(params || {})) {
      if (value === undefined || value === null || value === '' || BODY_SKIP_KEYS.has(key)) continue;
      if (Array.isArray(value)) {
        for (const item of value) {
          if (item !== undefined && item !== null && item !== '') {
            out.append(key, typeof item === 'object' ? JSON.stringify(item) : String(item));
          }
        }
      } else if (typeof value === 'object') {
        out.append(key, JSON.stringify(value));
      } else {
        out.append(key, String(value));
      }
    }
    return out.toString();
  }

  // Lists and smart playlist previews move from GET to POST once their encoded rules pass this.
  const RULES_GET_LIMIT = 2048;
  const UPLOAD_TYPES = ['image/jpeg', 'image/png', 'image/webp'];
  const UPLOAD_TYPE_WORDS = "Octo can't read HEIC pictures. Choose a JPEG, PNG or WebP.";

  function createClient({ fetchImpl, storage, baseOrigin = '', codecCaps = null, timers = null, deviceHeaders = null } = {}) {
    const doFetch = fetchImpl || (typeof fetch !== 'undefined' ? fetch.bind(globalThis) : null);
    const startTimer = timers?.setTimeout || ((fn, ms) => setTimeout(fn, ms));
    const stopTimer = timers?.clearTimeout || (id => clearTimeout(id));
    const caps = codecCaps || detectBrowserCodecs();
    const streamRevisions = new Map();
    const coverRevisions = new Map();
    let session = null;
    let qualityKey = 'original';

    if (storage) {
      try {
        const raw = storage.getItem(SESSION_KEY);
        if (raw) {
          const parsed = JSON.parse(raw);
          if (parsed && (parsed.mode === 'token' || parsed.mode === 'apiKey')) {
            session = parsed;
          }
        }
        const savedQ = storage.getItem(QUALITY_KEY);
        if (savedQ && QUALITY_PRESETS.some(q => q.key === savedQ)) qualityKey = savedQ;
      } catch {
        session = null;
      }
    }

    function persistSession(next) {
      session = next;
      if (!storage) return;
      try {
        if (next) storage.setItem(SESSION_KEY, JSON.stringify(next));
        else storage.removeItem(SESSION_KEY);
      } catch { /* ignore storage quota errors */ }
    }

    function setQuality(key) {
      qualityKey = qualityByKey(key).key;
      if (storage) {
        try { storage.setItem(QUALITY_KEY, qualityKey); } catch { /* ignore */ }
      }
      return qualityByKey(qualityKey);
    }

    // One request: the signed query always carries sign-in; a caller's signal and an optional
    // timeout both end the fetch. A timeout throws `timedOut`, a caller's abort throws `aborted`.
    async function send(endpoint, {
      query = {},
      body = null,
      contentType = '',
      method = 'GET',
      formPost = false,
      customSession = null,
      signal = null,
      timeoutMs = 0,
      keepalive = false,
    } = {}) {
      const active = customSession || session;
      if (!active) {
        const err = new Error('Sign in to access your library.');
        err.code = 40;
        throw err;
      }
      const prefix = baseOrigin ? String(baseOrigin).replace(/\/+$/, '') : '';
      const url = formPost ? `${prefix}/rest/${endpoint}` : buildRestUrl(baseOrigin, endpoint, active, query);
      const init = { credentials: 'same-origin' };
      if (keepalive) init.keepalive = true;
      if (method !== 'GET') init.method = method;
      if (body !== null) init.body = body;
      const device = typeof deviceHeaders === 'function' ? deviceHeaders() : null;
      if (contentType || device) init.headers = { ...(device || {}), ...(contentType ? { 'Content-Type': contentType } : {}) };
      const Controller = typeof AbortController !== 'undefined' ? AbortController : null;
      let controller = null;
      let timer = null;
      let timedOut = false;
      let unlink = null;
      if (Controller && (signal || timeoutMs > 0)) {
        controller = new Controller();
        if (signal) {
          if (signal.aborted) controller.abort();
          else {
            const onAbort = () => controller.abort();
            signal.addEventListener('abort', onAbort, { once: true });
            unlink = () => signal.removeEventListener('abort', onAbort);
          }
        }
        if (timeoutMs > 0) {
          timer = startTimer(() => {
            timedOut = true;
            controller.abort();
          }, timeoutMs);
        }
        init.signal = controller.signal;
      }
      let res;
      let parsed;
      try {
        res = await doFetch(url, init);
        parsed = res.ok ? await res.json().catch(err => {
          if (controller?.signal.aborted) throw err;
          return null;
        }) : null;
      } catch (cause) {
        if (timedOut) {
          const err = new Error('Octo took too long to answer.');
          err.code = 0;
          err.timedOut = true;
          throw err;
        }
        if (signal?.aborted || controller?.signal.aborted) {
          const err = new Error('Request cancelled.');
          err.name = 'AbortError';
          err.aborted = true;
          throw err;
        }
        throw cause;
      } finally {
        if (timer !== null) stopTimer(timer);
        if (unlink) unlink();
      }
      if (!res.ok) {
        throw new Error(`Server returned HTTP ${res.status} for ${endpoint}.`);
      }
      const env = parsed?.['subsonic-response'];
      if (!env) {
        throw new Error('Unexpected response from server.');
      }
      if (env.status !== 'ok') {
        const err = new Error(env.error?.message || 'Request failed.');
        err.code = env.error?.code || 0;
        // Octo's own errors name what went wrong in octoCode; callers key on it, never on the words
        err.octoCode = typeof env.error?.octoCode === 'string' ? env.error.octoCode : '';
        err.octoPart = Number(env.error?.octoPart) || 0;
        throw err;
      }
      return env;
    }

    function call(endpoint, params = {}, customSession = null, opts = {}) {
      return send(endpoint, {
        query: params,
        customSession,
        signal: opts.signal || null,
        timeoutMs: opts.timeoutMs || 0,
        keepalive: Boolean(opts.keepalive),
      });
    }

    function post(endpoint, params = {}, opts = {}) {
      return send(endpoint, {
        method: 'POST',
        body: encodeFormBody(params),
        contentType: 'application/x-www-form-urlencoded;charset=UTF-8',
        signal: opts.signal || null,
        timeoutMs: opts.timeoutMs || 0,
      });
    }

    function postForm(endpoint, params = {}, opts = {}) {
      const active = opts.customSession || session;
      if (!active) {
        const err = new Error('Sign in to access your library.');
        err.code = 40;
        return Promise.reject(err);
      }
      return send(endpoint, {
        method: 'POST',
        formPost: true,
        body: buildFormPostBody(active, params),
        contentType: 'application/x-www-form-urlencoded',
        customSession: opts.customSession || null,
        signal: opts.signal || null,
        timeoutMs: opts.timeoutMs || 0,
      });
    }

    // GET while the rules are short, POST once they would make a long address
    function callRules(endpoint, params = {}, opts = {}) {
      const rules = params.rules === undefined || params.rules === null ? '' : JSON.stringify(params.rules);
      if (encodeURIComponent(rules).length > RULES_GET_LIMIT) return post(endpoint, params, opts);
      return call(endpoint, params, null, opts);
    }

    // A picture goes as the raw body with its own image type and the signature in the query.
    // With no picture (choosing a suggested cover) the body is empty and carries no type.
    function upload(endpoint, params = {}, blob = null, opts = {}) {
      if (blob) {
        const type = String(blob.type || '').toLowerCase();
        if (!UPLOAD_TYPES.includes(type)) {
          const err = new Error(UPLOAD_TYPE_WORDS);
          err.code = 10;
          return Promise.reject(err);
        }
        return send(endpoint, {
          method: 'POST',
          query: params,
          body: blob,
          contentType: type,
          signal: opts.signal || null,
          timeoutMs: opts.timeoutMs || 0,
        });
      }
      return send(endpoint, {
        method: 'POST',
        query: params,
        signal: opts.signal || null,
        timeoutMs: opts.timeoutMs || 0,
      });
    }

    function restUrl(endpoint, params = {}) {
      if (!session) return '';
      return buildRestUrl(baseOrigin, endpoint, session, params);
    }

    async function signIn(creds) {
      const candidate = buildAuthSession(creds);
      const env = await call('ping', {}, candidate);
      let resolvedUsername = candidate.username || '';
      if (!resolvedUsername && candidate.mode === 'apiKey') {
        // Prefer OpenSubsonic `tokenInfo` (works for all listeners), falling back to `getUser`.
        const tokEnv = await call('tokenInfo', {}, candidate).catch(() => null);
        resolvedUsername = tokEnv?.tokenInfo?.username || '';
        if (!resolvedUsername) {
          const userEnv = await call('getUser', {}, candidate).catch(() => null);
          resolvedUsername = userEnv?.user?.username || 'API Key';
        }
      }
      const saved = { ...candidate, username: resolvedUsername || 'Listener' };
      persistSession(saved);
      return { session: saved, serverVersion: env.serverVersion || env.version || '' };
    }

    function signOut() {
      streamRevisions.clear();
      coverRevisions.clear();
      persistSession(null);
    }

    function setStreamRevision(songId, rev) {
      const key = String(songId || '').trim();
      if (!key) return;
      if (rev === null || rev === undefined || rev === '') streamRevisions.delete(key);
      else streamRevisions.set(key, String(rev));
    }

    function setCoverRevision(ids, rev) {
      const list = Array.isArray(ids) ? ids : [ids];
      const clear = rev === null || rev === undefined || rev === '';
      for (const raw of list) {
        const key = String(raw || '').trim();
        if (!key) continue;
        if (clear) coverRevisions.delete(key);
        else coverRevisions.set(key, String(rev));
      }
    }

    function coverArtUrl(id, size = 400) {
      if (!id || !session) return '';
      const params = { id, size };
      const rev = coverRevisions.get(String(id));
      if (rev !== undefined) params._cb = rev;
      return buildRestUrl(baseOrigin, 'getCoverArt', session, params);
    }

    function resolveStream(track = null, qualityOverride = null, forceFallback = false) {
      const q = qualityOverride ? qualityByKey(qualityOverride) : qualityByKey(qualityKey);
      return resolveStreamSpec(track, q, caps, forceFallback);
    }

    function streamUrl(id, qualityOrOpts = null) {
      if (!id || !session) return '';
      let qualityOverride = null;
      let timeOffset = 0;
      let track = null;
      let forceFallback = false;
      if (typeof qualityOrOpts === 'string') {
        qualityOverride = qualityOrOpts;
      } else if (qualityOrOpts && typeof qualityOrOpts === 'object') {
        qualityOverride = qualityOrOpts.quality || null;
        timeOffset = Math.max(0, Math.floor(Number(qualityOrOpts.timeOffset) || 0));
        track = qualityOrOpts.track || null;
        forceFallback = Boolean(qualityOrOpts.forceFallback);
      }
      const spec = resolveStream(track, qualityOverride, forceFallback);
      const params = { id };
      if (spec.format && spec.format !== 'raw') params.format = spec.format;
      if (spec.maxBitRate > 0) params.maxBitRate = spec.maxBitRate;
      if (timeOffset > 0) params.timeOffset = timeOffset;
      const rev = streamRevisions.get(String(id));
      if (rev !== undefined) params.octoPlay = rev;
      return buildRestUrl(baseOrigin, 'stream', session, params);
    }

    function downloadUrl(id) {
      if (!id || !session) return '';
      return buildRestUrl(baseOrigin, 'download', session, { id });
    }

    function radioParams(id, count, discoveryPercent) {
      const params = { id, count, octoMix: 'client' };
      if (discoveryPercent !== undefined && discoveryPercent !== null && typeof discoveryPercent !== 'boolean') {
        const raw = typeof discoveryPercent === 'string' ? discoveryPercent.trim() : discoveryPercent;
        const n = raw === '' ? NaN : Number(raw);
        if (Number.isFinite(n)) {
          const pct = Math.max(0, Math.min(100, Math.round(n)));
          params.octoDiscovery = pct;
          if (pct === 100) params.octoOutsideOnly = 'true';
        }
      }
      return params;
    }

    async function claimRadioRest(token, signal) {
      for (let claim = 1; claim <= RADIO_FOLLOW_UP_CLAIMS; claim += 1) {
        try {
          const env = await call('getSimilarSongs2', { [RADIO_FOLLOW_UP_PARAM]: token }, null, { signal, timeoutMs: RADIO_FOLLOW_UP_TIMEOUT_MS });
          const songs = env.similarSongs2?.song || [];
          return songs.length ? songs : null;
        } catch (err) {
          if (err?.aborted) throw err;
          if (typeof err?.code === 'number' || claim === RADIO_FOLLOW_UP_CLAIMS) return null;
        }
      }
      return null;
    }

    async function radioInParts(id, count, { discoveryPercent, progressive = false, signal = null, first = () => {} } = {}) {
      const params = radioParams(id, count, discoveryPercent);
      if (!progressive) {
        const env = await call('getSimilarSongs2', params, null, { signal });
        await first(env.similarSongs2?.song || [], false);
        return [];
      }
      const env = await call('getSimilarSongs2', { ...params, [RADIO_PROGRESSIVE_PARAM]: 'true' }, null, { signal });
      const songs = env.similarSongs2?.song || [];
      const token = String(env.similarSongs2?.[RADIO_FOLLOW_UP_PARAM] || '').trim();
      if (!token) {
        await first(songs, false);
        return [];
      }
      const claimed = claimRadioRest(token, signal);
      claimed.catch(() => {});
      await first(songs, true);
      const whole = (await claimed) || await call('getSimilarSongs2', params, null, { signal })
        .then(e => e.similarSongs2?.song || [])
        .catch(err => {
          if (err?.aborted) throw err;
          return [];
        });
      return radioRestAfter(whole, songs, id);
    }

    return {
      getSession: () => session,
      isSignedIn: () => Boolean(session),
      getQuality: () => qualityByKey(qualityKey),
      setQuality,
      signIn,
      signOut,
      call,
      post,
      postForm,
      callRules,
      upload,
      restUrl,
      setStreamRevision,
      setCoverRevision,
      getStreamRevision: id => (id ? streamRevisions.get(String(id)) || '' : ''),
      getCoverRevision: id => (id ? coverRevisions.get(String(id)) || '' : ''),
      coverArtUrl,
      streamUrl,
      downloadUrl,
      resolveStream,
      getCodecCaps: () => ({ ...caps }),

      // The boot check waits for this one, so a silent server has to end in an error the page can show.
      ping: () => call('ping', {}, null, { timeoutMs: PING_TIMEOUT_MS }),
      getScanStatus: (opts = {}) =>
        call('getScanStatus', {}, null, opts).then(e => {
          const s = e.scanStatus;
          if (!s || typeof s !== 'object') return null;
          return {
            scanning: Boolean(s.scanning),
            count: Number(s.count || 0),
            folderCount: Number(s.folderCount || 0),
            lastScan: s.lastScan || null,
          };
        }),
      tokenInfo: () => call('tokenInfo').then(e => e.tokenInfo || null),
      getUser: (username, opts = {}) =>
        call('getUser', username ? { username } : {}, null, opts).then(e => e.user || null),
      getOpenSubsonicExtensions: (opts = {}) =>
        call('getOpenSubsonicExtensions', {}, null, opts).then(e => e.openSubsonicExtensions || []),
      getAcquisitions: (opts = {}) =>
        call('getAcquisitions', {}, null, opts).then(e => e.acquisitions?.acquisition || []),
      getAlbumList2: (type = 'newest', size = 24, offset = 0, opts = {}) =>
        call('getAlbumList2', { type, size, offset }, null, opts).then(e => e.albumList2?.album || []),
      getArtists: (opts = {}) =>
        call('getArtists', {}, null, opts).then(e => {
          const indexes = e.artists?.index || [];
          return indexes.flatMap(idx => idx.artist || []);
        }),
      getArtist: (id, opts = {}) => call('getArtist', { id }, null, opts).then(e => e.artist || null),
      getAlbum: (id, opts = {}) => call('getAlbum', { id }, null, opts).then(e => e.album || null),
      getSong: (id, opts = {}) => call('getSong', { id }, null, opts).then(e => e.song || null),
      getPlaylists: (opts = {}) => call('getPlaylists', {}, null, opts).then(e => e.playlists?.playlist || []),
      getPlaylist: (id, opts = {}) => call('getPlaylist', { id }, null, opts).then(e => e.playlist || null),
      createPlaylist: (name, songIds = []) =>
        call('createPlaylist', { name, songId: songIds }).then(e => e.playlist || null),
      updatePlaylist: (playlistId, opts = {}) =>
        call('updatePlaylist', { playlistId, ...opts }),
      deletePlaylist: id => call('deletePlaylist', { id }),
      getStarred2: (opts = {}) =>
        call('getStarred2', {}, null, opts).then(e => ({
          artists: e.starred2?.artist || [],
          albums: e.starred2?.album || [],
          songs: e.starred2?.song || [],
        })),
      star: ({ id, albumId, artistId } = {}) => call('star', { id, albumId, artistId }),
      unstar: ({ id, albumId, artistId } = {}) => call('unstar', { id, albumId, artistId }),
      setRating: (id, rating) => call('setRating', { id, rating }),
      search3: (query, { artistCount = 8, albumCount = 12, songCount = 24, songOffset = 0, signal = null, timeoutMs = 0 } = {}) =>
        call('search3', {
          query: query === '' || query === undefined || query === null ? '""' : query,
          artistCount,
          albumCount,
          songCount,
          ...(songOffset > 0 ? { songOffset } : {}),
        }, null, { signal, timeoutMs }).then(e => ({
          artists: e.searchResult3?.artist || [],
          albums: e.searchResult3?.album || [],
          songs: e.searchResult3?.song || [],
        })),
      getGenres: (opts = {}) => call('getGenres', {}, null, opts).then(e => e.genres?.genre || []),
      getSongsByGenre: (genre, count = 50, offset = 0, opts = {}) =>
        call('getSongsByGenre', { genre, count, offset }, null, opts).then(e => e.songsByGenre?.song || []),
      getRandomSongs: (size = 50, opts = {}) =>
        call('getRandomSongs', { size }, null, opts).then(e => e.randomSongs?.song || []),
      getSimilarSongs2: (id, count = 20, opts = {}) =>
        call('getSimilarSongs2', radioParams(id, count, opts?.discoveryPercent), null, opts).then(e => e.similarSongs2?.song || []),
      radioInParts,
      getLyricsBySongId: id =>
        call('getLyricsBySongId', { id, enhanced: 'true' }).then(e => e.lyricsList?.structuredLyrics || []),
      scrobble: (id, submission = true) =>
        call('scrobble', { id, submission: submission ? 'true' : 'false', time: Date.now() }),
      getPlayQueue: () => call('getPlayQueue').then(e => e.playQueue || null),
      getPlayQueueByIndex: () => call('getPlayQueueByIndex').then(e => e.playQueueByIndex || null),
      savePlayQueue: (ids, currentId, positionMs = 0, opts = {}) =>
        call('savePlayQueue', {
          id: ids,
          current: currentId || '',
          position: Math.max(0, Math.floor(positionMs || 0)),
        }, null, opts).then(e => (typeof e?.octoChanged === 'string' ? e.octoChanged : null)),
      savePlayQueueByIndex: (ids, currentIndex = 0, positionMs = 0, opts = {}) =>
        call('savePlayQueueByIndex', {
          id: ids,
          currentIndex: Math.max(0, Math.floor(currentIndex || 0)),
          position: Math.max(0, Math.floor(positionMs || 0)),
        }, null, opts).then(e => (typeof e?.octoChanged === 'string' ? e.octoChanged : null)),
      createShare: (ids, description = '', expiresMs = null, downloadable = null) =>
        call('createShare', {
          id: ids,
          description,
          expires: expiresMs || undefined,
          downloadable: typeof downloadable === 'boolean' ? (downloadable ? 'true' : 'false') : undefined,
        }).then(e => (e.shares?.share || [])[0] || null),
      getInternetRadioStations: (opts = {}) =>
        call('getInternetRadioStations', {}, null, opts).then(e => e.internetRadioStations?.internetRadioStation || []),
      getSongFixOptions: (id, opts = {}) =>
        call('getSongFixOptions', { id }, null, opts).then(e => e.songFixOptions || null),
      fixSong: (params = {}, opts = {}) =>
        postForm('fixSong', params, opts).then(e => e.songFix || null),
      getSongFixStatus: (arg = {}, opts = {}) => {
        const query = typeof arg === 'string' ? { fixId: arg } : { fixId: arg?.fixId, id: arg?.id };
        return call('getSongFixStatus', query, null, opts).then(e => e.songFix || null);
      },
      getStreamVersions: (id, opts = {}) =>
        call('getStreamVersions', { id }, null, opts).then(e => e.streamVersions || null),
      setStreamVersion: ({ id, choice, video } = {}, opts = {}) =>
        postForm('setStreamVersion', { id, video: video !== undefined ? video : choice }, opts).then(e => e.streamVersions || null),
      findSongs: (id, opts = {}) =>
        call('findSongs', { id }, null, opts).then(e => e.foundSongs || null),
      getFoundSongs: (searchId, opts = {}) =>
        call('getFoundSongs', { search: searchId }, null, opts).then(e => e.foundSongs || null),
      pickFoundSong: ({ searchId, search, index, copy, anyway } = {}, opts = {}) =>
        postForm('pickFoundSong', {
          search: search !== undefined ? search : searchId,
          copy,
          candidate: index !== undefined && index !== null ? index : undefined,
          anyway: typeof anyway === 'boolean' ? String(anyway) : undefined,
        }, opts).then(e => e.pick || null),
      getLyricsCandidates: (id, opts = {}) =>
        call('getLyricsCandidates', { id }, null, opts).then(e => e.lyricsCandidates || null),
      setLyricsChoice: ({ id, choice, candidate } = {}, opts = {}) =>
        postForm('setLyricsChoice', { id, candidate: candidate !== undefined ? candidate : choice }, opts).then(e => e.lyricsChoice || null),
      libraryAction: ({ id, action, ...rest } = {}, opts = {}) =>
        postForm('libraryAction', { id, action, ...rest }, opts).then(e => e.libraryAction || null),
    };
  }

  root.OctoSubsonic = {
    API_VERSION,
    CLIENT_NAME,
    RADIO_FOLLOW_UP_EXTENSION,
    RADIO_FOLLOW_UP_TIMEOUT_MS,
    QUALITY_PRESETS,
    md5Hex,
    randomSalt,
    buildAuthSession,
    buildRestUrl,
    encodeFormBody,
    buildFormPostBody,
    RULES_GET_LIMIT,
    UPLOAD_TYPES,
    qualityByKey,
    detectBrowserCodecs,
    resolveStreamSpec,
    createClient,
  };
})(typeof window !== 'undefined' ? window : globalThis);
