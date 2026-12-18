// Library tools, pure parts: capability reading, list state in the address, selection
// encoding, run state, key guards, the page loader and the rule model. No DOM access here,
// so every function runs under node:test.
(function (root) {
  'use strict';

  const MAX_ENTRIES = 5000;
  const MAX_PARTS = 40;
  // Room for the entries of one request; the rest of the 1 MiB body cap is kept for the rules
  // and the other fields.
  const BODY_BUDGET = 1048576 - 131072;
  const PAGE_SIZE = 500;
  const PAGES_KEPT = 10;
  const POLL_MS = 700;
  const CONFIRM_ABOVE = 500;
  const CAPS_TIMEOUT_MS = 10000;
  const MAX_UPLOAD_BYTES = 25 * 1024 * 1024;
  const MAX_PIXELS = 64000000;
  const IMAGE_TYPES = ['image/jpeg', 'image/png', 'image/webp'];
  const SMART_LIMIT = 2000;
  // The most songs one Play puts in the queue
  const QUEUE_CAP = 2000;
  // The bytes read from the start of a picture to find its size before it is decoded
  const HEADER_BYTES = 256 * 1024;
  const RULES_MAX_BYTES = 16 * 1024;
  const RULES_MAX_COUNT = 200;
  // The top group is depth 0; groups nest four levels below it, as the server and the
  // Navidrome migration count them
  const RULES_MAX_DEPTH = 4;

  const WORDS = {
    filterUnreadable: "This filter couldn't be read",
    navidromeLine: "Library tools open here once Octo runs its own library. Until then they're in the dashboard.",
    capsTitle: "Couldn't reach Octo",
    capsBody: "The library couldn't load just now.",
    toolsMissing: "Library tools didn't load. Reload the page to try again.",
    heic: "Octo can't read HEIC pictures. Choose a JPEG, PNG or WebP.",
    tooLarge: 'That picture is too large. Use one under 25 MB.',
    tooManyPixels: 'That picture is too big to use. Choose one under 64 megapixels.',
    candidateGone: 'That cover is no longer available. Search for covers again.',
    yearOnly: "This file's tag stores the year only.",
    tooBig: 'That selection is too large to send. Select fewer at once.',
    unreachable: "Couldn't reach Octo. Check your connection and try again.",
    slow: 'Octo took too long to answer. Try again.',
    serverHiccup: "Octo couldn't do that just now. Try again.",
    unknownRule: "This rule uses something this player can't edit yet. It's kept as it is.",
  };

  function fmtCount(n) {
    const v = Math.max(0, Math.floor(Number(n) || 0));
    return String(v).replace(/\B(?=(\d{3})+(?!\d))/g, ',');
  }

  function plural(n, one, many) {
    return `${fmtCount(n)} ${Number(n) === 1 ? one : many}`;
  }

  function listenerLine(name) {
    return `Signed in as ${name || 'you'}, a listener. Library tools need an admin.`;
  }

  // ── Capabilities ──────────────────────────────────────────────────
  function readCapabilities({ extensions = null, profile = null, failed = false } = {}) {
    const isAdmin = profile?.adminRole === true;
    if (failed || !Array.isArray(extensions) || !profile) {
      return { state: 'unknown', octoMode: false, canManage: false, hasWanted: false, isAdmin };
    }
    const names = new Set(extensions.map(e => String(e?.name || '')));
    return {
      state: 'ok',
      octoMode: names.has('octoLibrary'),
      canManage: names.has('octoManage') && isAdmin,
      hasWanted: names.has('octoWanted'),
      isAdmin,
    };
  }

  function noCapabilities() {
    return { state: 'none', octoMode: false, canManage: false, hasWanted: false, isAdmin: false };
  }

  // One load at a time; a load that a later start or a reset replaced never lands.
  function createCapabilityGate(load) {
    let generation = 0;
    let status = 'idle';
    let caps = noCapabilities();
    let pending = Promise.resolve(caps);

    function start() {
      const mine = ++generation;
      status = 'loading';
      pending = Promise.resolve()
        .then(() => load())
        .then(
          result => readCapabilities({ extensions: result?.extensions, profile: result?.profile }),
          () => readCapabilities({ failed: true }),
        )
        .then(result => {
          if (mine !== generation) return null;
          caps = result;
          status = 'ready';
          return result;
        });
      return pending;
    }

    async function ready() {
      while (status === 'loading') {
        await pending;
      }
      return caps;
    }

    function reset() {
      generation += 1;
      status = 'idle';
      caps = noCapabilities();
      pending = Promise.resolve(caps);
    }

    return {
      start,
      ready,
      reset,
      current: () => caps,
      status: () => status,
    };
  }

  // ── Envelopes ─────────────────────────────────────────────────────
  const ENVELOPE_META = new Set(['status', 'version', 'type', 'serverVersion', 'openSubsonic', 'error']);

  // The named payload key, else the only payload key, else the envelope's own fields
  function readPayload(env, key) {
    if (!env || typeof env !== 'object') return null;
    if (key && env[key] !== undefined) return env[key];
    const keys = Object.keys(env).filter(k => !ENVELOPE_META.has(k));
    if (keys.length === 1) return env[keys[0]];
    return keys.length === 0 ? {} : env;
  }

  function asArray(v) {
    return Array.isArray(v) ? v : [];
  }

  // A list answer counts its matches as `total`, or as `totalAtLeast` when counting them all
  // would take too long; `atLeast` says the count is a floor.
  function normalizePage(v) {
    const total = Number(v?.total);
    const floor = Number(v?.totalAtLeast);
    const exact = v?.total !== undefined && v?.total !== null && Number.isFinite(total);
    const atLeast = !exact && v?.totalAtLeast !== undefined && v?.totalAtLeast !== null && Number.isFinite(floor);
    return {
      total: exact ? total : (atLeast ? floor : null),
      atLeast,
      items: asArray(v?.items),
      next: v?.next === undefined || v?.next === '' ? null : v.next,
    };
  }

  function normalizePreview(v) {
    const page = normalizePage(v);
    const plays = Number(v?.plays);
    const known = v?.plays !== undefined && v?.plays !== null && Number.isFinite(plays);
    return { ...page, plays: known ? plays : page.total };
  }

  function runIdOf(env) {
    const v = readPayload(env, 'manageRun');
    return String(v?.runId || env?.runId || '');
  }

  function createManageApi(client) {
    const pick = (env, key) => readPayload(env, key);
    return {
      list: (params, opts) => client.callRules('getLibraryList', params, opts)
        .then(e => normalizePage(pick(e, 'libraryList'))),
      bulk: (fields, opts) => client.post('libraryBulk', fields, opts)
        .then(e => pick(e, 'libraryBulk') || {}),
      stage: (part, opts) => client.post('manageStage', part, opts)
        .then(e => pick(e, 'manageStage') || {}),
      getSmart: (id, opts) => client.call('getSmartPlaylist', { id }, null, opts)
        .then(e => pick(e, 'smartPlaylist')),
      previewSmart: (params, opts) => client.callRules('previewSmartPlaylist', params, opts)
        .then(e => normalizePreview(pick(e, 'smartPlaylistPreview'))),
      saveSmart: (params, opts) => client.post('saveSmartPlaylist', params, opts)
        .then(e => pick(e, 'smartPlaylist') || {}),
      deleteSmart: (id, opts) => client.post('deleteSmartPlaylist', { id }, opts),
      item: (id, kind, opts) => client.call('getManageItem', { id, kind }, null, opts)
        .then(e => pick(e, 'manageItem')),
      edit: (fields, opts) => client.post('manageEdit', fields, opts).then(runIdOf),
      remove: (fields, opts) => client.post('manageRemove', fields, opts).then(runIdOf),
      run: (runId, opts) => client.call('getManageRun', { runId }, null, opts)
        .then(e => pick(e, 'manageRun') || {}),
      runs: opts => client.call('getManageRuns', {}, null, opts).then(e => {
        const v = pick(e, 'manageRuns') || {};
        return { active: v.active || null, queued: asArray(v.queued), recent: asArray(v.recent) };
      }),
      undo: (runId, opts) => client.post('manageUndo', { runId }, opts).then(runIdOf),
      finish: (runId, opts) => client.post('manageFinish', { runId }, opts).then(runIdOf),
      cancel: (runId, opts) => client.post('manageCancel', { runId }, opts)
        .then(e => ({ unchanged: Boolean(e?.unchanged || pick(e, 'manageRun')?.unchanged) })),
      previewMerge: (from, into, opts) => client.call('previewMerge', { from, into }, null, opts)
        .then(e => pick(e, 'mergePreview') || {}),
      merge: (from, into, opts) => client.post('mergeArtists', { from, into }, opts).then(runIdOf),
      split: (songIds, name, opts) => client.post('splitArtist', { songIds, name }, opts).then(runIdOf),
      lookup: (id, kind, opts) => client.call('manageLookup', { id, kind }, null, opts)
        .then(e => asArray(pick(e, 'manageLookup')?.candidates)),
      applyMatch: (id, kind, releaseId, opts) => client.post('manageApplyMatch', { id, kind, releaseId }, opts)
        .then(runIdOf),
      findCovers: (id, opts) => client.call('findCovers', { id }, null, opts)
        .then(e => asArray(pick(e, 'coverCandidates')?.candidates)),
      candidateUrl: token => client.restUrl('getCoverCandidate', { token }),
      setCoverFile: (id, blob, opts) => client.upload('setCover', { id }, blob, opts).then(runIdOf),
      setCoverCandidate: (id, token, opts) => client.upload('setCover', { id, candidate: token }, null, opts)
        .then(runIdOf),
      removeCover: (id, opts) => client.post('removeCover', { id }, opts).then(runIdOf),
      setArtistImage: (id, blob, opts) => client.upload('setArtistImage', { id }, blob, opts).then(runIdOf),
      removeArtistImage: (id, opts) => client.post('removeArtistImage', { id }, opts).then(runIdOf),
    };
  }

  function errorWords(err) {
    if (!err || err.aborted) return '';
    if (err.timedOut) return WORDS.slow;
    const message = String(err.message || '');
    if (typeof err.code === 'number' && message) return message;
    if (/^Server returned HTTP/.test(message)) return WORDS.serverHiccup;
    if (err.name === 'TypeError' || /fetch|network/i.test(message)) return WORDS.unreachable;
    return message || WORDS.serverHiccup;
  }

  // ── List state in the address ─────────────────────────────────────
  const B64 = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_';

  function bytesToBase64Url(bytes) {
    let out = '';
    let i = 0;
    for (; i + 2 < bytes.length; i += 3) {
      const n = (bytes[i] << 16) | (bytes[i + 1] << 8) | bytes[i + 2];
      out += B64[(n >> 18) & 63] + B64[(n >> 12) & 63] + B64[(n >> 6) & 63] + B64[n & 63];
    }
    const rest = bytes.length - i;
    if (rest === 1) {
      const n = bytes[i] << 16;
      out += B64[(n >> 18) & 63] + B64[(n >> 12) & 63];
    } else if (rest === 2) {
      const n = (bytes[i] << 16) | (bytes[i + 1] << 8);
      out += B64[(n >> 18) & 63] + B64[(n >> 12) & 63] + B64[(n >> 6) & 63];
    }
    return out;
  }

  function base64UrlToBytes(text) {
    const s = String(text || '');
    if (!/^[A-Za-z0-9_-]*$/.test(s) || s.length % 4 === 1) throw new Error('not base64url');
    const out = [];
    let buffer = 0;
    let bits = 0;
    for (const ch of s) {
      buffer = (buffer << 6) | B64.indexOf(ch);
      bits += 6;
      if (bits >= 8) {
        bits -= 8;
        out.push((buffer >> bits) & 255);
        buffer &= (1 << bits) - 1;
      }
    }
    return Uint8Array.from(out);
  }

  function encodeState(value) {
    return bytesToBase64Url(new TextEncoder().encode(JSON.stringify(value)));
  }

  function decodeState(text) {
    try {
      const json = new TextDecoder('utf-8', { fatal: true }).decode(base64UrlToBytes(text));
      const value = JSON.parse(json);
      if (!value || typeof value !== 'object' || Array.isArray(value)) throw new Error('not an object');
      return { ok: true, value };
    } catch {
      return { ok: false, message: WORDS.filterUnreadable };
    }
  }

  const KINDS = ['song', 'album', 'artist'];
  const ROUTE_KIND = { songs: 'song', albums: 'album', artists: 'artist' };

  const COLUMNS = {
    song: [
      { key: 'title', label: 'Title', sort: 'title', width: 'minmax(220px, 3fr)', min: 180, max: 1600, fixed: true },
      { key: 'artist', label: 'Artist', sort: 'artist', width: 'minmax(140px, 2fr)', min: 100, max: 960 },
      { key: 'album', label: 'Album', sort: 'album', width: 'minmax(140px, 2fr)', min: 100, max: 960 },
      { key: 'albumartist', label: 'Album artist', sort: 'albumartist', width: 'minmax(130px, 1.5fr)', min: 100, max: 960 },
      { key: 'genre', label: 'Genre', width: 'minmax(100px, 1fr)', min: 80, max: 480 },
      { key: 'year', label: 'Year', sort: 'year', width: '64px', min: 56, max: 160, num: true },
      { key: 'track', label: 'Track', width: '60px', min: 56, max: 140, num: true },
      { key: 'duration', label: 'Time', sort: 'duration', width: '68px', min: 56, max: 160, num: true },
      { key: 'playcount', label: 'Plays', sort: 'playcount', width: '68px', min: 56, max: 160, num: true },
      { key: 'rating', label: 'Rating', sort: 'rating', width: '88px', min: 76, max: 180 },
      { key: 'added', label: 'Added', sort: 'added', width: '108px', min: 92, max: 220 },
      { key: 'format', label: 'Format', width: '128px', min: 96, max: 260 },
      { key: 'path', label: 'File', width: 'minmax(220px, 2fr)', min: 160, max: 1200, admin: true },
    ],
    album: [
      { key: 'title', label: 'Album', sort: 'album', width: 'minmax(220px, 3fr)', min: 180, max: 1600, fixed: true },
      { key: 'artist', label: 'Album artist', sort: 'albumartist', width: 'minmax(160px, 2fr)', min: 110, max: 960 },
      { key: 'year', label: 'Year', sort: 'year', width: '64px', min: 56, max: 160, num: true },
      { key: 'genre', label: 'Genre', width: 'minmax(100px, 1fr)', min: 80, max: 480 },
      { key: 'songs', label: 'Songs', width: '68px', min: 56, max: 160, num: true },
      { key: 'duration', label: 'Time', sort: 'duration', width: '76px', min: 60, max: 160, num: true },
      { key: 'rating', label: 'Rating', sort: 'albumrating', width: '88px', min: 76, max: 180 },
      { key: 'added', label: 'Added', sort: 'added', width: '108px', min: 92, max: 220 },
    ],
    artist: [
      { key: 'title', label: 'Artist', sort: 'artist', width: 'minmax(220px, 3fr)', min: 180, max: 1600, fixed: true },
      { key: 'albums', label: 'Albums', width: '76px', min: 60, max: 220, num: true },
      { key: 'rating', label: 'Rating', sort: 'artistrating', width: '88px', min: 76, max: 180 },
      { key: 'added', label: 'Added', sort: 'added', width: '108px', min: 92, max: 220 },
    ],
  };

  const TABLE_PREFS_KEY = 'octo.manage.tablePrefs.v1';
  const TABLE_CHROME_PX = 44 + 76;

  function readTablePrefs(storage) {
    const empty = { art: {}, widths: {} };
    if (!storage || typeof storage.getItem !== 'function') return empty;
    try {
      const raw = storage.getItem(TABLE_PREFS_KEY);
      if (!raw) return empty;
      const parsed = JSON.parse(raw);
      if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) return empty;
      const art = parsed.art && typeof parsed.art === 'object' && !Array.isArray(parsed.art) ? { ...parsed.art } : {};
      const widths = parsed.widths && typeof parsed.widths === 'object' && !Array.isArray(parsed.widths) ? { ...parsed.widths } : {};
      return { art, widths };
    } catch {
      return empty;
    }
  }

  function writeTablePrefs(storage, prefs) {
    if (!storage || typeof storage.setItem !== 'function') return false;
    try {
      const payload = {
        art: prefs?.art && typeof prefs.art === 'object' ? prefs.art : {},
        widths: prefs?.widths && typeof prefs.widths === 'object' ? prefs.widths : {},
      };
      storage.setItem(TABLE_PREFS_KEY, JSON.stringify(payload));
      return true;
    } catch {
      return false;
    }
  }

  function showArtFor(prefs, kind) {
    const map = prefs && typeof prefs.art === 'object' ? prefs.art : null;
    if (!map || map[kind] === undefined) return true;
    return map[kind] !== false;
  }

  function setShowArt(prefs, kind, on) {
    const base = prefs && typeof prefs === 'object' ? prefs : { art: {}, widths: {} };
    return {
      art: { ...(base.art && typeof base.art === 'object' ? base.art : {}), [kind]: Boolean(on) },
      widths: { ...(base.widths && typeof base.widths === 'object' ? base.widths : {}) },
    };
  }

  function columnBounds(kind, key) {
    const col = (COLUMNS[kind] || []).find(c => c.key === key);
    if (!col) return { min: 64, max: 600 };
    return { min: Number(col.min) || 64, max: Number(col.max) || 600 };
  }

  function clampColumnWidth(kind, key, px) {
    const n = Number(px);
    if (!Number.isFinite(n)) return null;
    const { min, max } = columnBounds(kind, key);
    return Math.round(Math.max(min, Math.min(max, n)));
  }

  function sanitizeColumnWidths(kind, raw, isAdmin = true) {
    if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return {};
    const valid = new Set(columnsFor(kind, isAdmin).map(c => c.key));
    const out = {};
    for (const [k, v] of Object.entries(raw)) {
      if (!valid.has(k)) continue;
      const clamped = clampColumnWidth(kind, k, v);
      if (clamped !== null) out[k] = clamped;
    }
    return out;
  }

  function baseTrackMin(col) {
    const m = String(col?.width || '').match(/(\d+)px/);
    if (m) return Number(m[1]);
    return Number.isFinite(col?.min) ? col.min : 80;
  }

  // Scales customized column widths down toward their min bounds when the table narrows,
  // so rows stay inside .m-grid without breaking sticky headers or overflowing horizontally.
  function fitColumnWidths(cols, customWidths, availableWidth, kind) {
    const custom = customWidths && typeof customWidths === 'object' ? customWidths : {};
    const out = {};
    const customKeys = [];
    let fixedSum = 0;
    let uncustomMinSum = 0;
    for (const col of cols) {
      const clamped = custom[col.key] !== undefined ? clampColumnWidth(kind, col.key, custom[col.key]) : null;
      if (clamped !== null) {
        out[col.key] = clamped;
        customKeys.push(col);
        fixedSum += clamped;
      } else {
        uncustomMinSum += baseTrackMin(col);
      }
    }
    const budget = Number(availableWidth) > 0 ? Math.max(0, Math.floor(Number(availableWidth) - TABLE_CHROME_PX)) : 0;
    if (!budget || !customKeys.length || fixedSum + uncustomMinSum <= budget) return out;
    const customBudget = Math.max(0, budget - uncustomMinSum);
    let minSum = 0;
    let slackSum = 0;
    for (const col of customKeys) {
      const lo = columnBounds(kind, col.key).min;
      minSum += lo;
      slackSum += Math.max(0, out[col.key] - lo);
    }
    if (customBudget <= minSum || slackSum <= 0) {
      for (const col of customKeys) out[col.key] = columnBounds(kind, col.key).min;
      return out;
    }
    const keepRatio = (customBudget - minSum) / slackSum;
    for (const col of customKeys) {
      const lo = columnBounds(kind, col.key).min;
      const hi = columnBounds(kind, col.key).max;
      out[col.key] = Math.round(Math.max(lo, Math.min(hi, lo + (out[col.key] - lo) * keepRatio)));
    }
    return out;
  }

  function resizePairWidths(kind, leftKey, rightKey, startLeft, startRight, dx) {
    const lo = columnBounds(kind, leftKey);
    const hi = columnBounds(kind, rightKey);
    const sL = Number(startLeft);
    const sR = Number(startRight);
    const delta = Number(dx) || 0;
    if (!Number.isFinite(sL) || !Number.isFinite(sR)) return null;
    const loMin = Math.min(lo.min, sL);
    const loMax = Math.max(lo.max, sL);
    const hiMin = Math.min(hi.min, sR);
    const hiMax = Math.max(hi.max, sR);
    const minDx = Math.max(loMin - sL, sR - hiMax);
    const maxDx = Math.min(loMax - sL, sR - hiMin);
    const clampedDx = minDx <= maxDx
      ? Math.round(Math.max(minDx, Math.min(maxDx, delta)))
      : 0;
    return {
      left: Math.round(sL + clampedDx),
      right: Math.round(sR - clampedDx),
      dx: clampedDx,
    };
  }

  function gridTemplateForColumns(cols, customWidths, kind, availableWidth = 0) {
    const fitted = fitColumnWidths(cols, customWidths, availableWidth, kind);
    const hasFlex = cols.some(col => fitted[col.key] === undefined && String(col.width || '').includes('fr'));
    const budget = Number(availableWidth) > 0 ? Math.max(120, Math.floor(Number(availableWidth) - TABLE_CHROME_PX)) : 0;
    let totalFloor = 0;
    for (const col of cols) {
      totalFloor += fitted[col.key] !== undefined ? fitted[col.key] : baseTrackMin(col);
    }
    const narrowScale = budget > 0 && totalFloor > budget ? Math.max(0, budget / totalFloor) : 1;
    const tracks = cols.map(col => {
      if (fitted[col.key] !== undefined) {
        const px = narrowScale < 1 ? Math.max(44, Math.floor(fitted[col.key] * narrowScale)) : fitted[col.key];
        return `${px}px`;
      }
      const w = String(col.width || '');
      if (narrowScale < 1) {
        const mm = w.match(/^minmax\(\s*(\d+)px\s*,\s*([^)]+)\)$/);
        if (mm) {
          const scaledMin = Math.floor(Number(mm[1]) * narrowScale);
          return `minmax(${scaledMin < 72 ? 0 : scaledMin}px, ${mm[2].trim()})`;
        }
        const fixedPx = w.match(/^(\d+)px$/);
        if (fixedPx) {
          return `${Math.max(44, Math.floor(Number(fixedPx[1]) * narrowScale))}px`;
        }
      }
      return w;
    });
    if (!hasFlex && cols.length) {
      const flexIdx = cols.findIndex(col => col.key === 'title');
      const idx = flexIdx >= 0 ? flexIdx : 0;
      const px = fitted[cols[idx].key];
      if (px !== undefined) {
        const floor = narrowScale < 1 ? Math.max(44, Math.floor(px * narrowScale)) : px;
        tracks[idx] = `minmax(${floor}px, 1fr)`;
      }
    }
    return `44px ${tracks.join(' ')} 76px`;
  }

  const DEFAULT_COLUMNS = {
    song: ['title', 'artist', 'album', 'year', 'duration'],
    album: ['title', 'artist', 'year', 'songs'],
    artist: ['title', 'albums'],
  };

  const SORTS = {
    song: [
      { value: '-added', label: 'Recently added' },
      { value: 'title', label: 'Title' },
      { value: 'artist,album,disc,track', label: 'Artist' },
      { value: 'album,disc,track', label: 'Album' },
      { value: '-year,album', label: 'Newest release' },
      { value: '-playcount', label: 'Most played' },
      { value: '-lastplayed', label: 'Recently played' },
      { value: '-rating,title', label: 'Highest rated' },
      { value: 'duration', label: 'Shortest' },
    ],
    // In an album list `year` is the album's latest year, `added` the album's own added time,
    // `duration` its length and `playcount` its plays; every key here has an index on the server
    album: [
      { value: '-added', label: 'Recently added' },
      { value: 'album', label: 'Name' },
      { value: 'albumartist,album', label: 'Artist' },
      { value: '-year,album', label: 'Newest release' },
      { value: '-duration,album', label: 'Longest' },
      { value: '-playcount,album', label: 'Most played' },
      { value: '-albumrating,album', label: 'Highest rated' },
      { value: '-albumloved,album', label: 'Loved' },
    ],
    artist: [
      { value: 'artist', label: 'Name' },
      { value: '-added', label: 'Recently added' },
      { value: '-artistrating,artist', label: 'Highest rated' },
    ],
  };

  const CHIPS = [
    { id: 'loved', label: 'Loved', kinds: KINDS, rule: k => ({ field: { song: 'loved', album: 'albumloved', artist: 'artistloved' }[k], op: 'is', value: true }) },
    { id: 'rated', label: 'Rated', kinds: KINDS, rule: k => ({ field: { song: 'rating', album: 'albumrating', artist: 'artistrating' }[k], op: 'gt', value: 0 }) },
    { id: 'unplayed', label: 'Never played', kinds: ['song'], rule: () => ({ field: 'playcount', op: 'is', value: 0 }) },
    { id: 'recent', label: 'Added in the last 30 days', kinds: KINDS, rule: k => ({ field: k === 'album' ? 'albumadded' : 'added', op: 'inthelast', value: 30 }) },
    { id: 'nocover', label: 'No cover', kinds: ['song', 'album'], rule: () => ({ field: 'hascover', op: 'is', value: false }) },
    { id: 'nogenre', label: 'No genre', kinds: ['song', 'album'], rule: () => ({ field: 'genre', op: 'ismissing' }) },
    { id: 'noyear', label: 'No year', kinds: ['song', 'album'], rule: () => ({ field: 'year', op: 'ismissing' }) },
    { id: 'missing', label: 'Missing files', kinds: ['song'], admin: true, rule: () => ({ field: 'missing', op: 'is', value: true }) },
    { id: 'readerror', label: "Can't be read", kinds: ['song'], admin: true, rule: () => ({ field: 'readerror', op: 'is', value: true }) },
  ];

  function chipsFor(kind, isAdmin) {
    return CHIPS.filter(c => c.kinds.includes(kind) && (!c.admin || isAdmin));
  }

  function columnsFor(kind, isAdmin) {
    return (COLUMNS[kind] || []).filter(c => !c.admin || isAdmin);
  }

  function normalizeListState(raw, kind, isAdmin) {
    const src = raw && typeof raw === 'object' ? raw : {};
    const known = columnsFor(kind, isAdmin).map(c => c.key);
    const cols = Array.isArray(src.cols) ? src.cols.filter(k => known.includes(k)) : [];
    if (!cols.includes('title')) cols.unshift('title');
    const sorts = SORTS[kind] || [];
    const chipIds = chipsFor(kind, isAdmin).map(c => c.id);
    return {
      v: 1,
      view: src.view === 'grid' || src.view === 'table' ? src.view : (kind === 'song' ? 'table' : 'grid'),
      text: typeof src.text === 'string' ? src.text.slice(0, 200) : '',
      chips: Array.isArray(src.chips) ? src.chips.filter(id => chipIds.includes(id)) : [],
      rules: src.rules && typeof src.rules === 'object' && Array.isArray(src.rules.rules) ? src.rules : null,
      sort: typeof src.sort === 'string' && src.sort ? src.sort : (sorts[0]?.value || ''),
      cols: cols.length > 1 ? cols : DEFAULT_COLUMNS[kind].slice(),
    };
  }

  function rulesFromState(state, kind, isAdmin) {
    const rules = [];
    const text = String(state.text || '').trim();
    if (text) {
      const fields = kind === 'album' ? ['album', 'albumartist'] : kind === 'artist' ? ['artist'] : ['title', 'artist', 'album'];
      rules.push({ matchMode: 'any', rules: fields.map(field => ({ field, op: 'contains', value: text })) });
    }
    for (const chip of chipsFor(kind, isAdmin)) {
      if ((state.chips || []).includes(chip.id)) rules.push(chip.rule(kind));
    }
    if (state.rules && Array.isArray(state.rules.rules) && state.rules.rules.length) rules.push(state.rules);
    return { matchMode: 'all', rules };
  }

  function filterCount(state) {
    return (String(state.text || '').trim() ? 1 : 0)
      + (state.chips || []).length
      + (state.rules?.rules?.length ? 1 : 0);
  }

  // ── Selection encoding ────────────────────────────────────────────
  function entryBytes(key, id, stamp) {
    let n = key.length + 2 + encodeURIComponent(id).length;
    if (stamp !== undefined && stamp !== null && stamp !== '') {
      n += encodeURIComponent(JSON.stringify(id)).length + encodeURIComponent(JSON.stringify(String(stamp))).length + 6;
    }
    return n;
  }

  // Splits entries into chunks of at most 5,000 that each stay inside the body budget
  function chunkEntries(list, key, stamps) {
    const chunks = [];
    let current = [];
    let bytes = 0;
    for (const id of list) {
      const size = entryBytes(key, id, stamps ? stamps[id] : undefined);
      if (current.length && (current.length >= MAX_ENTRIES || bytes + size > BODY_BUDGET)) {
        chunks.push(current);
        current = [];
        bytes = 0;
      }
      current.push(id);
      bytes += size;
    }
    if (current.length) chunks.push(current);
    return chunks;
  }

  function stampsFor(stamps, ids) {
    if (!stamps) return null;
    const out = {};
    let any = false;
    for (const id of ids) {
      const s = stamps[id];
      if (s !== undefined && s !== null && s !== '') {
        out[id] = String(s);
        any = true;
      }
    }
    return any ? out : null;
  }

  function newRunId(randomFill) {
    const bytes = new Uint8Array(24);
    if (typeof randomFill === 'function') randomFill(bytes);
    else if (root.crypto && typeof root.crypto.getRandomValues === 'function') root.crypto.getRandomValues(bytes);
    else for (let i = 0; i < bytes.length; i += 1) bytes[i] = Math.floor(Math.random() * 256);
    return `w${bytesToBase64Url(bytes)}`;
  }

  // sel: { mode: 'ids', ids, stamps } or { mode: 'all', rules, excludeIds }.
  // Answers { kind: 'direct', fields } or { kind: 'stage', runId, parts } or { kind: 'tooLarge' }.
  function planSelection(sel, makeRunId = newRunId) {
    if (sel.mode === 'all') {
      const excludeIds = asArray(sel.excludeIds);
      const chunks = chunkEntries(excludeIds, 'excludeIds', null);
      if (chunks.length <= 1 && excludeIds.length <= MAX_ENTRIES) {
        return { kind: 'direct', fields: { rules: sel.rules, excludeIds } };
      }
      if (chunks.length > MAX_PARTS) return { kind: 'tooLarge' };
      const runId = makeRunId();
      return {
        kind: 'stage',
        runId,
        parts: chunks.map((part, i) => ({
          runId,
          part: i + 1,
          parts: chunks.length,
          excludeIds: part,
          ...(i === 0 ? { rules: sel.rules } : {}),
        })),
      };
    }
    const ids = asArray(sel.ids);
    const stamps = sel.stamps || null;
    const chunks = chunkEntries(ids, 'ids', stamps);
    if (chunks.length <= 1) {
      const fields = { ids };
      const s = stampsFor(stamps, ids);
      if (s) fields.stamps = s;
      return { kind: 'direct', fields };
    }
    if (chunks.length > MAX_PARTS) return { kind: 'tooLarge' };
    const runId = makeRunId();
    return {
      kind: 'stage',
      runId,
      parts: chunks.map((part, i) => {
        const p = { runId, part: i + 1, parts: chunks.length, ids: part };
        const s = stampsFor(stamps, part);
        if (s) p.stamps = s;
        return p;
      }),
    };
  }

  // The part the server says it never got, by its octoCode and octoPart; never read from words
  function missingPart(err) {
    return err?.octoCode === 'stage_part_missing' ? Math.max(0, Math.floor(Number(err.octoPart) || 0)) : 0;
  }

  function stageExpired(err) {
    return err?.octoCode === 'stage_expired';
  }

  async function sendParts(api, parts, { signal = null, onPart = null } = {}) {
    for (const part of parts) {
      for (let attempt = 0; ; attempt += 1) {
        try {
          await api.stage(part, { signal });
          break;
        } catch (err) {
          if (err?.aborted || err?.code === 10 || err?.code === 50 || attempt >= 2) throw err;
        }
      }
      if (onPart) onPart(part.part, part.parts);
    }
  }

  // Sends a planned selection and starts the change. A staged selection goes part by part;
  // a part the server reports missing is sent again, never the whole selection. A stage the
  // server let go of (it expired) is sent again whole, once.
  async function runWithSelection(api, plan, start, { stagedKey = 'runId', signal = null, onPart = null } = {}) {
    if (plan.kind === 'tooLarge') {
      const err = new Error(WORDS.tooBig);
      err.code = 10;
      err.octoCode = 'too_large';
      throw err;
    }
    if (plan.kind === 'direct') return start(plan.fields, { signal });
    await sendParts(api, plan.parts, { signal, onPart });
    let resentWhole = false;
    for (let attempt = 0; ; attempt += 1) {
      try {
        return await start({ [stagedKey]: plan.runId }, { signal });
      } catch (err) {
        if (stageExpired(err) && !resentWhole) {
          resentWhole = true;
          await sendParts(api, plan.parts, { signal, onPart });
          continue;
        }
        const n = missingPart(err);
        const part = plan.parts.find(p => p.part === n);
        if (!part || attempt >= 2) throw err;
        await sendParts(api, [part], { signal, onPart });
      }
    }
  }

  // ── Runs ──────────────────────────────────────────────────────────
  const TERMINAL = new Set(['done', 'cancelled', 'partial', 'interrupted']);
  const RUN_STATES = new Set(['queued', 'running', 'done', 'cancelled', 'partial', 'interrupted']);

  function num(v, fallback = 0) {
    const n = Number(v);
    return Number.isFinite(n) ? n : fallback;
  }

  function initialRun(runId, { total = 0, noun = 'songs', mine = true } = {}) {
    return {
      runId,
      phase: 'queued',
      total,
      done: 0,
      changed: 0,
      failedCount: 0,
      cancelledCount: 0,
      skippedCount: 0,
      changedSinceCount: 0,
      undoable: false,
      failed: [],
      skipped: [],
      changedSince: [],
      noun,
      mine,
      stopping: false,
      undoRunId: '',
      message: '',
      // The server's reason a running run waits (a family library off, a folder out of reach).
      waiting: '',
      toastSeq: 0,
    };
  }

  function waitingOf(r) {
    return typeof r.waiting === 'string' ? r.waiting.trim() : '';
  }

  function runReducer(s, ev) {
    switch (ev.type) {
      case 'polled': {
        if (s.phase === 'undoing' || s.phase === 'putBack') return s;
        const r = ev.run || {};
        const phase = RUN_STATES.has(r.state) ? r.state : s.phase;
        const next = {
          ...s,
          phase,
          total: num(r.total, s.total),
          done: num(r.done, s.done),
          changed: num(r.changed, s.changed),
          failedCount: num(r.failedCount, s.failedCount),
          cancelledCount: num(r.cancelledCount, s.cancelledCount),
          skippedCount: num(r.skippedCount, s.skippedCount),
          undoable: r.undoable === true,
          failed: asArray(r.failed),
          skipped: asArray(r.skipped),
          stopping: TERMINAL.has(phase) ? false : s.stopping,
          waiting: phase === 'running' ? waitingOf(r) : '',
        };
        if (TERMINAL.has(phase) && !TERMINAL.has(s.phase)) next.toastSeq = s.toastSeq + 1;
        return next;
      }
      case 'stopRequested':
        return TERMINAL.has(s.phase) ? s : { ...s, stopping: true };
      case 'stopUnchanged':
        return { ...s, stopping: false };
      case 'resumeStarted':
        return { ...s, phase: 'running', stopping: false, cancelledCount: 0 };
      case 'undoStarted':
        return { ...s, phase: 'undoing', undoRunId: ev.undoRunId || '', stopping: false };
      case 'undoPolled': {
        if (s.phase !== 'undoing') return s;
        const r = ev.run || {};
        if (!TERMINAL.has(r.state)) {
          const waiting = r.state === 'running' ? waitingOf(r) : '';
          return waiting === s.waiting ? s : { ...s, waiting };
        }
        return {
          ...s,
          waiting: '',
          phase: 'putBack',
          undoable: false,
          changedSinceCount: num(r.skippedChangedSinceCount),
          changedSince: asArray(r.changedSince),
          toastSeq: s.toastSeq + 1,
        };
      }
      case 'failed':
        return { ...s, phase: 'failed', message: String(ev.message || ''), stopping: false, toastSeq: s.toastSeq + 1 };
      default:
        return s;
    }
  }

  function memberCopiesLine(n) {
    if (!n) return '';
    return n === 1
      ? "1 member's copy had changed, so it was left as it is."
      : `${fmtCount(n)} members' copies had changed, so they were left as they are.`;
  }

  function changedSinceLine(n) {
    if (!n) return '';
    return n === 1
      ? '1 song had changed since, so it was left as it is.'
      : `${fmtCount(n)} songs had changed since, so they were left as they are.`;
  }

  // What the bar, the progress toast and the end toast say for a run, and which buttons they
  // carry. A button whose count is 0 is left out.
  function runView(s) {
    const actions = [];
    const total = fmtCount(s.total);
    if (s.phase === 'queued') {
      if (s.stopping) return { text: 'Stopping...', actions, busy: true };
      actions.push({ id: 'stop', label: 'Stop' });
      return { text: 'Waiting for another change to finish...', actions, busy: true };
    }
    if (s.phase === 'running') {
      if (s.stopping) return { text: 'Stopping...', actions, busy: true };
      actions.push({ id: 'stop', label: 'Stop' });
      if (s.waiting) return { text: `Changed ${fmtCount(s.done)} of ${total} ${s.noun} so far. ${s.waiting}`, actions, busy: true };
      return { text: `Changing ${fmtCount(s.done)} of ${total} ${s.noun}...`, actions, busy: true };
    }
    if (s.phase === 'undoing') return { text: s.waiting ? `Putting it back. ${s.waiting}` : 'Putting it back...', actions, busy: true };
    if (s.phase === 'putBack') {
      const extra = changedSinceLine(s.changedSinceCount);
      if (s.changedSinceCount > 0) actions.push({ id: 'details', label: 'Details' });
      return { text: extra ? `Put back. ${extra}` : 'Put back', actions, busy: false };
    }
    if (s.phase === 'failed') return { text: s.message, actions, busy: false, error: true };
    if (s.phase === 'cancelled') {
      if (s.changed > 0 && s.undoable) actions.push({ id: 'putBack', label: `Put back (${fmtCount(s.changed)})` });
      if (s.cancelledCount > 0) actions.push({ id: 'resume', label: `Resume (${fmtCount(s.cancelledCount)})` });
      return { text: `Stopped. ${fmtCount(s.changed)} of ${total} changed.`, actions, busy: false };
    }
    if (s.phase === 'interrupted') {
      const left = Math.max(0, s.total - s.done);
      if (left > 0) actions.push({ id: 'finish', label: 'Finish it' });
      if (s.changed > 0 && s.undoable) actions.push({ id: 'putBack', label: `Put back (${fmtCount(s.changed)})` });
      return { text: `This change stopped when Octo restarted. ${fmtCount(s.changed)} of ${total} changed.`, actions, busy: false };
    }
    if (s.phase === 'partial') {
      if (s.changed > 0 && s.undoable) actions.push({ id: 'putBack', label: `Put back (${fmtCount(s.changed)})` });
      return { text: `Kept ${fmtCount(s.changed)} of ${total} changes.`, actions, busy: false };
    }
    // done
    let text;
    if (s.failedCount > 0 && s.failedCount >= s.total && s.total > 0) {
      const first = s.failed[0]?.message ? ` ${s.failed[0].message}` : '';
      text = `Couldn't change ${plural(s.total, s.noun.replace(/s$/, ''), s.noun)}.${first}`;
    } else if (s.failedCount > 0) {
      text = `Changed ${fmtCount(s.changed)} of ${total} ${s.noun}. ${fmtCount(s.failedCount)} couldn't be changed.`;
    } else if (s.changed === 0) {
      text = 'Nothing needed changing.';
    } else {
      text = `Changed ${plural(s.changed, s.noun.replace(/s$/, ''), s.noun)}.`;
    }
    const copies = memberCopiesLine(s.skippedCount);
    if (copies) text = `${text} ${copies}`;
    if (s.undoable && s.changed > 0) actions.push({ id: 'undo', label: 'Undo' });
    if (s.failedCount > 0 || s.skippedCount > 0) actions.push({ id: 'details', label: 'Details' });
    return { text, actions, busy: false, error: s.failedCount > 0 && s.changed === 0 };
  }

  function isTerminal(phase) {
    return TERMINAL.has(phase) || phase === 'putBack' || phase === 'failed';
  }

  // ── Keys ──────────────────────────────────────────────────────────
  const TEXT_INPUT_TYPES = new Set([
    '', 'text', 'search', 'email', 'url', 'tel', 'password', 'number',
    'date', 'datetime-local', 'month', 'time', 'week',
  ]);

  function isTextTarget(t) {
    if (!t) return false;
    if (t.isContentEditable) return true;
    const tag = String(t.tagName || '').toLowerCase();
    if (tag === 'textarea') return true;
    if (tag === 'input') return TEXT_INPUT_TYPES.has(String(t.type || '').toLowerCase());
    return false;
  }

  // Ctrl/Cmd+Z puts back a library change only from the list or a control that has no text;
  // text fields keep the browser's own undo.
  function undoKeyAllowed(ev, { inManage = false } = {}) {
    if (!ev || !(ev.ctrlKey || ev.metaKey) || ev.altKey || ev.shiftKey) return false;
    if (ev.key !== 'z' && ev.key !== 'Z') return false;
    if (isTextTarget(ev.target)) return false;
    return Boolean(inManage);
  }

  // ── Pages ─────────────────────────────────────────────────────────
  // Asks for pages until one has rows or the list ends. A page the server capped can come
  // back empty with a next cursor; that is never "No results".
  async function fetchFilledPage(fetchPage, cursor, { signal = null, isCurrent = () => true, maxRounds = 1000 } = {}) {
    let next = cursor;
    let total = null;
    let atLeast = false;
    for (let round = 0; round < maxRounds; round += 1) {
      const page = await fetchPage(next, signal);
      if (!isCurrent() || signal?.aborted) return null;
      if (page.total !== null && page.total !== undefined) {
        total = page.total;
        atLeast = Boolean(page.atLeast);
      }
      const items = asArray(page.items);
      const following = page.next === undefined || page.next === '' ? null : page.next;
      if (items.length || following === null) return { total, atLeast, items, next: following };
      next = following;
    }
    return { total, atLeast, items: [], next };
  }

  // Keeps the loaded pages of one list. Ids already held are dropped, so a row never shows
  // twice; pages far from the view give their rows back and are read again by their cursor.
  function createListModel({ pagesKept = PAGES_KEPT } = {}) {
    let pages = [];
    let total = null;
    let atLeast = false;
    let next;
    const seen = new Map();

    function reset() {
      pages = [];
      total = null;
      atLeast = false;
      next = undefined;
      seen.clear();
    }

    function addPage(cursor, items, following, serverTotal, serverAtLeast = false) {
      const index = pages.length;
      const kept = [];
      for (const item of asArray(items)) {
        const id = String(item?.id ?? '');
        if (!id || seen.has(id)) continue;
        seen.set(id, index);
        kept.push(item);
      }
      pages.push({ cursor, items: kept, count: kept.length });
      next = following;
      if (serverTotal !== null && serverTotal !== undefined) {
        total = serverTotal;
        atLeast = Boolean(serverAtLeast);
      }
      return index;
    }

    function restorePage(index, items) {
      const page = pages[index];
      if (!page) return;
      const kept = asArray(items).filter(item => seen.get(String(item?.id ?? '')) === index);
      page.items = kept.slice(0, page.count);
      while (page.items.length < page.count) page.items.push(null);
    }

    function loadedCount() {
      return pages.reduce((n, p) => n + p.count, 0);
    }

    function locate(i) {
      let start = 0;
      for (let p = 0; p < pages.length; p += 1) {
        if (i < start + pages[p].count) return { page: p, offset: i - start };
        start += pages[p].count;
      }
      return null;
    }

    function itemAt(i) {
      const at = locate(i);
      if (!at) return undefined;
      const page = pages[at.page];
      return page.items ? page.items[at.offset] || undefined : undefined;
    }

    function dropFar(index) {
      const at = locate(index);
      if (!at) return [];
      const half = Math.floor(pagesKept / 2);
      const dropped = [];
      pages.forEach((page, p) => {
        if (page.items && Math.abs(p - at.page) > half) {
          page.items = null;
          dropped.push(p);
        }
      });
      return dropped;
    }

    function missingPages(first, last) {
      const out = [];
      const a = locate(first);
      const b = locate(Math.max(first, last));
      if (!a) return out;
      const end = b ? b.page : pages.length - 1;
      for (let p = a.page; p <= end; p += 1) if (!pages[p].items) out.push(p);
      return out;
    }

    function loadedItems() {
      const out = [];
      for (const page of pages) if (page.items) for (const item of page.items) if (item) out.push(item);
      return out;
    }

    return {
      reset,
      addPage,
      restorePage,
      itemAt,
      dropFar,
      missingPages,
      loadedItems,
      loadedCount,
      cursorOf: p => pages[p]?.cursor,
      pageCount: () => pages.length,
      // A floor from the server never shows less than what has already loaded; once the list
      // ends, the loaded count is the exact count
      total: () => {
        if (total === null || (atLeast && next === null)) return loadedCount();
        return atLeast ? Math.max(total, loadedCount()) : total;
      },
      totalAtLeast: () => atLeast && next !== null && total !== null,
      hasMore: () => next !== null,
      nextCursor: () => (next === undefined ? undefined : next),
      started: () => pages.length > 0,
    };
  }

  // "1,240 songs", or "10,000+ songs" when the count is a floor
  function countWords(n, atLeast, one, many) {
    return atLeast ? `${fmtCount(n)}+ ${many}` : plural(n, one, many);
  }

  // ── Measured rows ─────────────────────────────────────────────────
  // Rows wrap their text in full, so every row has its own height. A row that has been drawn
  // keeps its measured height; one not drawn yet uses the estimate. Row tops are running sums,
  // brought up to date from the first row that changed.
  function createRowHeights(estimate = 44) {
    let guess = Math.max(1, num(estimate, 44));
    let count = 0;
    let heights = new Float64Array(0);
    let tops = new Float64Array(1);
    let remembered = new Float32Array(0);
    let validTo = 0;

    function expected(i) {
      return remembered[i] || guess;
    }

    function setCount(n) {
      const want = Math.max(0, Math.floor(num(n)));
      if (want === count) return;
      const keep = Math.min(want, count);
      const nextHeights = new Float64Array(want);
      nextHeights.set(heights.subarray(0, keep));
      const nextTops = new Float64Array(want + 1);
      nextTops.set(tops.subarray(0, keep + 1));
      heights = nextHeights;
      tops = nextTops;
      count = want;
      validTo = Math.min(validTo, keep);
    }

    function settle() {
      for (let i = validTo; i < count; i += 1) tops[i + 1] = tops[i] + (heights[i] || expected(i));
      validTo = count;
    }

    // Forgets every measurement (the width changed, so every row wraps again)
    function reset(nextEstimate) {
      if (nextEstimate !== undefined) guess = Math.max(1, num(nextEstimate, guess));
      heights.fill(0);
      remembered = new Float32Array(0);
      validTo = 0;
    }

    function snapshot() {
      return Float32Array.from({ length: Math.max(count, remembered.length) }, (_, i) => heights[i] || remembered[i] || 0);
    }

    function remember(seen) {
      remembered = seen;
      validTo = 0;
    }

    // Records a drawn row's height; answers whether it moved the rows below it
    function measure(i, height) {
      const h = num(height);
      if (i < 0 || i >= count || !(h > 0)) return false;
      const before = heights[i] || expected(i);
      const known = heights[i] > 0;
      heights[i] = h;
      if (known && Math.abs(before - h) < 0.5) return false;
      validTo = Math.min(validTo, i);
      return Math.abs(before - h) >= 0.5;
    }

    function topOf(i) {
      settle();
      return tops[Math.max(0, Math.min(count, Math.floor(i)))];
    }

    function heightOf(i) {
      return i >= 0 && i < count ? heights[i] || expected(i) : guess;
    }

    // The row under offset y (clamped to the rows there are)
    function indexAt(y) {
      settle();
      if (count === 0) return 0;
      let lo = 0;
      let hi = count - 1;
      while (lo < hi) {
        const mid = (lo + hi + 1) >> 1;
        if (tops[mid] <= y) lo = mid;
        else hi = mid - 1;
      }
      return lo;
    }

    // The row at offset y and how far into it y is; after rows are measured, the same row
    // at the same depth is at topOf(index) + offset
    function anchorAt(y) {
      const index = indexAt(y);
      return { index, offset: y - topOf(index) };
    }

    return {
      setCount,
      reset,
      snapshot,
      remember,
      measure,
      topOf,
      heightOf,
      indexAt,
      anchorAt,
      total: () => topOf(count),
      count: () => count,
      estimate: () => guess,
    };
  }

  // ── Play on a whole filter ────────────────────────────────────────
  // Reads the matching songs page by page until the queue cap, leaving out the ones taken out
  // of the selection.
  async function collectForQueue(fetchPage, { exclude = [], cap = QUEUE_CAP, signal = null, isCurrent = () => true } = {}) {
    const skip = new Set(asArray(exclude).map(String));
    const seen = new Set();
    const items = [];
    let cursor = null;
    for (;;) {
      const page = await fetchFilledPage(fetchPage, cursor, { signal, isCurrent });
      if (!page) return null;
      for (const item of page.items) {
        const id = String(item?.id ?? '');
        if (!id || skip.has(id) || seen.has(id)) continue;
        seen.add(id);
        items.push(item);
        if (items.length >= cap) return items;
      }
      if (page.next === null) return items;
      cursor = page.next;
    }
  }

  // Said only when Play left matches out of the queue: the queue is full at the cap and more
  // matched. Under the cap every match is playing, whatever the count said.
  function queueNote(matched, queued, atLeast = false, cap = QUEUE_CAP) {
    const n = num(queued);
    const total = Math.max(num(matched), n);
    if (n < cap) return '';
    if (!atLeast && total <= n) return '';
    return `Playing the first ${fmtCount(n)} of ${atLeast ? `${fmtCount(total)}+` : fmtCount(total)} songs.`;
  }

  // ── Picture size from its first bytes ─────────────────────────────
  // JPEG, PNG and WebP say their size near the start of the file, so a picture far over the
  // pixel cap is refused before anything decodes it. Answers null when the bytes do not say.
  function imageSizeFromHeader(bytes) {
    const b = bytes instanceof Uint8Array ? bytes : new Uint8Array(bytes || []);
    const be16 = i => (b[i] << 8) | b[i + 1];
    const be32 = i => ((b[i] << 24) >>> 0) + ((b[i + 1] << 16) | (b[i + 2] << 8) | b[i + 3]);
    const le16 = i => b[i] | (b[i + 1] << 8);
    const le24 = i => b[i] | (b[i + 1] << 8) | (b[i + 2] << 16);
    const ascii = (i, n) => String.fromCharCode(...b.subarray(i, i + n));
    if (b.length >= 24 && b[0] === 0x89 && ascii(1, 3) === 'PNG' && ascii(12, 4) === 'IHDR') {
      return { width: be32(16), height: be32(20) };
    }
    if (b.length >= 30 && ascii(0, 4) === 'RIFF' && ascii(8, 4) === 'WEBP') {
      const chunk = ascii(12, 4);
      if (chunk === 'VP8X') return { width: le24(24) + 1, height: le24(27) + 1 };
      if (chunk === 'VP8 ' && b[23] === 0x9d && b[24] === 0x01 && b[25] === 0x2a) {
        return { width: le16(26) & 0x3fff, height: le16(28) & 0x3fff };
      }
      if (chunk === 'VP8L' && b[20] === 0x2f) {
        const bits = b[21] | (b[22] << 8) | (b[23] << 16) | (b[24] << 24);
        return { width: (bits & 0x3fff) + 1, height: ((bits >>> 14) & 0x3fff) + 1 };
      }
      return null;
    }
    if (b.length >= 4 && b[0] === 0xff && b[1] === 0xd8) {
      let i = 2;
      while (i + 9 < b.length) {
        if (b[i] !== 0xff) return null;
        const marker = b[i + 1];
        if (marker === 0xff) {
          i += 1;
          continue;
        }
        if (marker === 0xd8 || marker === 0x01 || (marker >= 0xd0 && marker <= 0xd7)) {
          i += 2;
          continue;
        }
        const isFrame = marker >= 0xc0 && marker <= 0xcf && marker !== 0xc4 && marker !== 0xc8 && marker !== 0xcc;
        if (isFrame) return { width: be16(i + 7), height: be16(i + 5) };
        i += 2 + be16(i + 2);
      }
      return null;
    }
    return null;
  }

  // ── Images ────────────────────────────────────────────────────────
  function checkImageFile(file) {
    const type = String(file?.type || '').toLowerCase();
    const name = String(file?.name || '').toLowerCase();
    if (/heic|heif|avif/.test(type) || /\.(heic|heif|avif)$/.test(name)) return WORDS.heic;
    if (!IMAGE_TYPES.includes(type)) return WORDS.heic;
    if (num(file?.size) > MAX_UPLOAD_BYTES) return WORDS.tooLarge;
    return '';
  }

  function checkImagePixels(width, height) {
    return num(width) * num(height) > MAX_PIXELS ? WORDS.tooManyPixels : '';
  }

  // ── Merge ─────────────────────────────────────────────────────────
  function mergeTargetDefault(artists) {
    const list = asArray(artists);
    if (!list.length) return '';
    const songs = a => num(a.songCount);
    const withMbid = list.filter(a => a.mbid || a.musicBrainzId);
    const pool = withMbid.length ? withMbid : list;
    let best = pool[0];
    for (const a of pool) if (songs(a) > songs(best)) best = a;
    return String(best.id);
  }

  function hiddenCreditLine(name, count) {
    const n = num(count);
    if (!n) return '';
    return n === 1
      ? `1 song in other people's libraries still credits ${name}, so ${name} stays for them.`
      : `${fmtCount(n)} songs in other people's libraries still credit ${name}, so ${name} stays for them.`;
  }

  // ── Rules ─────────────────────────────────────────────────────────
  const FIELDS = [
    { field: 'title', label: 'Title', type: 'text' },
    { field: 'artist', label: 'Artist', type: 'text' },
    { field: 'albumartist', label: 'Album artist', type: 'text' },
    { field: 'album', label: 'Album', type: 'text' },
    { field: 'genre', label: 'Genre', type: 'text' },
    { field: 'year', label: 'Year', type: 'number' },
    { field: 'date', label: 'Release date', type: 'date' },
    { field: 'loved', label: 'Loved', type: 'bool' },
    { field: 'rating', label: 'Rating', type: 'number' },
    { field: 'playcount', label: 'Plays', type: 'number' },
    { field: 'lastplayed', label: 'Last played', type: 'date' },
    { field: 'added', label: 'Added', type: 'date' },
    { field: 'albumadded', label: 'Album added', type: 'date' },
    { field: 'duration', label: 'Length in seconds', type: 'number' },
    { field: 'bitrate', label: 'Bitrate', type: 'number' },
    { field: 'samplerate', label: 'Sample rate', type: 'number' },
    { field: 'bitdepth', label: 'Bit depth', type: 'number' },
    { field: 'channels', label: 'Channels', type: 'number' },
    { field: 'suffix', label: 'File type', type: 'text' },
    { field: 'compilation', label: 'Compilation', type: 'bool' },
    { field: 'hascover', label: 'Has a cover', type: 'bool' },
    { field: 'haslyrics', label: 'Has lyrics', type: 'bool' },
    { field: 'mbid', label: 'MusicBrainz id', type: 'text' },
    { field: 'bpm', label: 'BPM', type: 'number' },
    { field: 'comment', label: 'Comment', type: 'text' },
    { field: 'track', label: 'Track number', type: 'number' },
    { field: 'disc', label: 'Disc number', type: 'number' },
    { field: 'explicitstatus', label: 'Explicit', type: 'text' },
    { field: 'albumloved', label: 'Album loved', type: 'bool' },
    { field: 'albumrating', label: 'Album rating', type: 'number' },
    { field: 'artistloved', label: 'Artist loved', type: 'bool' },
    { field: 'artistrating', label: 'Artist rating', type: 'number' },
    { field: 'playlist', label: 'Playlist', type: 'playlist' },
    { field: 'tag:', label: 'Custom tag', type: 'text', custom: true },
    { field: 'path', label: 'File path', type: 'text', admin: true },
  ];

  const OPS = {
    text: ['contains', 'notcontains', 'is', 'isnot', 'startswith', 'endswith', 'ispresent', 'ismissing'],
    number: ['is', 'isnot', 'gt', 'gte', 'lt', 'lte', 'between', 'ispresent', 'ismissing'],
    date: ['inthelast', 'notinthelast', 'before', 'after', 'between', 'ispresent', 'ismissing'],
    bool: ['is'],
    playlist: ['inplaylist', 'notinplaylist'],
  };

  const OP_LABELS = {
    is: 'is',
    isnot: 'is not',
    contains: 'contains',
    notcontains: "doesn't contain",
    startswith: 'starts with',
    endswith: 'ends with',
    gt: 'is more than',
    gte: 'is at least',
    lt: 'is less than',
    lte: 'is at most',
    between: 'is between',
    before: 'is before',
    after: 'is after',
    inthelast: 'in the last (days)',
    notinthelast: 'not in the last (days)',
    ispresent: 'has a value',
    ismissing: 'has no value',
    inplaylist: 'is in',
    notinplaylist: 'is not in',
  };

  const NO_VALUE_OPS = new Set(['ispresent', 'ismissing']);

  function fieldInfo(field, isAdmin) {
    const f = String(field || '');
    if (/^tag:[a-z0-9_]*$/.test(f)) return FIELDS.find(x => x.custom);
    const info = FIELDS.find(x => !x.custom && x.field === f);
    if (!info || (info.admin && !isAdmin)) return null;
    return info;
  }

  function isGroup(node) {
    return Boolean(node && typeof node === 'object' && Array.isArray(node.rules));
  }

  // A rule this player can show and change; anything else stays as it is, read-only
  function isEditableRule(rule, isAdmin) {
    if (!rule || typeof rule !== 'object' || isGroup(rule)) return false;
    const info = fieldInfo(rule.field, isAdmin);
    return Boolean(info && OPS[info.type].includes(rule.op));
  }

  function newRule() {
    return { field: 'title', op: 'contains', value: '' };
  }

  function defaultValueFor(type, op) {
    if (NO_VALUE_OPS.has(op)) return undefined;
    if (type === 'bool') return true;
    if (op === 'between') return ['', ''];
    if (op === 'inthelast' || op === 'notinthelast') return 30;
    return '';
  }

  function needsValue(rule) {
    const info = fieldInfo(rule?.field, true);
    if (!info || info.type === 'bool' || NO_VALUE_OPS.has(rule.op)) return false;
    if (info.type === 'text' && (rule.op === 'is' || rule.op === 'isnot')) return false;
    const values = Array.isArray(rule.value) ? rule.value : [rule.value];
    return values.some(v => v === undefined || v === null || String(v).trim() === '');
  }

  function unfinishedRule(node, path = []) {
    const children = asArray(node?.rules);
    for (let i = 0; i < children.length; i += 1) {
      const at = path.concat(i);
      const found = isGroup(children[i]) ? unfinishedRule(children[i], at) : (needsValue(children[i]) ? at : null);
      if (found) return found;
    }
    return null;
  }

  function treeStats(node, depth = 0) {
    let count = 0;
    let maxDepth = depth;
    for (const child of asArray(node?.rules)) {
      if (isGroup(child)) {
        const s = treeStats(child, depth + 1);
        count += s.count;
        maxDepth = Math.max(maxDepth, s.depth);
      } else {
        count += 1;
        if (Array.isArray(child?.value)) count += Math.max(0, child.value.length - 1);
      }
    }
    return { count, depth: maxDepth };
  }

  function hasEmptyTag(node) {
    return asArray(node?.rules).some(child => (isGroup(child) ? hasEmptyTag(child) : child?.field === 'tag:'));
  }

  function validateRules(rules) {
    if (hasEmptyTag(rules)) return 'Give each custom tag rule a tag name.';
    const s = treeStats(rules);
    if (s.depth > RULES_MAX_DEPTH) return 'Groups can go 4 levels deep at most.';
    if (s.count > RULES_MAX_COUNT) return 'A smart playlist can hold up to 200 rules.';
    if (new TextEncoder().encode(JSON.stringify(rules)).length > RULES_MAX_BYTES) {
      return 'These rules are too long. Remove some and try again.';
    }
    return '';
  }

  function smartLimitLine(total, plays = total) {
    const n = num(total);
    const p = plays === null || plays === undefined ? n : num(plays, n);
    return p < n ? `It plays the first ${fmtCount(p)}.` : '';
  }

  function setSmartLimit(rules, on, unit, amount) {
    delete rules.limit;
    delete rules.limitPercent;
    const n = Math.floor(Number(amount));
    if (!on || !(n > 0)) return rules;
    if (unit === 'percent') rules.limitPercent = Math.min(100, n);
    else rules.limit = n;
    return rules;
  }

  function smartCountShort(total) {
    const n = num(total);
    return `${plural(n, 'song', 'songs')} ${n === 1 ? 'matches' : 'match'}`;
  }

  root.OctoManageCore = {
    MAX_ENTRIES,
    MAX_PARTS,
    PAGE_SIZE,
    PAGES_KEPT,
    POLL_MS,
    CONFIRM_ABOVE,
    CAPS_TIMEOUT_MS,
    MAX_UPLOAD_BYTES,
    IMAGE_TYPES,
    SMART_LIMIT,
    QUEUE_CAP,
    HEADER_BYTES,
    RULES_MAX_DEPTH,
    WORDS,
    KINDS,
    ROUTE_KIND,
    COLUMNS,
    DEFAULT_COLUMNS,
    TABLE_PREFS_KEY,
    readTablePrefs,
    writeTablePrefs,
    showArtFor,
    setShowArt,
    columnBounds,
    clampColumnWidth,
    sanitizeColumnWidths,
    fitColumnWidths,
    resizePairWidths,
    gridTemplateForColumns,
    SORTS,
    CHIPS,
    FIELDS,
    OPS,
    OP_LABELS,
    NO_VALUE_OPS,
    fmtCount,
    plural,
    listenerLine,
    readCapabilities,
    noCapabilities,
    createCapabilityGate,
    readPayload,
    normalizePage,
    normalizePreview,
    createManageApi,
    errorWords,
    bytesToBase64Url,
    base64UrlToBytes,
    encodeState,
    decodeState,
    chipsFor,
    columnsFor,
    normalizeListState,
    rulesFromState,
    filterCount,
    newRunId,
    planSelection,
    missingPart,
    stageExpired,
    runWithSelection,
    initialRun,
    runReducer,
    runView,
    isTerminal,
    memberCopiesLine,
    isTextTarget,
    undoKeyAllowed,
    fetchFilledPage,
    createListModel,
    countWords,
    createRowHeights,
    collectForQueue,
    queueNote,
    imageSizeFromHeader,
    checkImageFile,
    checkImagePixels,
    mergeTargetDefault,
    hiddenCreditLine,
    fieldInfo,
    isGroup,
    isEditableRule,
    newRule,
    defaultValueFor,
    treeStats,
    validateRules,
    unfinishedRule,
    smartLimitLine,
    smartCountShort,
    setSmartLimit,
  };
})(typeof window !== 'undefined' ? window : globalThis);
