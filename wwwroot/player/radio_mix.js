(function (root) {
  'use strict';

  const DEFAULT_RADIO_DISCOVERY_PERCENT = 50;
  const RADIO_DISCOVERY_STEP = 5;
  const RARER_RUN = 2;
  const SHARE_SLACK = 1.5;
  const MIN_TRACK_SEC = 45;
  const MAX_TRACK_SEC = 45 * 60;
  const SHORT_FILLER_SEC = 120;
  const RADIO_FIRST_PICKS = 10;

  function firstRadioPicks(count) {
    return Math.min(count, RADIO_FIRST_PICKS);
  }

  const RADIO_DISCOVERY_MODES = Object.freeze([
    Object.freeze({ key: 'library', label: 'Library', percent: 0 }),
    Object.freeze({ key: 'balanced', label: 'Balanced', percent: 50 }),
    Object.freeze({ key: 'discovery', label: 'Discovery', percent: 75 }),
    Object.freeze({ key: 'allNew', label: 'All New', percent: 100 }),
  ]);

  const ALL_NEW_EMPTY_NOTICE = "Couldn't find new songs outside your library for this seed";
  const HIGH_DISCOVERY_SHORTFALL_NOTICE = 'Fewer new matches were available for this seed, so your mix includes more library songs';
  const LIBRARY_ONLY_EMPTY_NOTICE = 'No similar songs found in your library';

  const FILLER_TITLE_RE = /\b(intro|outro|interlude|skit|prologue|epilogue|commentary|interview)\b/i;
  const TALK_GENRE_RE = /\b(podcast|spoken\s*word|audiobook|talk|speech|comedy\s*skit)\b/i;

  function clampDiscoveryPercent(raw, fallback = DEFAULT_RADIO_DISCOVERY_PERCENT) {
    if (raw === null || raw === undefined || typeof raw === 'boolean') return fallback;
    if (typeof raw === 'string' && raw.trim() === '') return fallback;
    const n = Number(raw);
    if (!Number.isFinite(n)) return fallback;
    return Math.max(0, Math.min(100, Math.round(n)));
  }

  function snapDiscoveryPercent(raw) {
    const clamped = clampDiscoveryPercent(raw, DEFAULT_RADIO_DISCOVERY_PERCENT);
    const snapped = Math.round(clamped / RADIO_DISCOVERY_STEP) * RADIO_DISCOVERY_STEP;
    return Math.max(0, Math.min(100, snapped));
  }

  function discoveryQuickStartPercent(globalDefaultPercent) {
    return clampDiscoveryPercent(globalDefaultPercent) >= 75 ? 100 : 75;
  }

  function matchingDiscoveryMode(percent) {
    const p = clampDiscoveryPercent(percent);
    return RADIO_DISCOVERY_MODES.find(m => m.percent === p) || null;
  }

  function radioDiscoveryLabel(percent) {
    const p = clampDiscoveryPercent(percent);
    const mode = matchingDiscoveryMode(p);
    return mode ? mode.label : `${p}%`;
  }

  function discoveryRatioCopy(percent, { adminCopy = false } = {}) {
    const p = clampDiscoveryPercent(percent);
    const who = adminCopy ? 'the listener' : 'you';
    if (p === 0) return adminCopy ? 'Only familiar songs' : 'Only songs already in your library';
    if (p <= 7) return `About 1 of every 20 songs will be new to ${who}`;
    if (p <= 12) return `About 1 of every 10 songs will be new to ${who}`;
    if (p <= 17) return `About 1 of every 7 songs will be new to ${who}`;
    if (p <= 22) return `About 1 of every 5 songs will be new to ${who}`;
    if (p <= 27) return `About 1 of every 4 songs will be new to ${who}`;
    if (p <= 32) return `About 3 of every 10 songs will be new to ${who}`;
    if (p <= 37) return `About 1 of every 3 songs will be new to ${who}`;
    if (p <= 42) return `About 2 of every 5 songs will be new to ${who}`;
    if (p <= 47) return `Just under half of the songs will be new to ${who}`;
    if (p <= 52) return `About 1 of every 2 songs will be new to ${who}`;
    if (p <= 57) return `Just over half of the songs will be new to ${who}`;
    if (p <= 62) return `About 3 of every 5 songs will be new to ${who}`;
    if (p <= 68) return `About 2 of every 3 songs will be new to ${who}`;
    if (p <= 72) return `About 7 of every 10 songs will be new to ${who}`;
    if (p <= 77) return `About 3 of every 4 songs will be new to ${who}`;
    if (p <= 82) return `About 4 of every 5 songs will be new to ${who}`;
    if (p <= 87) return `About 5 of every 6 songs will be new to ${who}`;
    if (p <= 92) return `About 9 of every 10 songs will be new to ${who}`;
    if (p <= 99) return `Almost all songs will be new to ${who}`;
    return adminCopy ? 'Only songs new to the listener' : 'Only songs you do not own yet';
  }

  function isOutsideTrack(track) {
    if (!track || typeof track !== 'object') return false;
    return Boolean(track.isExternal === true || String(track.id || '').startsWith('find:'));
  }

  function normalizeSubsonicSong(song) {
    if (!song || typeof song !== 'object' || !song.id) return null;
    return {
      ...song,
      id: String(song.id),
      title: String(song.title || 'Untitled'),
      artist: String(song.artist || ''),
      album: String(song.album || ''),
      genre: String(song.genre || ''),
      duration: Math.max(0, Number(song.duration) || 0),
      userRating: Math.max(0, Math.min(5, Number(song.userRating) || 0)),
      isExternal: isOutsideTrack(song),
    };
  }

  function isRadioFiller(track) {
    if (!track || typeof track !== 'object') return true;
    const dur = Number(track.duration) || 0;
    if (dur > 0 && (dur < MIN_TRACK_SEC || dur > MAX_TRACK_SEC)) return true;
    const title = String(track.title || '');
    const genre = String(track.genre || '');
    if (genre && TALK_GENRE_RE.test(genre)) return true;
    if (title && /\b(interview|commentary)\b/i.test(title)) return true;
    if (dur > 0 && dur <= SHORT_FILLER_SEC && FILLER_TITLE_RE.test(title)) return true;
    return false;
  }

  function artistKeyOf(track) {
    return String(track?.artist || '').trim().toLowerCase();
  }

  function effectiveDiscoveryPercent(globalDefaultPercent, sessionOverridePercent) {
    if (sessionOverridePercent !== null && sessionOverridePercent !== undefined) {
      return clampDiscoveryPercent(sessionOverridePercent);
    }
    return clampDiscoveryPercent(globalDefaultPercent);
  }

  function retuneKeepsQueue(outsideFailed, libraryFailed, picked, libraryOnly) {
    return !libraryOnly && (Boolean(outsideFailed) || (Boolean(libraryFailed) && picked === 0));
  }

  function overrideAfterFailedRetune(previousOverride, globalDefaultPercent, appliedPercent) {
    const applied = clampDiscoveryPercent(appliedPercent);
    const before = effectiveDiscoveryPercent(globalDefaultPercent, previousOverride);
    return before === applied ? (previousOverride ?? null) : applied;
  }

  function retuneFailedNotice(appliedPercent) {
    return `Couldn't update this radio, so it stays at ${clampDiscoveryPercent(appliedPercent)}%`;
  }

  function settingsDiscoveryConflict(globalDefaultPercent, radioSession) {
    if (!radioSession) return null;
    const def = clampDiscoveryPercent(globalDefaultPercent);
    const active = effectiveDiscoveryPercent(def, radioSession.overridePercent);
    if (active === def) return null;
    return {
      sessionPercent: active,
      defaultPercent: def,
      message: `This radio is at ${active}%. Default changes apply to future radios.`,
    };
  }

  function allNewPartialNotice(count) {
    return `Found ${count} new ${count === 1 ? 'song' : 'songs'} outside your library (no more matches from providers)`;
  }

  function radioShortfallNotice(effectivePercent, pickedCount, requestedCount, pickedOutsideCount = pickedCount) {
    const pct = clampDiscoveryPercent(effectivePercent);
    if (pct === 100) {
      if (pickedCount === 0) return ALL_NEW_EMPTY_NOTICE;
      if (pickedCount < requestedCount) return allNewPartialNotice(pickedCount);
      return null;
    }
    if (pct === 0 && pickedCount === 0) {
      return LIBRARY_ONLY_EMPTY_NOTICE;
    }
    if (pct >= 50 && pct < 100 && pickedCount > 0) {
      const actualPct = (pickedOutsideCount / pickedCount) * 100;
      if (pct - actualPct > 20) return HIGH_DISCOVERY_SHORTFALL_NOTICE;
    }
    return null;
  }

  function createRng(seed = 1) {
    let a = (seed >>> 0) || 1;
    return function next() {
      a = (a + 0x6d2b79f5) >>> 0;
      let t = Math.imul(a ^ (a >>> 15), 1 | a);
      t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
      return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
    };
  }

  function runOf(outsideFlags) {
    if (!Array.isArray(outsideFlags) || outsideFlags.length === 0) return 0;
    const last = Boolean(outsideFlags[outsideFlags.length - 1]);
    let count = 0;
    for (let i = outsideFlags.length - 1; i >= 0; i -= 1) {
      if (Boolean(outsideFlags[i]) !== last) break;
      count += 1;
    }
    return last ? count : -count;
  }

  function pacedShare(asked, outsideCount, libraryCount, slots) {
    const total = outsideCount + libraryCount;
    if (total === 0 || slots <= 0) return asked;
    if (total < slots) return outsideCount / total;
    const most = Math.max(0, Math.min(1, outsideCount / slots));
    const least = Math.max(0, Math.min(1, 1 - (libraryCount / slots)));
    return Math.max(least, Math.min(most, asked));
  }

  function outsideDue(share, picked, outside, run, rng = Math.random) {
    if (share <= 0) return false;
    if (share >= 1) return true;
    const target = share * (picked + 1);
    if (target - outside > SHARE_SLACK) return true;
    if ((outside + 1) - target > SHARE_SLACK) return false;
    if (share <= 0.5 && run >= RARER_RUN) return false;
    if (share >= 0.5 && run <= -RARER_RUN) return true;
    return rng() < share;
  }

  function splitCandidateBuckets(tracks, existingCache = null) {
    const libraryMap = new Map();
    const outsideMap = new Map();
    if (existingCache) {
      for (const raw of (existingCache.libraryPool || [])) {
        const t = normalizeSubsonicSong(raw);
        if (t) libraryMap.set(t.id, t);
      }
      for (const raw of (existingCache.outsidePool || [])) {
        const t = normalizeSubsonicSong(raw);
        if (t) outsideMap.set(t.id, t);
      }
    }
    for (const raw of (tracks || [])) {
      const t = normalizeSubsonicSong(raw);
      if (!t) continue;
      if (t.isExternal) {
        if (!libraryMap.has(t.id) && !outsideMap.has(t.id)) outsideMap.set(t.id, t);
      } else {
        outsideMap.delete(t.id);
        if (!libraryMap.has(t.id)) libraryMap.set(t.id, t);
      }
    }
    return {
      libraryPool: Array.from(libraryMap.values()),
      outsidePool: Array.from(outsideMap.values()),
    };
  }

  function takeWithArtistSpacing(list, lastArtist) {
    if (list.length === 0) return null;
    if (lastArtist) {
      const idx = list.findIndex(t => {
        const k = artistKeyOf(t);
        return !k || k !== lastArtist;
      });
      if (idx >= 0) return list.splice(idx, 1)[0];
    }
    return list.shift();
  }

  function mixRadio({
    libraryPool = [],
    outsidePool = [],
    discoveryPercent = DEFAULT_RADIO_DISCOVERY_PERCENT,
    count = 30,
    excludeIds = new Set(),
    beforeOutside = [],
    lastArtist = '',
    rng = Math.random,
  } = {}) {
    const pct = clampDiscoveryPercent(discoveryPercent);
    const exclude = excludeIds instanceof Set ? excludeIds : new Set(excludeIds || []);
    const eligible = t => t && t.id && !exclude.has(t.id) && Number(t.userRating) !== 1 && !isRadioFiller(t);

    const library = pct === 100
      ? []
      : libraryPool.map(normalizeSubsonicSong).filter(t => eligible(t) && !t.isExternal);
    const outside = pct === 0
      ? []
      : outsidePool.map(normalizeSubsonicSong).filter(t => eligible(t) && t.isExternal);

    if (library.length === 0 && outside.length === 0) return [];
    const want = Math.max(0, Math.min(count, library.length + outside.length));
    if (want === 0) return [];

    const asked = pct / 100;
    const share = asked <= 0
      ? 0
      : asked >= 1
        ? 1
        : pacedShare(asked, outside.length, library.length, want);

    let pickedOutside = 0;
    let run = runOf(beforeOutside);
    let prevArtist = String(lastArtist || '').trim().toLowerCase();
    const out = [];

    for (let i = 0; i < want; i += 1) {
      const hasLib = library.length > 0;
      const hasOut = outside.length > 0;
      let takeOut = false;
      if (hasLib && hasOut) {
        takeOut = outsideDue(share, i, pickedOutside, run, rng);
      } else {
        takeOut = hasOut;
      }

      const chosen = takeOut
        ? takeWithArtistSpacing(outside, prevArtist)
        : takeWithArtistSpacing(library, prevArtist);
      if (!chosen) break;
      out.push(chosen);
      prevArtist = artistKeyOf(chosen);
      if (takeOut) {
        pickedOutside += 1;
        run = run > 0 ? run + 1 : 1;
      } else {
        run = run < 0 ? run - 1 : -1;
      }
    }
    return out;
  }

  function partitionUpcomingForRetune(upcoming, isReplaceable) {
    const list = Array.isArray(upcoming) ? upcoming : [];
    const firstIdx = list.findIndex(isReplaceable);
    if (firstIdx < 0) {
      return { leadingPinned: list.slice(), replaceable: [], trailingPinned: [] };
    }
    const leadingPinned = list.slice(0, firstIdx);
    const replaceable = [];
    const trailingPinned = [];
    for (let i = firstIdx; i < list.length; i += 1) {
      if (isReplaceable(list[i])) replaceable.push(list[i]);
      else trailingPinned.push(list[i]);
    }
    return { leadingPinned, replaceable, trailingPinned };
  }

  root.OctoRadioMix = {
    DEFAULT_RADIO_DISCOVERY_PERCENT,
    RADIO_DISCOVERY_STEP,
    RADIO_FIRST_PICKS,
    firstRadioPicks,
    RARER_RUN,
    SHARE_SLACK,
    RADIO_DISCOVERY_MODES,
    ALL_NEW_EMPTY_NOTICE,
    HIGH_DISCOVERY_SHORTFALL_NOTICE,
    LIBRARY_ONLY_EMPTY_NOTICE,
    allNewPartialNotice,
    clampDiscoveryPercent,
    snapDiscoveryPercent,
    discoveryQuickStartPercent,
    matchingDiscoveryMode,
    radioDiscoveryLabel,
    discoveryRatioCopy,
    isOutsideTrack,
    normalizeSubsonicSong,
    isRadioFiller,
    effectiveDiscoveryPercent,
    settingsDiscoveryConflict,
    radioShortfallNotice,
    retuneKeepsQueue,
    overrideAfterFailedRetune,
    retuneFailedNotice,
    createRng,
    runOf,
    pacedShare,
    outsideDue,
    splitCandidateBuckets,
    mixRadio,
    partitionUpcomingForRetune,
  };
})(typeof window !== 'undefined' ? window : globalThis);
